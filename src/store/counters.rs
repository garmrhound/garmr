//! The spend counters one request counts against (org, team, membership
//! and key, and an end user a trusted key asserted, × day, week, month:
//! twelve, or fifteen), and the one way to lock them: create any missing,
//! then lock them all in primary-key order. Admission and
//! settlement both lock this way, so they can't deadlock each other.

use std::collections::HashMap;

use sqlx::PgConnection;
use time::Date;
use uuid::Uuid;

use crate::{
    budget::{BudgetScope, rules::Limit},
    identity::Identity,
    period::{Period, PeriodStarts},
};

/// A token count as stored (limits and counts are at most 10^15).
pub(super) fn stored(tokens: u64) -> i64 {
    i64::try_from(tokens).unwrap_or(i64::MAX)
}

/// One counter's running spend.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Spent {
    pub(super) micros: i64,
    pub(super) tokens: i64,
}

impl Spent {
    pub(super) const NONE: Self = Self {
        micros: 0,
        tokens: 0,
    };

    /// Whether this spend has used up `limit` (loose mode's test).
    pub(super) fn reaches(self, limit: &Limit) -> bool {
        let micros = limit.micros.is_some_and(|cap| self.micros >= cap.get());
        let tokens = limit.tokens.is_some_and(|cap| self.tokens >= stored(cap));
        micros || tokens
    }
}

/// The twelve counters one request counts against, as parallel arrays for
/// `unnest`.
pub(super) struct Counters {
    kinds: Vec<&'static str>,
    ids: Vec<Uuid>,
    periods: Vec<&'static str>,
    starts: Vec<Date>,
    entries: Vec<CounterKey>,
    org: Uuid,
    team: Uuid,
    membership: Uuid,
    key: Uuid,
    end_user: Option<Uuid>,
}

/// One counter: its subject, period and the period's first day. Subjects
/// are UUIDs, unique across kinds, so the kind isn't needed.
pub(super) type CounterKey = (Uuid, Period, Date);

/// Spend by (subject, period); a counter not yet written has spent nothing.
pub(super) struct SpentBy(HashMap<(Uuid, Period), Spent>);

impl FromIterator<((Uuid, Period), Spent)> for SpentBy {
    fn from_iter<I: IntoIterator<Item = ((Uuid, Period), Spent)>>(spent: I) -> Self {
        Self(spent.into_iter().collect())
    }
}

impl SpentBy {
    /// Whether adding `micros` and `tokens` would take any counter below
    /// zero: an accounting bug, since a refund never exceeds its hold.
    pub(super) fn would_go_negative(&self, micros: i64, tokens: i64) -> bool {
        self.0.values().any(|spent| {
            spent.micros.saturating_add(micros) < 0 || spent.tokens.saturating_add(tokens) < 0
        })
    }

    pub(super) fn of(&self, subject: Uuid, period: Period) -> Spent {
        self.0.get(&(subject, period)).copied().unwrap_or_default()
    }

    /// This spend with every live budget claim on each counter added, as
    /// strict's near zone judges it (`counters + every live claim +
    /// estimate <= cap`). A measure some live claim left unbounded adds
    /// nothing here: [`ClaimsBy::unbounded`] must be checked first.
    pub(super) fn with_claims(&self, claims: &ClaimsBy) -> Self {
        let mut spent = self.0.clone();
        for (&key, claimed) in claims.all() {
            let entry = spent.entry(key).or_default();
            entry.micros = entry.micros.saturating_add(claimed.micros.unwrap_or(0));
            entry.tokens = entry.tokens.saturating_add(claimed.tokens.unwrap_or(0));
        }
        Self(spent)
    }

