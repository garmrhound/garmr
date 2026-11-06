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
//! mid-period sees the real spend.
//!
//! **Outages.** A connection failure marks the store down (`outage`);
//! until a probe reaches it, requests skip Postgres: under
//! `on_store_unavailable = allow` they are judged against the in-memory
//! counters (strict holds there too, and its hold is buffered), flagged
//! `during_outage`; under `block` they get a 503. While the buffer replays
//! (`Recovering`), requests are written to Postgres again but judged by the
//! in-memory counters, which include the buffered spend. A timeout or an
//! exhausted pool is a 503 for that request, and asks the writer to probe:
//! only a failed probe marks the store down. Any other database error is a
//! 503 for that request only.

use std::{sync::Arc, time::Duration};

use futures_util::future::BoxFuture;
use sqlx::{AssertSqlSafe, Connection, Postgres, Transaction, pool::PoolConnection};
use time::UtcOffset;

use super::{
    Fault, PgStore, begin_with_timeouts,
    check::{Charge, Check, exhausted},
    counters::{Counters, Spent},
    fault,
    ledger::WRITE_TIMEOUT,
    outage::{Health, Outage, OutageHold},
    set_timeouts,
};
use crate::{
    budget::{
        Admission, AdmitError, AdmitRequest, BudgetGate, BudgetScope, estimate,
        settle::DURING_OUTAGE_FLAG,
    },
    control::ControlCache,
    identity::Identity,
    period::PeriodStarts,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
};

const OVER_LIMIT_FLAG: &str = "over_limit";
/// The gateway waits this much longer than the server-side timeouts, so the
/// server gives up first and the transaction ends cleanly.
const CLIENT_TIMEOUT_MARGIN: Duration = Duration::from_millis(50);
/// The longest admission waits for a free connection. Queueing for one is
/// how a burst is absorbed, so this is longer than the reservation's own
/// timeout, but shorter than the pool's: past it the request gets a 503.
const CONNECTION_WAIT: Duration = Duration::from_secs(2);

/// Admits requests against the budgets in Postgres.
pub struct PgBudgetGate {
    store: PgStore,
    cache: Arc<ControlCache>,
    default_tool_uses: u64,
    /// The longest a reservation (or loose check) may take on the server.
    timeout: Duration,
    /// `BEGIN` with `timeout` as the statement and lock timeouts: one round
    /// trip instead of two.
    begin: String,
    outage: Arc<Outage>,
}

impl PgBudgetGate {
    #[must_use]
    pub fn new(
        store: PgStore,
        cache: Arc<ControlCache>,
        default_tool_uses: u64,
        timeout: Duration,
        outage: Arc<Outage>,
    ) -> Self {
        Self {
            store,
            cache,
            default_tool_uses,
            timeout,
            begin: begin_with_timeouts(timeout),
            outage,
        }
    }

    async fn decide(&self, request: AdmitRequest<'_>) -> Result<Admission, AdmitError> {
        let Planned {
            check,
            admission,
            charge,
            on_outage,
        } = self.plan(&request)?;
        let health = self.outage.health();
        if health == Health::Down {
            return self.during_outage(on_outage, &request, admission, charge, &check);
        }
        // Recovering: Postgres answers but lacks the buffered spend, so the
        // in-memory counters judge; the request is written to Postgres.
        let judge_in_memory = health == Health::Recovering;
        let attempt = match admission.enforcement {
            Enforcement::Strict => {
                self.reserve(&request, &admission, charge, &check, judge_in_memory)
                    .await
            }
            Enforcement::Loose if judge_in_memory => check
                .judge(
                    Enforcement::Loose,
                    Charge::NOTHING,
                    &self.outage.spent(&check.counters),
                )
                .map_err(Failure::Refused),
            Enforcement::Loose => self.check_loosely(&check).await,
        };
        match attempt {
            Ok(over_limit) => Ok(Admission {
                over_limit,
                ..admission
            }),
            Err(Failure::Refused(error)) => Err(error),
            Err(Failure::Down(why)) => {
                self.outage.mark_down(&why);
                self.during_outage(on_outage, &request, admission, charge, &check)
            }
            Err(Failure::Busy(why)) => {
                // Slow or out of connections: maybe down, maybe contention.
                // This request gets a 503; the writer probes the store.
                self.outage.suspect();
                Err(unavailable(&why))
            }
            Err(Failure::Broken(why)) => Err(unavailable(&why)),
        }
    }

