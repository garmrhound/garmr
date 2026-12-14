//! The nine spend counters one request counts against (org, team and
//! membership × day, week, month), and the one way to lock them: create
//! any missing, then lock all nine in primary-key order. Admission and
//! settlement both lock this way, so they can't deadlock each other.

use std::collections::HashMap;

use sqlx::PgConnection;
use time::Date;
use uuid::Uuid;

use super::check::SpendKind;
use crate::{
    budget::{BudgetScope, rules::Limit},
    identity::Identity,
    period::{Period, PeriodStarts},
};

/// Counters per request: org, team and membership × three periods.
pub(super) const COUNTERS: usize = 9;

/// A token count as stored (limits and counts are at most 10^15).
pub(super) fn stored(tokens: u64) -> i64 {
    i64::try_from(tokens).unwrap_or(i64::MAX)
}

/// One counter's running spend.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Spent {
    pub(super) micros: i64,
    pub(super) tokens: i64,
    #[cfg(feature = "mcp")]
    pub(super) tool_calls: i64,
}

impl Spent {
    pub(super) const NONE: Self = Self {
        micros: 0,
        tokens: 0,
        #[cfg(feature = "mcp")]
        tool_calls: 0,
    };

    /// Whether this spend has used up a measure `kind` spends in `limit`
    /// (loose mode's test).
    pub(super) fn reaches(self, limit: &Limit, kind: SpendKind) -> bool {
        let micros = limit.micros.is_some_and(|cap| self.micros >= cap.get());
        let tokens =
            kind.spends_tokens() && limit.tokens.is_some_and(|cap| self.tokens >= stored(cap));
        #[cfg(feature = "mcp")]
        let tool_calls = kind.spends_tool_calls()
            && limit
                .tool_calls
                .is_some_and(|cap| self.tool_calls >= stored(cap));
        #[cfg(not(feature = "mcp"))]
        let tool_calls = false;
        micros || tokens || tool_calls
    }
}

/// A signed counter move: positive for holds and charges, negative for
/// settlement refunds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Delta {
    pub(super) micros: i64,
    pub(super) tokens: i64,
    #[cfg(feature = "mcp")]
    pub(super) tool_calls: i64,
}

impl Delta {
    pub(super) fn is_zero(self) -> bool {
        #[cfg(feature = "mcp")]
        let tool_calls_zero = self.tool_calls == 0;
        #[cfg(not(feature = "mcp"))]
        let tool_calls_zero = true;
        self.micros == 0 && self.tokens == 0 && tool_calls_zero
    }

    pub(super) fn neg(self) -> Self {
        Self {
            micros: self.micros.saturating_neg(),
            tokens: self.tokens.saturating_neg(),
            #[cfg(feature = "mcp")]
            tool_calls: self.tool_calls.saturating_neg(),
        }
    }

    pub(super) fn positive(self) -> Self {
        Self {
            micros: self.micros.max(0),
            tokens: self.tokens.max(0),
            #[cfg(feature = "mcp")]
            tool_calls: self.tool_calls.max(0),
        }
    }

    pub(super) fn saturating_add(self, other: Self) -> Self {
        Self {
            micros: self.micros.saturating_add(other.micros),
            tokens: self.tokens.saturating_add(other.tokens),
            #[cfg(feature = "mcp")]
            tool_calls: self.tool_calls.saturating_add(other.tool_calls),
        }
    }
}