    /// This spend with `held` added on each counter named: a gateway's own
    /// far-zone holds, which Postgres (and so the resync's copy) doesn't
    /// count until their settlements commit.
    pub(super) fn with_held(
        &self,
        held: impl IntoIterator<Item = ((Uuid, Period), super::claims::Held)>,
    ) -> Self {
        let mut spent = self.0.clone();
        for (key, held) in held {
            let entry = spent.entry(key).or_default();
            entry.micros = entry.micros.saturating_add(held.micros);
            entry.tokens = entry.tokens.saturating_add(held.tokens);
        }
        Self(spent)
    }

    /// The spend before a charge of `micros` and `tokens` that is already
    /// counted in every counter, never below zero.
    pub(super) fn without(&self, micros: i64, tokens: i64) -> Self {
        self.0
            .iter()
            .map(|(&key, spent)| {
                let before = Spent {
                    micros: spent.micros.saturating_sub(micros).max(0),
                    tokens: spent.tokens.saturating_sub(tokens).max(0),
                };
                (key, before)
            })
            .collect()
    }
}

/// Every live budget claim on one counter, summed per measure. `None`: a
/// live claim didn't claim that measure (it was uncapped when the claim was
/// written), so that gateway's exposure in it is unbounded.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Claimed {
    pub(super) micros: Option<i64>,
    pub(super) tokens: Option<i64>,
}

/// Live claims by (subject, period), the asking gateway's own apart from
/// every other gateway's; a counter with none is absent.
#[derive(Debug, Default)]
pub(super) struct ClaimsBy {
    others: HashMap<(Uuid, Period), Claimed>,
    own: HashMap<(Uuid, Period), Claimed>,
}

impl FromIterator<((Uuid, Period), Claimed)> for ClaimsBy {
    /// Claims of other gateways.
    fn from_iter<I: IntoIterator<Item = ((Uuid, Period), Claimed)>>(claims: I) -> Self {
        Self {
            others: claims.into_iter().collect(),
            own: HashMap::new(),
        }
    }
}

impl ClaimsBy {
    /// Whether some live claim on `subject`'s `period` counter is unbounded
    /// in a measure `limit` caps: then the near zone can't tell how much
    /// that gateway may admit there, and refuses for now (a retryable 503)
    /// rather than pass the cap. The claim is resized at its gateway's next
    /// renewal, or goes when its heartbeat lapses.
    pub(super) fn unbounded(&self, subject: Uuid, limit: &Limit) -> bool {
        let unbounded = |claimed: &Claimed| {
            (limit.micros.is_some() && claimed.micros.is_none())
                || (limit.tokens.is_some() && claimed.tokens.is_none())
        };
        let key = (subject, limit.period);
        self.others.get(&key).is_some_and(unbounded) || self.own.get(&key).is_some_and(unbounded)
    }

    /// These claims with the asking gateway's own counted as at least
    /// `held` (its unsettled far-zone holds) on each counter named. A claim
    /// is sized on its gateway's holds when written, so this rarely changes
    /// anything while it is live; once its heartbeat has lapsed (an outage
    /// that outlasted it) the claim no longer counts, and the holds, which
    /// no counter counts until their settlements commit, still do.
    pub(super) fn with_own_holds(
        mut self,
        held: impl IntoIterator<Item = ((Uuid, Period), super::claims::Held)>,
    ) -> Self {
        for (key, held) in held {
            let own = self.own.entry(key).or_insert(Claimed {
                micros: Some(0),
                tokens: Some(0),
            });
            own.micros = own.micros.map(|claimed| claimed.max(held.micros));
            own.tokens = own.tokens.map(|claimed| claimed.max(held.tokens));
        }
        self
    }

    fn all(&self) -> impl Iterator<Item = (&(Uuid, Period), &Claimed)> {
        self.others.iter().chain(&self.own)
    }
}

impl Counters {
    pub(super) fn of(identity: &Identity, starts: PeriodStarts) -> Self {
        Self::with_end_user(identity, None, starts)
    }