    /// Everything admission decides before it asks for the spend: the
    /// limits and policies in force, the estimate, and what to hold.
    fn plan(&self, request: &AdmitRequest<'_>) -> Result<Planned, AdmitError> {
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
        Ok(Planned {
            check: Check {
                counters: Counters::of(identity, PeriodStarts::at(at)),
                limits: rules
                    .limits(identity, at)
                    .into_iter()
                    .map(|limit| (limit, alerts(limit.scope)))
                    .collect(),
            },
            admission: Admission {
                enforcement,
                started_at: at,
                estimate: costed.estimate,
                estimated_cost: costed.amount,
                held: charge.micros,
                held_tokens: charge.tokens,
                model_listed: costed.model_listed,
                prices: Arc::clone(&rules.prices),
                over_limit: false,
                during_outage: false,
            },
            charge,
            on_outage: team_policies.on_store_unavailable,
        })
    }

    /// The store is down: refuse under `block`; under `allow`, judge and
    /// hold in memory, buffering a strict hold for replay.
    fn during_outage(
        &self,
        policy: StoreUnavailable,
        request: &AdmitRequest<'_>,
        admission: Admission,
        charge: Charge,
        check: &Check,
    ) -> Result<Admission, AdmitError> {
        if policy == StoreUnavailable::Block {
            // The outage itself is logged once, as an error.
            tracing::debug!("budget store unavailable and the outage policy is block; refusing");
            return Err(AdmitError::StoreUnavailable);
        }
        let admission = Admission {
            during_outage: true,
            ..admission
        };
        let hold = (admission.enforcement == Enforcement::Strict).then(|| OutageHold {
            request_id: request.request_id.as_str().to_owned(),
            identity: Arc::new(request.identity.clone()),
            model: request.facts.model.clone(),
            admission: admission.clone(),
        });
        let over_limit = self
            .outage
            .admit(check, admission.enforcement, charge, hold)?;
        Ok(Admission {
            over_limit,
            ..admission
        })
    }

    /// Strict: holds `charge` against every counter, judged by the locked
    /// counters or, with `judge_in_memory`, by the in-memory ones (read
    /// while the rows are locked, so requests sharing a counter see each
    /// other's holds). Returns whether a limit was passed (only under the
    /// `alert` policy).
    async fn reserve(
        &self,
        request: &AdmitRequest<'_>,
        admission: &Admission,
        charge: Charge,
        check: &Check,
        judge_in_memory: bool,
    ) -> Result<bool, Failure> {
        // On its own bigger than a blocking limit: no need to ask the database.
        if let Some((limit, _)) = check
            .limits
            .iter()
            .find(|(limit, alert)| !alert && charge.exceeds(limit, Spent::NONE))
        {
            return Err(Failure::Refused(exhausted(limit)));
        }
        // Everything up to the commit runs under the timeout; a timeout
        // drops the transaction, which rolls it back. The commit has its own
        // bound and is never cut short by the prepare timeout. The client
        // leaving can't cancel any of this: the proxy runs admission in its
        // own task, which hands the ticket to the request's recorder.
        //
        // Waiting for a connection isn't part of that: it is bounded by the
        // pool's own acquire timeout, so a burst queues for connections
        // instead of failing with 503s.
        let in_memory = judge_in_memory.then_some(&*self.outage);
        let mut conn = self.connection().await?;
        let prepare = async {
            let mut tx = conn.begin_with(AssertSqlSafe(self.begin.clone())).await?;
            let outcome = prepare_reservation(&mut tx, request, admission, check, in_memory).await;
            Ok::<_, sqlx::Error>((tx, outcome))
        };
        let (tx, outcome) =
            match tokio::time::timeout(self.timeout + CLIENT_TIMEOUT_MARGIN, prepare).await {
                Ok(Ok(prepared)) => prepared,
                Ok(Err(error)) => return Err(Failure::from(error)),
                Err(_) => return Err(Failure::Busy("the reservation timed out".into())),
            };
        let over_limit = match outcome {
            Ok(Prepared::Held { over_limit }) => over_limit,
            Ok(Prepared::AlreadyHeld) => {
                rollback(tx, self.timeout).await;
                return Ok(false);
            }
            Err(failure) => {
                rollback(tx, self.timeout).await;
                return Err(failure);
            }
        };
        // Counted in memory before the commit, while the rows are locked,
        // so the next request on these counters sees it; undone if the
        // commit fails or its outcome is unknown (the outage path, if
        // taken, counts it again).
        let (micros, tokens) = (charge.micros.get(), charge.tokens_stored());
        self.outage.counted(&check.counters, micros, tokens);
        let committed = tokio::time::timeout(self.timeout, tx.commit()).await;
        if !matches!(committed, Ok(Ok(()))) {
            self.outage.counted(&check.counters, -micros, -tokens);
        }
        match committed {
            Ok(Ok(())) => Ok(over_limit),
            Ok(Err(error)) => Err(Failure::from(error)),
            // The outcome is unknown: the hold may have committed with no
            // request to settle it (a planned cleanup job releases such
            // holds). Over-counting, never under; a hold replayed from the
            // outage buffer with the same request ID adds nothing twice.
            Err(_) => Err(Failure::Busy(
                "the reservation's commit timed out; the hold may stand".into(),
            )),
        }
    }

