//! `PgBudgetGate`: admission against the budgets in Postgres.
//!
//! The limits and policies come from the in-memory control snapshot; only
//! the spend counters are read from (and, in strict mode, written to) the
//! database, once per request:
//! - **strict**: one transaction locks the request's nine counters (three
//!   subjects × three periods) in primary-key order, refuses if the estimate
//!   doesn't fit a limit, adds it to all nine, and writes the `reserve`
//!   ledger entry;
//! - **loose**: one read of the nine counters; refused only if a budget is
//!   already used up. Nothing is written until the response settles.
//!
//! **Policies.** The org cap is checked under the org's own policies; the
//! team and developer budgets, and the request's strategy, under the
//! stricter of the org's and the team's (a team can only tighten).
//!
//! Every counter is kept current even without a budget, so a budget added
//! mid-period sees the real spend. A database failure is a 503 for now; the
//! `allow` outage policy (serve from an in-memory mirror) is Task 11.

use std::{collections::HashMap, sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use sqlx::{PgConnection, Postgres, Transaction};
use time::{Date, UtcOffset};
use uuid::Uuid;

use super::PgStore;
use crate::{
    budget::{
        Admission, AdmitError, AdmitRequest, BudgetGate, BudgetScope, estimate, rules::Limit,
    },
    control::ControlCache,
    identity::Identity,
    money::Micros,
    period::{Period, PeriodStarts},
    policy::{BudgetExhausted, Enforcement, UnknownModel},
};

const OVER_LIMIT_FLAG: &str = "over_limit";
/// Counters per request: org, team and membership × three periods.
const COUNTERS: usize = 9;
/// The gateway waits this much longer than the server-side timeouts, so the
/// server gives up first and the transaction ends cleanly.
const CLIENT_TIMEOUT_MARGIN: Duration = Duration::from_millis(50);

/// Admits requests against the budgets in Postgres.
pub struct PgBudgetGate {
    store: PgStore,
    cache: Arc<ControlCache>,
    default_tool_uses: u64,
    /// The longest a reservation (or loose check) may take on the server.
    timeout: Duration,
}

impl PgBudgetGate {
    #[must_use]
    pub fn new(
        store: PgStore,
        cache: Arc<ControlCache>,
        default_tool_uses: u64,
        timeout: Duration,
    ) -> Self {
        Self {
            store,
            cache,
            default_tool_uses,
            timeout,
        }
    }

    async fn decide(&self, request: AdmitRequest<'_>) -> Result<Admission, AdmitError> {
        let identity = request.identity;
        let at = request.started_at;
        // Every live org has an entry, loaded with the keys; a key whose org
        // is missing means the snapshot is inconsistent. Never admit blind.
        let Some(rules) = self.cache.snapshot().rules(identity.org_id).cloned() else {
            tracing::error!("the key's org is missing from the control snapshot");
            return Err(AdmitError::StoreUnavailable);
        };
        let team_policies = rules.policies(identity.team_id, at);
        let org_policies = rules.org_policies(at);
        let costed = estimate::cost(
            &rules.prices,
            request.facts,
            request.body_len,
            at,
            self.default_tool_uses,
        )
        .map_err(|unpriced| {
            tracing::warn!(
                reason = unpriced.as_str(),
                "cannot price a request's estimate"
            );
            AdmitError::Unpriceable
        })?;
        if !costed.model_listed && team_policies.on_unknown_model == UnknownModel::Block {
            return Err(AdmitError::ModelNotPriced);
        }
        let enforcement = team_policies.enforcement;
        let charge = match enforcement {
            Enforcement::Strict => Charge {
                micros: costed.amount,
                tokens: costed
                    .estimate
                    .input_tokens
                    .saturating_add(costed.estimate.output_tokens),
            },
            Enforcement::Loose => Charge::NOTHING,
        };
        let alerts = |scope| {
            let policies = if scope == BudgetScope::Org {
                org_policies
            } else {
                team_policies
            };
            policies.on_budget_exhausted == BudgetExhausted::Alert
        };
        let check = Check {
            counters: Counters::of(identity, PeriodStarts::at(at)),
            limits: rules
                .limits(identity, at)
                .into_iter()
                .map(|limit| (limit, alerts(limit.scope)))
                .collect(),
        };
        let admission = Admission {
            enforcement,
            started_at: at,
            estimate: costed.estimate,
            estimated_cost: costed.amount,
            held: charge.micros,
            held_tokens: charge.tokens,
            model_listed: costed.model_listed,
            prices: Arc::clone(&rules.prices),
            over_limit: false,
        };
        let over_limit = match enforcement {
            Enforcement::Strict => self.reserve(&request, &admission, charge, &check).await?,
            Enforcement::Loose => self.check_loosely(&check).await?,
        };
        Ok(Admission {
            over_limit,
            ..admission
        })
    }

    /// Strict: holds `charge` against every counter. Returns whether a
    /// limit was passed (only under the `alert` policy).
    async fn reserve(
        &self,
        request: &AdmitRequest<'_>,
        admission: &Admission,
        charge: Charge,
        check: &Check,
    ) -> Result<bool, AdmitError> {
        // On its own bigger than a blocking limit: no need to ask the database.
        if let Some((limit, _)) = check
            .limits
            .iter()
            .find(|(limit, alert)| !alert && charge.exceeds(limit, Spent::NONE))
        {
            return Err(exhausted(limit));
        }
        // Everything up to the commit runs under the timeout; a timeout
        // drops the transaction, which rolls it back. The commit has its own
        // bound and is never cut short by the prepare timeout. The client
        // leaving can't cancel any of this: the proxy runs admission in its
        // own task, which hands the ticket to the request's recorder.
        let prepare = async {
            let mut tx = self.store.pool().begin().await?;
            let outcome =
                prepare_reservation(&mut tx, request, admission, check, self.timeout).await;
            Ok::<_, sqlx::Error>((tx, outcome))
        };
        let (tx, outcome) =
            match tokio::time::timeout(self.timeout + CLIENT_TIMEOUT_MARGIN, prepare).await {
                Ok(Ok(prepared)) => prepared,
                Ok(Err(error)) => return Err(unavailable(&error)),
                Err(_) => return Err(unavailable(&"timed out")),
            };
        match outcome {
            Ok(Prepared::Held { over_limit }) => {
                match tokio::time::timeout(self.timeout, tx.commit()).await {
                    Ok(Ok(())) => Ok(over_limit),
                    Ok(Err(error)) => Err(unavailable(&error)),
                    // The outcome is unknown: the hold may have committed
                    // with no request to settle it (a planned cleanup job
                    // releases such holds). Over-counting, never under.
                    Err(_) => Err(unavailable(&"commit timed out; the hold may stand")),
                }
            }
            Ok(Prepared::AlreadyHeld) => {
                rollback(tx, self.timeout).await;
                Ok(false)
            }
            Err(Failure::Refused(error)) => {
                rollback(tx, self.timeout).await;
                Err(error)
            }
            Err(Failure::Store(error)) => {
                rollback(tx, self.timeout).await;
                Err(unavailable(&error))
            }
        }
    }

    /// Loose: refuses only a budget already used up. Writes nothing.
    async fn check_loosely(&self, check: &Check) -> Result<bool, AdmitError> {
        if check.limits.is_empty() {
            return Ok(false);
        }
        let read = async {
            let mut conn = self.store.pool().acquire().await?;
            check.counters.spent(&mut conn, false).await
        };
        let spent = match tokio::time::timeout(self.timeout, read).await {
            Ok(Ok(spent)) => spent,
            Ok(Err(error)) => return Err(unavailable(&error)),
            Err(_) => return Err(unavailable(&"timed out")),
        };
        let mut over_limit = false;
        for (limit, alert) in &check.limits {
            let subject = check.counters.subject(limit.scope);
            if spent.of(subject, limit.period).reaches(limit) {
                if !alert {
                    return Err(exhausted(limit));
                }
                over_limit = true;
            }
        }
        Ok(over_limit)
    }
}

impl BudgetGate for PgBudgetGate {
    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        Box::pin(self.decide(request))
    }
}