    pub(super) fn with_end_user(
        identity: &Identity,
        end_user: Option<Uuid>,
        starts: PeriodStarts,
    ) -> Self {
        let mut subjects = Vec::with_capacity(if end_user.is_some() { 5 } else { 4 });
        subjects.push(("org", identity.org_id));
        subjects.push(("team", identity.team_id));
        subjects.push(("membership", identity.membership_id));
        subjects.push(("key", identity.key_id));
        if let Some(eu) = end_user {
            subjects.push(("end_user", eu));
        }
        let cap = subjects.len() * Period::ALL.len();
        let all = subjects
            .into_iter()
            .flat_map(|subject| Period::ALL.map(|period| (subject, period)));
        let (mut kinds, mut ids, mut periods, mut dates, mut entries) = (
            Vec::with_capacity(cap),
            Vec::with_capacity(cap),
            Vec::with_capacity(cap),
            Vec::with_capacity(cap),
            Vec::with_capacity(cap),
        );
        for ((kind, id), period) in all {
            kinds.push(kind);
            ids.push(id);
            periods.push(period.as_str());
            dates.push(starts.get(period));
            entries.push((id, period, starts.get(period)));
        }
        Self {
            kinds,
            ids,
            periods,
            starts: dates,
            entries,
            org: identity.org_id,
            team: identity.team_id,
            membership: identity.membership_id,
            key: identity.key_id,
            end_user,
        }
    }

    /// The counter subject a scope's budget is checked against.
    pub(super) fn subject(&self, scope: BudgetScope) -> Uuid {
        match scope {
            BudgetScope::Org => self.org,
            BudgetScope::Team => self.team,
            BudgetScope::Developer => self.membership,
            BudgetScope::Key => self.key,
            BudgetScope::EndUser => self.end_user.unwrap_or(self.key),
        }
    }

    /// Reads the counters; with `lock`, locks them in primary-key order.
    /// Settlement locks them the same way, in the same order (`lock`).
    pub(super) async fn spent(
        &self,
        conn: &mut PgConnection,
        lock: bool,
    ) -> Result<SpentBy, sqlx::Error> {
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

    /// Creates any counter not yet written (in key order), then locks all
    /// twelve in key order and returns their spend.
    ///
    /// Insert first, then lock, as the settlement batch does: a session
    /// that waited on another's uncommitted insert while already holding
    /// counter locks could deadlock with it (at a period rollover, or a new
    /// subject's first requests). The insert takes no lock on rows that
    /// already exist.
    pub(super) async fn lock(&self, conn: &mut PgConnection) -> Result<SpentBy, sqlx::Error> {
        sqlx::query(
            "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
             SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[])
                 AS c(k, i, p, s)
             ORDER BY k, i, p, s
             ON CONFLICT DO NOTHING",
        )
        .bind(&self.kinds)
        .bind(&self.ids)
        .bind(&self.periods)
        .bind(&self.starts)
        .execute(&mut *conn)
        .await?;
        let spent = self.spent(conn, true).await?;
        if spent.0.len() == self.entries.len() {
            Ok(spent)
        } else {
            // Not a connection failure (those are `Protocol` or `Io`), so
            // an outage isn't assumed: the request gets a 503.
            Err(sqlx::Error::RowNotFound)
        }
    }