    /// A connection for admission: waits at most [`CONNECTION_WAIT`]
    /// (busy: a 503) or the pool's own timeout, whichever is shorter.
    async fn connection(&self) -> Result<PoolConnection<Postgres>, Failure> {
        match tokio::time::timeout(CONNECTION_WAIT, self.store.pool().acquire()).await {
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(error)) => Err(Failure::from(error)),
            Err(_) => Err(Failure::Busy("no free database connection".into())),
        }
    }

    /// Loose: refuses only a budget already used up. Writes nothing.
    async fn check_loosely(&self, check: &Check) -> Result<bool, Failure> {
        if check.limits.is_empty() {
            return Ok(false);
        }
        // As for a reservation, the wait for a connection isn't timed here.
        let mut conn = self.connection().await?;
        let read = check.counters.spent(&mut conn, false);
        let spent = match tokio::time::timeout(self.timeout, read).await {
            Ok(Ok(spent)) => spent,
            Ok(Err(error)) => return Err(Failure::from(error)),
            Err(_) => return Err(Failure::Busy("the budget check timed out".into())),
        };
        check
            .judge(Enforcement::Loose, Charge::NOTHING, &spent)
            .map_err(Failure::Refused)
    }
}

/// What [`PgBudgetGate::plan`] decided.
struct Planned {
    check: Check,
    admission: Admission,
    charge: Charge,
    on_outage: StoreUnavailable,
}

impl BudgetGate for PgBudgetGate {
    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        Box::pin(async move {
            // Room for this request's settlement, kept from the start: no
            // room is a retryable 503 now, never a settlement lost later.
            let Some(slot) = self.outage.reserve_settlement() else {
                return Err(AdmitError::StoreUnavailable);
            };
            let decided = self.decide(request).await;
            if decided.is_ok() {
                slot.keep();
            }
            decided
        })
    }
}

/// How a prepared reservation turned out.
enum Prepared {
    /// Counters updated and the reserve written; commit it.
    Held { over_limit: bool },
    /// The request ID was already reserved: a replay. Roll back.
    AlreadyHeld,
}

/// Why admission through Postgres didn't succeed.
enum Failure {
    /// A budget refused the request.
    Refused(AdmitError),
    /// The connection failed: the store is down.
    Down(String),
    /// Too slow, or no free connection: a 503, and a probe.
    Busy(String),
    /// Any other database error: this request gets a 503.
    Broken(String),
}

impl From<sqlx::Error> for Failure {
    fn from(error: sqlx::Error) -> Self {
        match fault(&error) {
            Fault::Down => Self::Down(error.to_string()),
            Fault::Busy => Self::Busy(error.to_string()),
            Fault::Other => Self::Broken(error.to_string()),
        }
    }
}