/// What a request holds: its estimated cost and tokens (nothing in loose
/// mode).
#[derive(Debug, Clone, Copy)]
struct Charge {
    micros: Micros,
    tokens: u64,
}

impl Charge {
    const NOTHING: Self = Self {
        micros: Micros::ZERO,
        tokens: 0,
    };

    /// Whether this charge doesn't fit `limit` given `spent`: the limit is
    /// already reached (so a zero limit blocks everything), or adding the
    /// charge would pass it.
    fn exceeds(self, limit: &Limit, spent: Spent) -> bool {
        let over =
            |spent: i64, charge: i64, cap: i64| spent >= cap || spent.saturating_add(charge) > cap;
        let micros = limit
            .micros
            .is_some_and(|cap| over(spent.micros, self.micros.get(), cap.get()));
        let tokens = limit
            .tokens
            .is_some_and(|cap| over(spent.tokens, self.tokens_stored(), stored(cap)));
        micros || tokens
    }

    fn tokens_stored(self) -> i64 {
        stored(self.tokens)
    }
}

/// A token count as stored (limits and counts are at most 10^15).
fn stored(tokens: u64) -> i64 {
    i64::try_from(tokens).unwrap_or(i64::MAX)
}

/// One counter's running spend.
#[derive(Debug, Clone, Copy, Default)]
struct Spent {
    micros: i64,
    tokens: i64,
}