    /// Every live budget claim on the twelve counters, summed per counter,
    /// after deleting the dead ones on them (their gateway's heartbeat is
    /// past its window: that room is free, and they must never count
    /// again; a dead row another session has locked, such as a resync
    /// voiding its gateway's claims, is skipped rather than waited for, so
    /// this never queues or deadlocks behind it while holding the counter
    /// locks, and the liveness filter leaves it out anyway). One statement
    /// over the twelve keys, inside the caller's
    /// transaction and after [`Counters::lock`]: a claim is written only
    /// under its counter's lock, so a new statement here sees every claim
    /// committed while this transaction waited for the locks, and none can
    /// be written until it ends.
    ///
    /// Liveness is judged on Postgres's clock at the transaction's start
    /// (`now()`), as [`BudgetClaims`](super::BudgetClaims) judges it: a
    /// claim whose gateway lapsed while this transaction waited still
    /// counts, which only over-counts.
    ///
    /// `own`, the asking gateway's id if it keeps claims, keeps its own
    /// claim apart ([`ClaimsBy::with_own_holds`]).
    pub(super) async fn live_claims(
        &self,
        conn: &mut PgConnection,
        own: Option<Uuid>,
    ) -> Result<ClaimsBy, sqlx::Error> {
        let rows: Vec<(Uuid, String, bool, i64, bool, i64, bool)> = sqlx::query_as(
            "WITH keys AS (
                 SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[])
                     AS k(kind, id, period, start)
             ),
             dead AS (
                 DELETE FROM budget_claims
                 WHERE ctid IN (
                     SELECT c.ctid FROM budget_claims c JOIN keys k
                         ON (c.subject_kind, c.subject_id, c.period, c.period_start)
                            = (k.kind, k.id, k.period, k.start)
                     WHERE NOT EXISTS (SELECT 1 FROM gateway_heartbeats h
                                       WHERE h.gateway_id = c.gateway_id
                                         AND h.live_for_ms IS NOT NULL
                                         AND h.last_seen >= now() - h.live_for_ms * interval '1 millisecond')
                     FOR UPDATE OF c SKIP LOCKED
                 )
             )
             SELECT c.subject_id, c.period, coalesce(c.gateway_id = $5::uuid, false) AS own,
                    LEAST(coalesce(sum(c.claim_micros), 0), 9223372036854775807)::bigint,
                    coalesce(bool_or(c.claim_micros IS NULL), false),
                    LEAST(coalesce(sum(c.claim_tokens), 0), 9223372036854775807)::bigint,
                    coalesce(bool_or(c.claim_tokens IS NULL), false)
             FROM budget_claims c
             JOIN keys k ON (c.subject_kind, c.subject_id, c.period, c.period_start)
                            = (k.kind, k.id, k.period, k.start)
             JOIN gateway_heartbeats h ON h.gateway_id = c.gateway_id
             WHERE h.live_for_ms IS NOT NULL
               AND h.last_seen >= now() - h.live_for_ms * interval '1 millisecond'
             GROUP BY c.subject_kind, c.subject_id, c.period, c.period_start, own",
        )
        .bind(&self.kinds)
        .bind(&self.ids)
        .bind(&self.periods)
        .bind(&self.starts)
        .bind(own)
        .fetch_all(conn)
        .await?;
        let mut claims = ClaimsBy::default();
        for (subject, period, is_own, micros, micros_unbounded, tokens, tokens_unbounded) in rows {
            let period = Period::from_stored(&period)
                .ok_or_else(|| sqlx::Error::Decode("an unknown claim period".into()))?;
            let claimed = Claimed {
                micros: (!micros_unbounded).then_some(micros),
                tokens: (!tokens_unbounded).then_some(tokens),
            };
            let by = if is_own {
                &mut claims.own
            } else {
                &mut claims.others
            };
            by.insert((subject, period), claimed);
        }
        Ok(claims)
    }

    /// Adds `micros` and `tokens` (either may be negative) to all twelve,
    /// which the caller has locked (so this statement's own row order
    /// doesn't matter). Never below zero: a refund larger than what was
    /// counted (only a bug could cause one) stops at zero; the caller
    /// checks [`SpentBy::would_go_negative`] first and logs it.
    pub(super) async fn add(
        &self,
        conn: &mut PgConnection,
        micros: i64,
        tokens: i64,
    ) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE spend_counters
             SET spent_micros = GREATEST(spent_micros + $5, 0),
                 spent_tokens = GREATEST(spent_tokens + $6, 0)
             WHERE (subject_kind, subject_id, period, period_start) IN
                   (SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]))",
        )
        .bind(&self.kinds)
        .bind(&self.ids)
        .bind(&self.periods)
        .bind(&self.starts)
        .bind(micros)
        .bind(tokens)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// The twelve counters' keys.
    pub(super) fn entries(&self) -> &[CounterKey] {
        &self.entries
    }

    /// The arrays, for statements that update the counters themselves.
    pub(super) fn keys(&self) -> (&[&'static str], &[Uuid], &[&'static str], &[Date]) {
        (&self.kinds, &self.ids, &self.periods, &self.starts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spend_without_a_counted_charge_takes_off_micros_and_tokens_each_never_below_zero() {
        // Arrange: one counter at $0.000100 and 50 tokens.
        let subject = Uuid::nil();
        let spent: SpentBy = [(
            (subject, Period::Daily),
            Spent {
                micros: 100,
                tokens: 50,
            },
        )]
        .into_iter()
        .collect();

        // Act
        let fewer_micros = spent.without(30, 80).of(subject, Period::Daily);
        let fewer_tokens = spent.without(200, 10).of(subject, Period::Daily);

        // Assert
        assert_eq!((fewer_micros.micros, fewer_micros.tokens), (70, 0));
        assert_eq!((fewer_tokens.micros, fewer_tokens.tokens), (0, 40));
        let untouched = spent.of(subject, Period::Daily);
        assert_eq!((untouched.micros, untouched.tokens), (100, 50));
    }

    fn held(micros: i64, tokens: i64) -> super::super::claims::Held {
        super::super::claims::Held { micros, tokens }
    }

    #[test]
    fn own_holds_count_where_the_gateways_claim_no_longer_does() {
        // Arrange: another gateway's live claim; this gateway has none
        // (its heartbeat lapsed) but holds 300 micros and 7 tokens.
        let subject = Uuid::nil();
        let key = (subject, Period::Daily);
        let others: ClaimsBy = [(
            key,
            Claimed {
                micros: Some(1_000),
                tokens: Some(10),
            },
        )]
        .into_iter()
        .collect();
        let spent: SpentBy = [(key, Spent::NONE)].into_iter().collect();

        // Act
        let claims = others.with_own_holds([(key, held(300, 7))]);

        // Assert: the other's claim and this gateway's holds.
        let judged = spent.with_claims(&claims).of(subject, Period::Daily);
        assert_eq!((judged.micros, judged.tokens), (1_300, 17));
    }

    #[test]
    fn a_live_own_claim_already_covering_its_holds_is_not_counted_twice() {
        // Arrange: this gateway's live claim of 500 micros and 20 tokens,
        // with 300 micros and 25 tokens held (tokens past the claim).
        let subject = Uuid::nil();
        let key = (subject, Period::Daily);
        let mut claims = ClaimsBy::default();
        claims.own.insert(
            key,
            Claimed {
                micros: Some(500),
                tokens: Some(20),
            },
        );
        let spent: SpentBy = [(key, Spent::NONE)].into_iter().collect();

        // Act
        let claims = claims.with_own_holds([(key, held(300, 25))]);

        // Assert: the larger of claim and holds, per measure.
        let judged = spent.with_claims(&claims).of(subject, Period::Daily);
        assert_eq!((judged.micros, judged.tokens), (500, 25));
    }

    #[test]
    fn an_unbounded_own_claim_stays_unbounded_with_holds_added() {
        // Arrange: this gateway's live claim left micros unbounded.
        let subject = Uuid::nil();
        let key = (subject, Period::Daily);
        let mut claims = ClaimsBy::default();
        claims.own.insert(
            key,
            Claimed {
                micros: None,
                tokens: Some(0),
            },
        );
        let limit = Limit {
            scope: BudgetScope::Org,
            period: Period::Daily,
            micros: Some(crate::money::Micros::new(1_000)),
            tokens: None,
        };

        // Act
        let claims = claims.with_own_holds([(key, held(300, 0))]);

        // Assert: still refused as unbounded, never read as 300.
        assert!(claims.unbounded(subject, &limit));
    }
}