/// Everything in the reservation transaction but the commit.
async fn prepare_reservation(
    tx: &mut Transaction<'_, Postgres>,
    request: &AdmitRequest<'_>,
    admission: &Admission,
    check: &Check,
    in_memory: Option<&Outage>,
) -> Result<Prepared, Failure> {
    let charge = Charge {
        micros: admission.held,
        tokens: admission.held_tokens,
    };
    let locked = check.counters.lock(tx).await?;
    let spent = match in_memory {
        Some(outage) => outage.spent(&check.counters),
        None => locked,
    };
    let over_limit = check
        .judge(Enforcement::Strict, charge, &spent)
        .map_err(Failure::Refused)?;
    let flags: &[&str] = if over_limit { &[OVER_LIMIT_FLAG] } else { &[] };
    let reserve = Reserve {
        request_id: request.request_id.as_str(),
        identity: request.identity,
        model: request.facts.model.as_deref(),
        admission,
        flags,
    };
    if hold_and_reserve(tx, &check.counters, &reserve).await? == 0 {
        // Request IDs are generated by the gateway, so this needs a bug.
        tracing::warn!("request was already reserved; not holding it twice");
        return Ok(Prepared::AlreadyHeld);
    }
    Ok(Prepared::Held { over_limit })
}

/// A strict `reserve` entry and what it holds.
struct Reserve<'a> {
    request_id: &'a str,
    identity: &'a Identity,
    model: Option<&'a str>,
    admission: &'a Admission,
    flags: &'a [&'a str],
}

/// Adds the hold to the nine counters (which the caller has locked) and
/// writes the `reserve` entry, in one statement. Returns the entries
/// written: 0 on a replay, and the caller must roll the update back.
async fn hold_and_reserve(
    tx: &mut Transaction<'_, Postgres>,
    counters: &Counters,
    reserve: &Reserve<'_>,
) -> Result<u64, sqlx::Error> {
    let identity = reserve.identity;
    let admission = reserve.admission;
    let charge = Charge {
        micros: admission.held,
        tokens: admission.held_tokens,
    };
    let (kinds, ids, periods, starts) = counters.keys();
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
    .bind(kinds)
    .bind(ids)
    .bind(periods)
    .bind(starts)
    .bind(charge.micros.get())
    .bind(charge.tokens_stored())
    .bind(reserve.request_id)
    .bind(admission.started_at.to_offset(UtcOffset::UTC))
    .bind(identity.org_id)
    .bind(identity.team_id)
    .bind(identity.membership_id)
    .bind(identity.key_id)
    .bind(reserve.model)
    .bind(admission.prices.catalog().version())
    .bind(reserve.flags)
    .bind(admission.provider())
    .execute(&mut **tx)
    .await?;
    Ok(written.rows_affected())
}

/// Replays a strict hold taken during an outage: its `reserve` entry,
/// flagged `during_outage`, and its hold on the counters. A hold already
/// written (its reservation committed just as the store went down) adds
/// nothing.
pub(super) async fn write_hold(store: &PgStore, hold: &OutageHold) -> Result<(), sqlx::Error> {
    let admission = &hold.admission;
    let mut flags = vec![DURING_OUTAGE_FLAG];
    if admission.over_limit {
        flags.push(OVER_LIMIT_FLAG);
    }
    let reserve = Reserve {
        request_id: &hold.request_id,
        identity: &hold.identity,
        model: hold.model.as_deref(),
        admission,
        flags: &flags,
    };
    let counters = Counters::of(&hold.identity, PeriodStarts::at(admission.started_at));
    let mut tx = store.pool().begin().await?;
    set_timeouts(&mut tx, WRITE_TIMEOUT).await?;
    counters.lock(&mut tx).await?;
    if hold_and_reserve(&mut tx, &counters, &reserve).await? == 0 {
        tx.rollback().await
    } else {
        tx.commit().await
    }
}

/// Ends a transaction now rather than when its connection is next used, so
/// its counter locks don't linger. Bounded: on a dead connection, giving up
/// drops the transaction, which Postgres rolls back when the session ends.
async fn rollback(tx: Transaction<'_, Postgres>, timeout: Duration) {
    match tokio::time::timeout(timeout, tx.rollback()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "cannot roll back a budget reservation"),
        Err(_) => tracing::warn!("rolling back a budget reservation timed out"),
    }
}

fn unavailable(error: &dyn std::fmt::Display) -> AdmitError {
    tracing::warn!(%error, "budget store unavailable; refusing the request");
    AdmitError::StoreUnavailable
}