impl Spent {
    const NONE: Self = Self {
        micros: 0,
        tokens: 0,
    };

    /// Whether this spend has used up `limit` (loose mode's test).
    fn reaches(self, limit: &Limit) -> bool {
        let micros = limit.micros.is_some_and(|cap| self.micros >= cap.get());
        let tokens = limit.tokens.is_some_and(|cap| self.tokens >= stored(cap));
        micros || tokens
    }
}

/// What admission checks a request against: each limit, and whether its
/// policy is `alert` (let it through, flagged) rather than `block`.
struct Check {
    counters: Counters,
    limits: Vec<(Limit, bool)>,
}

/// The nine counters one request counts against, as parallel arrays for
/// `unnest`.
struct Counters {
    kinds: Vec<&'static str>,
    ids: Vec<Uuid>,
    periods: Vec<&'static str>,
    starts: Vec<Date>,
    org: Uuid,
    team: Uuid,
    membership: Uuid,
}

/// Spend by (subject, period); a counter not yet written has spent nothing.
struct SpentBy(HashMap<(Uuid, Period), Spent>);

impl SpentBy {
    fn of(&self, subject: Uuid, period: Period) -> Spent {
        self.0.get(&(subject, period)).copied().unwrap_or_default()
    }
}

impl Counters {
    fn of(identity: &Identity, starts: PeriodStarts) -> Self {
        let subjects = [
            ("org", identity.org_id),
            ("team", identity.team_id),
            ("membership", identity.membership_id),
        ];
        let all = subjects
            .into_iter()
            .flat_map(|subject| Period::ALL.map(|period| (subject, period)));
        let (mut kinds, mut ids, mut periods, mut dates) = (
            Vec::with_capacity(COUNTERS),
            Vec::with_capacity(COUNTERS),
            Vec::with_capacity(COUNTERS),
            Vec::with_capacity(COUNTERS),
        );
        for ((kind, id), period) in all {
            kinds.push(kind);
            ids.push(id);
            periods.push(period.as_str());
            dates.push(starts.get(period));
        }
        Self {
            kinds,
            ids,
            periods,
            starts: dates,
            org: identity.org_id,
            team: identity.team_id,
            membership: identity.membership_id,
        }
    }

    /// The counter subject a scope's budget is checked against.
    fn subject(&self, scope: BudgetScope) -> Uuid {
        match scope {
            BudgetScope::Org => self.org,
            BudgetScope::Team => self.team,
            BudgetScope::Developer => self.membership,
        }
    }

    /// Reads the counters; with `lock`, locks them in primary-key order.
    /// Settlement (Task 10) must lock the same way, in the same order.
    async fn spent(&self, conn: &mut PgConnection, lock: bool) -> Result<SpentBy, sqlx::Error> {
        const READ: &str = "
            SELECT subject_id, period, spent_micros, spent_tokens FROM spend_counters
            WHERE (subject_kind, subject_id, period, period_start) IN
                  (SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]))";
        const LOCK: &str = "
            SELECT subject_id, period, spent_micros, spent_tokens FROM spend_counters
            WHERE (subject_kind, subject_id, period, period_start) IN
                  (SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]))
            ORDER BY subject_kind, subject_id, period, period_start
            FOR NO KEY UPDATE";
        let rows: Vec<(Uuid, String, i64, i64)> = sqlx::query_as(if lock { LOCK } else { READ })
            .bind(&self.kinds)
            .bind(&self.ids)
            .bind(&self.periods)
            .bind(&self.starts)
            .fetch_all(conn)
            .await?;
        rows.into_iter()
            .map(|(subject, period, micros, tokens)| {
                let period = Period::from_stored(&period)
                    .ok_or_else(|| sqlx::Error::Decode("an unknown counter period".into()))?;
                Ok(((subject, period), Spent { micros, tokens }))
            })
            .collect::<Result<_, sqlx::Error>>()
            .map(SpentBy)
    }
}