/// The nine counters one request counts against, as parallel arrays for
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
    /// Whether adding `delta` would take any counter below zero: an
    /// accounting bug, since a refund never exceeds its hold.
    pub(super) fn would_go_negative(&self, delta: Delta) -> bool {
        self.0.values().any(|spent| {
            #[cfg(feature = "mcp")]
            let tool_calls = spent.tool_calls.saturating_add(delta.tool_calls) < 0;
            #[cfg(not(feature = "mcp"))]
            let tool_calls = false;
            spent.micros.saturating_add(delta.micros) < 0
                || spent.tokens.saturating_add(delta.tokens) < 0
                || tool_calls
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
        for (&key, claimed) in &claims.0 {
            let entry = spent.entry(key).or_default();
            entry.micros = entry.micros.saturating_add(claimed.micros.unwrap_or(0));
            entry.tokens = entry.tokens.saturating_add(claimed.tokens.unwrap_or(0));
            #[cfg(feature = "mcp")]
            {
                entry.tool_calls = entry
                    .tool_calls
                    .saturating_add(claimed.tool_calls.unwrap_or(0));
            }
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
            #[cfg(feature = "mcp")]
            {
                entry.tool_calls = entry.tool_calls.saturating_add(held.tool_calls);
            }
        }
        Self(spent)
    }

    /// The spend before a charge `delta` that is already counted in every
    /// counter, never below zero.
    pub(super) fn without(&self, delta: Delta) -> Self {
        self.0
            .iter()
            .map(|(&key, spent)| {
                let before = Spent {
                    micros: spent.micros.saturating_sub(delta.micros).max(0),
                    tokens: spent.tokens.saturating_sub(delta.tokens).max(0),
                    #[cfg(feature = "mcp")]
                    tool_calls: spent.tool_calls.saturating_sub(delta.tool_calls).max(0),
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
    #[cfg(feature = "mcp")]
    pub(super) tool_calls: Option<i64>,
}

/// Live claims by (subject, period); a counter with none is absent.
#[derive(Debug, Default)]
pub(super) struct ClaimsBy(HashMap<(Uuid, Period), Claimed>);

impl FromIterator<((Uuid, Period), Claimed)> for ClaimsBy {
    fn from_iter<I: IntoIterator<Item = ((Uuid, Period), Claimed)>>(claims: I) -> Self {
        Self(claims.into_iter().collect())
    }
}

impl ClaimsBy {
    /// Whether some live claim on `subject`'s `period` counter is unbounded
    /// in a measure `kind` spends and `limit` caps: then the near zone can't
    /// tell how much that gateway may admit there, and refuses for now (a
    /// retryable 503) rather than pass the cap. The claim is resized at its
    /// gateway's next renewal, or goes when its heartbeat lapses.
    pub(super) fn unbounded(&self, subject: Uuid, limit: &Limit, kind: SpendKind) -> bool {
        self.0.get(&(subject, limit.period)).is_some_and(|claimed| {
            #[cfg(feature = "mcp")]
            let tool_calls = kind.spends_tool_calls()
                && limit.tool_calls.is_some()
                && claimed.tool_calls.is_none();
            #[cfg(not(feature = "mcp"))]
            let tool_calls = false;
            (limit.micros.is_some() && claimed.micros.is_none())
                || (kind.spends_tokens() && limit.tokens.is_some() && claimed.tokens.is_none())
                || tool_calls
        })
    }
}

impl Counters {
    pub(super) fn of(identity: &Identity, starts: PeriodStarts) -> Self {
        let subjects = [
            ("org", identity.org_id),
            ("team", identity.team_id),
            ("membership", identity.membership_id),
        ];
        let all = subjects
            .into_iter()
            .flat_map(|subject| Period::ALL.map(|period| (subject, period)));
        let (mut kinds, mut ids, mut periods, mut dates, mut entries) = (
            Vec::with_capacity(COUNTERS),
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
        }
    }

    /// The counter subject a scope's budget is checked against.
    pub(super) fn subject(&self, scope: BudgetScope) -> Uuid {
        match scope {
            BudgetScope::Org => self.org,
            BudgetScope::Team => self.team,
            BudgetScope::Developer => self.membership,
        }
    }

    /// Reads the counters; with `lock`, locks them in primary-key order.
    /// Settlement locks them the same way, in the same order (`lock`).
    pub(super) async fn spent(
        &self,
        conn: &mut PgConnection,
        lock: bool,
    ) -> Result<SpentBy, sqlx::Error> {
        #[cfg(feature = "mcp")]
        {
            const READ: &str = "
                SELECT subject_id, period, spent_micros, spent_tokens, spent_tool_calls
                FROM spend_counters
                WHERE (subject_kind, subject_id, period, period_start) IN
                      (SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]))";
            const LOCK: &str = "
                SELECT subject_id, period, spent_micros, spent_tokens, spent_tool_calls
                FROM spend_counters
                WHERE (subject_kind, subject_id, period, period_start) IN
                      (SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]))
                ORDER BY subject_kind, subject_id, period, period_start
                FOR NO KEY UPDATE";
            let rows: Vec<(Uuid, String, i64, i64, i64)> =
                sqlx::query_as(if lock { LOCK } else { READ })
                    .bind(&self.kinds)
                    .bind(&self.ids)
                    .bind(&self.periods)
                    .bind(&self.starts)
                    .fetch_all(conn)
                    .await?;
            rows.into_iter()
                .map(|(subject, period, micros, tokens, tool_calls)| {
                    let period = Period::from_stored(&period)
                        .ok_or_else(|| sqlx::Error::Decode("an unknown counter period".into()))?;
                    Ok((
                        (subject, period),
                        Spent {
                            micros,
                            tokens,
                            tool_calls,
                        },
                    ))
                })
                .collect::<Result<_, sqlx::Error>>()
                .map(SpentBy)
        }
        #[cfg(not(feature = "mcp"))]
        {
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
            let rows: Vec<(Uuid, String, i64, i64)> =
                sqlx::query_as(if lock { LOCK } else { READ })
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

    /// Creates any counter not yet written (in key order), then locks all
    /// nine in key order and returns their spend.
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
        if spent.0.len() == COUNTERS {
            Ok(spent)
        } else {
            // Not a connection failure (those are `Protocol` or `Io`), so
            // an outage isn't assumed: the request gets a 503.
            Err(sqlx::Error::RowNotFound)
        }
    }

    /// Every live budget claim on the nine counters, summed per counter,
    /// after deleting the dead ones on them (their gateway's heartbeat is
    /// past its window: that room is free, and they must never count
    /// again; a dead row another session has locked, such as a resync
    /// voiding its gateway's claims, is skipped rather than waited for, so
    /// this never queues or deadlocks behind it while holding the counter
    /// locks, and the liveness filter leaves it out anyway). One statement
    /// over the nine keys, inside the caller's
    /// transaction and after [`Counters::lock`]: a claim is written only
    /// under its counter's lock, so a new statement here sees every claim
    /// committed while this transaction waited for the locks, and none can
    /// be written until it ends.
    ///
    /// Liveness is judged on Postgres's clock at the transaction's start
    /// (`now()`), as [`BudgetClaims`](super::BudgetClaims) judges it: a
    /// claim whose gateway lapsed while this transaction waited still
    /// counts, which only over-counts.
    pub(super) async fn live_claims(
        &self,
        conn: &mut PgConnection,
    ) -> Result<ClaimsBy, sqlx::Error> {
        #[cfg(feature = "mcp")]
        {
            type ClaimRow = (Uuid, String, i64, bool, i64, bool, i64, bool);
            let rows: Vec<ClaimRow> = sqlx::query_as(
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
                 SELECT c.subject_id, c.period,
                        LEAST(coalesce(sum(c.claim_micros), 0), 9223372036854775807)::bigint,
                        coalesce(bool_or(c.claim_micros IS NULL), false),
                        LEAST(coalesce(sum(c.claim_tokens), 0), 9223372036854775807)::bigint,
                        coalesce(bool_or(c.claim_tokens IS NULL), false),
                        LEAST(coalesce(sum(c.claim_tool_calls), 0), 9223372036854775807)::bigint,
                        coalesce(bool_or(c.claim_tool_calls IS NULL), false)
                 FROM budget_claims c
                 JOIN keys k ON (c.subject_kind, c.subject_id, c.period, c.period_start)
                                = (k.kind, k.id, k.period, k.start)
                 JOIN gateway_heartbeats h ON h.gateway_id = c.gateway_id
                 WHERE h.live_for_ms IS NOT NULL
                   AND h.last_seen >= now() - h.live_for_ms * interval '1 millisecond'
                 GROUP BY c.subject_kind, c.subject_id, c.period, c.period_start",
            )
            .bind(&self.kinds)
            .bind(&self.ids)
            .bind(&self.periods)
            .bind(&self.starts)
            .fetch_all(conn)
            .await?;
            rows.into_iter()
                .map(
                    |(
                        subject,
                        period,
                        micros,
                        micros_unbounded,
                        tokens,
                        tokens_unbounded,
                        tool_calls,
                        tool_calls_unbounded,
                    )| {
                        let period = Period::from_stored(&period)
                            .ok_or_else(|| sqlx::Error::Decode("an unknown claim period".into()))?;
                        let claimed = Claimed {
                            micros: (!micros_unbounded).then_some(micros),
                            tokens: (!tokens_unbounded).then_some(tokens),
                            tool_calls: (!tool_calls_unbounded).then_some(tool_calls),
                        };
                        Ok(((subject, period), claimed))
                    },
                )
                .collect()
        }
        #[cfg(not(feature = "mcp"))]
        {
            let rows: Vec<(Uuid, String, i64, bool, i64, bool)> = sqlx::query_as(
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
                 SELECT c.subject_id, c.period,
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
                 GROUP BY c.subject_kind, c.subject_id, c.period, c.period_start",
            )
            .bind(&self.kinds)
            .bind(&self.ids)
            .bind(&self.periods)
            .bind(&self.starts)
            .fetch_all(conn)
            .await?;
            rows.into_iter()
                .map(
                    |(subject, period, micros, micros_unbounded, tokens, tokens_unbounded)| {
                        let period = Period::from_stored(&period)
                            .ok_or_else(|| sqlx::Error::Decode("an unknown claim period".into()))?;
                        let claimed = Claimed {
                            micros: (!micros_unbounded).then_some(micros),
                            tokens: (!tokens_unbounded).then_some(tokens),
                        };
                        Ok(((subject, period), claimed))
                    },
                )
                .collect()
        }
    }

    /// Adds `delta` (any field may be negative) to all nine, which the caller
    /// has locked (so this statement's own row order doesn't matter). Never
    /// below zero: a refund larger than what was counted (only a bug could
    /// cause one) stops at zero; the caller checks
    /// [`SpentBy::would_go_negative`] first and logs it.
    pub(super) async fn add(
        &self,
        conn: &mut PgConnection,
        delta: Delta,
    ) -> Result<(), sqlx::Error> {
        #[cfg(feature = "mcp")]
        {
            sqlx::query(
                "UPDATE spend_counters
                 SET spent_micros = GREATEST(spent_micros + $5, 0),
                     spent_tokens = GREATEST(spent_tokens + $6, 0),
                     spent_tool_calls = GREATEST(spent_tool_calls + $7, 0)
                 WHERE (subject_kind, subject_id, period, period_start) IN
                       (SELECT * FROM unnest($1::text[], $2::uuid[], $3::text[], $4::date[]))",
            )
            .bind(&self.kinds)
            .bind(&self.ids)
            .bind(&self.periods)
            .bind(&self.starts)
            .bind(delta.micros)
            .bind(delta.tokens)
            .bind(delta.tool_calls)
            .execute(conn)
            .await?;
        }
        #[cfg(not(feature = "mcp"))]
        {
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
            .bind(delta.micros)
            .bind(delta.tokens)
            .execute(conn)
            .await?;
        }
        Ok(())
    }

    /// The nine counters' keys.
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
                #[cfg(feature = "mcp")]
                tool_calls: 0,
            },
        )]
        .into_iter()
        .collect();

        // Act
        let fewer_micros = spent
            .without(Delta {
                micros: 30,
                tokens: 80,
                #[cfg(feature = "mcp")]
                tool_calls: 0,
            })
            .of(subject, Period::Daily);
        let fewer_tokens = spent
            .without(Delta {
                micros: 200,
                tokens: 10,
                #[cfg(feature = "mcp")]
                tool_calls: 0,
            })
            .of(subject, Period::Daily);

        // Assert
        assert_eq!((fewer_micros.micros, fewer_micros.tokens), (70, 0));
        assert_eq!((fewer_tokens.micros, fewer_tokens.tokens), (0, 40));
        let untouched = spent.of(subject, Period::Daily);
        assert_eq!((untouched.micros, untouched.tokens), (100, 50));
    }
}