/// How a prepared reservation turned out.
enum Prepared {
    /// Counters updated and the reserve written; commit it.
    Held { over_limit: bool },
    /// The request ID was already reserved: a replay. Roll back.
    AlreadyHeld,
}

/// Why a reservation attempt didn't succeed.
enum Failure {
    Refused(AdmitError),
    Store(sqlx::Error),
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        Self::Store(error)
    }
}

/// Everything in the reservation transaction but the commit.
async fn prepare_reservation(
    tx: &mut Transaction<'static, Postgres>,
    request: &AdmitRequest<'_>,
    admission: &Admission,
    check: &Check,
    timeout: Duration,
) -> Result<Prepared, Failure> {
    let counters = &check.counters;
    let charge = Charge {
        micros: admission.held,
        tokens: admission.held_tokens,
    };
    let millis = format!("{}ms", timeout.as_millis().max(1));
    sqlx::query(
        "SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $1, true)",
    )
    .bind(&millis)
    .execute(&mut **tx)
    .await?;
    // Create any counter not yet written, in key order, then lock all nine.
    sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
         SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]) AS c(k, i, p, s)
         ORDER BY k, i, p, s
         ON CONFLICT DO NOTHING",
    )
    .bind(&counters.kinds)
    .bind(&counters.ids)
    .bind(&counters.periods)
    .bind(&counters.starts)
    .execute(&mut **tx)
    .await?;
    let spent = counters.spent(tx, true).await?;
    if spent.0.len() != COUNTERS {
        return Err(Failure::Store(sqlx::Error::Protocol(
            "not every spend counter could be locked".into(),
        )));
    }
    let mut over_limit = false;
    for (limit, alert) in &check.limits {
        if charge.exceeds(limit, spent.of(counters.subject(limit.scope), limit.period)) {
            if !alert {
                return Err(Failure::Refused(exhausted(limit)));
            }
            over_limit = true;
        }
    }
    // Add the hold and write the reserve in one statement. On a replay the
    // insert writes nothing, and the caller rolls the update back.
    let identity = request.identity;
    let flags: Vec<&str> = if over_limit {
        vec![OVER_LIMIT_FLAG]
    } else {
        Vec::new()
    };
    let written = sqlx::query(
        "WITH held AS (
             UPDATE spend_counters
             SET spent_micros = spent_micros + $5, spent_tokens = spent_tokens + $6
             WHERE (subject_kind, subject_id, period, period_start) IN
                   (SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]))
         )
         INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
             flags, provider, enforcement)
         VALUES ($7, 'reserve', $8, $9, $10, $11, $12, $5, $6, $13, $14, $15, $16, 'strict')
         ON CONFLICT (request_id, kind) DO NOTHING",
    )
    .bind(&counters.kinds)
    .bind(&counters.ids)
    .bind(&counters.periods)
    .bind(&counters.starts)
    .bind(charge.micros.get())
    .bind(charge.tokens_stored())
    .bind(request.request_id.as_str())
    .bind(admission.started_at.to_offset(UtcOffset::UTC))
    .bind(identity.org_id)
    .bind(identity.team_id)
    .bind(identity.membership_id)
    .bind(identity.key_id)
    .bind(request.facts.model.as_deref())
    .bind(admission.prices.catalog().version())
    .bind(&flags)
    .bind(admission.provider())
    .execute(&mut **tx)
    .await?;
    if written.rows_affected() == 0 {
        // Request IDs are generated by the gateway, so this needs a bug.
        tracing::warn!("request was already reserved; not holding it twice");
        return Ok(Prepared::AlreadyHeld);
    }
    Ok(Prepared::Held { over_limit })
}

/// Ends a transaction now rather than when its connection is next used, so
/// its counter locks don't linger. Bounded: on a dead connection, giving up
/// drops the transaction, which Postgres rolls back when the session ends.
async fn rollback(tx: Transaction<'static, Postgres>, timeout: Duration) {
    match tokio::time::timeout(timeout, tx.rollback()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "cannot roll back a budget reservation"),
        Err(_) => tracing::warn!("rolling back a budget reservation timed out"),
    }
}

fn exhausted(limit: &Limit) -> AdmitError {
    AdmitError::Exhausted {
        scope: limit.scope,
        period: limit.period,
    }
}

fn unavailable(error: &dyn std::fmt::Display) -> AdmitError {
    tracing::warn!(%error, "budget store unavailable; refusing the request");
    AdmitError::StoreUnavailable
}
