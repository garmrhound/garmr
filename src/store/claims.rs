//! Budget claims (milestone 5a slice 3, ADR 0007 Decision 3): how much of
//! one hard-cap budget a gateway may admit from memory before it must ask
//! Postgres again.
//!
//! A claim is written, renewed and shrunk by one rule, [`BudgetClaims::claim`],
//! in one transaction that locks the budget's counter row the way admission
//! and settlement do, then checks
//! `counter + every other live claim + new claim <= cap`. The new claim is
//! half the headroom split across the live gateways (`headroom / (2 × N)`,
//! `N` the live heartbeats plus one), and never below what the gateway
//! still holds unsettled from memory: a claim that can only shrink to those
//! holds never raises the total, because they are already inside its old
//! claim, as long as that claim was still live: a gateway whose claim
//! lapsed has lost it (see below), and must not admit on it. The size is tuning; the locked check is the guarantee.
//!
//! Liveness is judged on Postgres's clock (`now()`), by each heartbeat's own
//! window (`live_for_ms`, written by its gateway's resync), so every gateway
//! judges a claim the same way: another gateway's claim counts while its
//! heartbeat is within its window, and this gateway's own heartbeat must be
//! too, or it gets no room beyond its holds (it has fenced itself, or not
//! started). A dead gateway's claims on the budget are deleted under the
//! same lock, and the resync deletes all of a gateway's claims when its
//! lapsed heartbeat comes back, so a claim whose room others may have used
//! never counts again.
//!
//! Strict admission through Postgres (the near zone) counts every live
//! claim beside the counters (`Counters::live_claims`, inside the
//! reservation's transaction). The far zone, which admits within a claim
//! from memory, comes in the next part of slice 3; until then no gateway
//! writes a claim, so admission behaves as before.

use std::time::Duration;

use sqlx::{AssertSqlSafe, PgConnection, PgPool};
use time::Date;
use uuid::Uuid;

use super::{PgStore, begin_with_timeouts, counters::stored};
use crate::budget::{BudgetScope, rules::Limit};

/// What a gateway still holds unsettled from memory against one budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Held {
    pub micros: i64,
    pub tokens: i64,
    #[cfg(feature = "mcp")]
    pub tool_calls: i64,
}

/// The claim a gateway holds on one budget after [`BudgetClaims::claim`].
/// A measure the budget doesn't cap is `None`, and needs no claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Claim {
    pub micros: Option<i64>,
    pub tokens: Option<i64>,
    #[cfg(feature = "mcp")]
    pub tool_calls: Option<i64>,
    /// Whether the claim leaves room beyond what is held in every capped
    /// measure: if not, this budget takes the Postgres path on this gateway.
    pub open: bool,
}

/// Every live claim on one budget, summed per measure. `None`: some live
/// claim didn't claim that measure (written while it was uncapped), so its
/// exposure in it is unbounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimTotal {
    pub micros: Option<i64>,
    pub tokens: Option<i64>,
    #[cfg(feature = "mcp")]
    pub tool_calls: Option<i64>,
}

/// One budget: the counter a [`Limit`] is checked against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BudgetKey {
    pub scope: BudgetScope,
    pub subject: Uuid,
    pub period: crate::period::Period,
    pub start: Date,
}

impl BudgetKey {
    fn kind(self) -> &'static str {
        match self.scope {
            BudgetScope::Org => "org",
            BudgetScope::Team => "team",
            BudgetScope::Developer => "membership",
        }
    }
}

/// Why a claim or a release failed. Either way nothing is known to have
/// changed, and the caller treats the claim as failed.
#[derive(Debug, thiserror::Error)]
pub enum ClaimError {
    /// The database refused it or a statement failed; the transaction
    /// rolled back.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// No answer within the client's own bound (a hung `COMMIT`, a lost
    /// connection): its outcome is unknown.
    #[error(
        "a budget claim or release got no answer within its time limit; its outcome is unknown"
    )]
    TimedOut,
}

impl ClaimError {
    /// The database's error, if it gave one (its SQLSTATE and constraint).
    #[must_use]
    pub fn as_database_error(&self) -> Option<&dyn sqlx::error::DatabaseError> {
        match self {
            Self::Database(error) => error.as_database_error(),
            Self::TimedOut => None,
        }
    }
}

/// One gateway's claims, on its own pool.
#[derive(Debug, Clone)]
pub struct BudgetClaims {
    pool: PgPool,
    gateway: Uuid,
    timeout: Duration,
}

/// The longest a claim's statements and lock waits may take.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(1);
/// The client gives a claim this many statement timeouts in all (one lock
/// wait, a few quick statements and the commit) before it stops waiting,
/// so a hung `COMMIT` can't stall the resync loop.
const CLIENT_TIMEOUTS: u32 = 3;
/// The client waits this much longer than the server-side timeouts.
const CLIENT_MARGIN: Duration = Duration::from_millis(50);

/// A claim's size in one measure: half the headroom left by the counter and
/// every other live claim, split across `gateways`, and never below
/// `held`. `others` is `None` when some live claim is unbounded in this
/// measure: then there is no headroom.
fn size(cap: i64, spent: i64, others: Option<i64>, gateways: i64, held: i64) -> i64 {
    let headroom = others.map_or(0, |others| {
        cap.saturating_sub(spent).saturating_sub(others).max(0)
    });
    let share = headroom / gateways.max(1).saturating_mul(2);
    share.max(held.max(0))
}

impl BudgetClaims {
    /// Claims for `gateway` (its id in `gateway_heartbeats`, written by its
    /// [`SpendResync`](super::SpendResync)) on `store`'s pool.
    #[must_use]
    pub fn new(store: &PgStore, gateway: Uuid) -> Self {
        Self {
            pool: store.pool().clone(),
            gateway,
            timeout: CLAIM_TIMEOUT,
        }
    }

    /// Claims for `gateway` on `pool`, whose statements and lock waits take
    /// at most `timeout` (and never longer than [`CLAIM_TIMEOUT`]): the
    /// resync task's own connection, so a claim never waits for one behind
    /// the admissions on the gateway's pool, and the heartbeat written by
    /// the next pass isn't held up past its window by a claim's lock wait.
    #[must_use]
    pub(super) fn on_pool(pool: PgPool, gateway: Uuid, timeout: Duration) -> Self {
        Self {
            pool,
            gateway,
            timeout: timeout.min(CLAIM_TIMEOUT),
        }
    }

    /// Writes, renews or shrinks this gateway's claim on `key`, capped by
    /// `limit`, while it holds `held` unsettled from memory there, in one
    /// transaction that locks the budget's counter. A claim with nothing
    /// held and no room is removed. A limit with no cap needs no claim.
    ///
    /// # Errors
    ///
    /// Any database error, the transaction rolled back (no claim changed);
    /// or no answer within the client's bound ([`ClaimError::TimedOut`]).
    pub async fn claim(
        &self,
        key: BudgetKey,
        limit: &Limit,
        held: Held,
    ) -> Result<Claim, ClaimError> {
        self.bounded(self.write_claim(key, limit, held)).await
    }

    /// The client-side bound on one claim or release; past it, the answer
    /// is unknown and the caller treats the claim as failed (a row left
    /// behind only keeps room from others, the safe side). The dropped
    /// transaction rolls back if it hadn't committed.
    async fn bounded<T>(
        &self,
        work: impl Future<Output = Result<T, sqlx::Error>>,
    ) -> Result<T, ClaimError> {
        let limit = self.timeout.saturating_mul(CLIENT_TIMEOUTS) + CLIENT_MARGIN;
        match tokio::time::timeout(limit, work).await {
            Ok(result) => result.map_err(ClaimError::Database),
            Err(_) => Err(ClaimError::TimedOut),
        }
    }

    async fn write_claim(
        &self,
        key: BudgetKey,
        limit: &Limit,
        held: Held,
    ) -> Result<Claim, sqlx::Error> {
        let micros_cap = limit.micros.map(crate::money::Micros::get);
        let tokens_cap = limit.tokens.map(stored);
        #[cfg(feature = "mcp")]
        let tool_calls_cap = limit.tool_calls.map(stored);
        #[cfg(feature = "mcp")]
        let uncapped = micros_cap.is_none() && tokens_cap.is_none() && tool_calls_cap.is_none();
        #[cfg(not(feature = "mcp"))]
        let uncapped = micros_cap.is_none() && tokens_cap.is_none();
        if uncapped {
            // A cap removed since the claim was written: the row would only
            // keep others from room they may use.
            self.remove_alone(key).await?;
            return Ok(Claim {
                micros: None,
                tokens: None,
                #[cfg(feature = "mcp")]
                tool_calls: None,
                open: true,
            });
        }
        // Bounded like a reservation: statements and lock waits by the
        // timeout, and a session left idle in the transaction is ended,
        // which releases the counter's lock.
        let begin = begin_with_timeouts(self.timeout, self.timeout.saturating_mul(2));
        let mut tx = self.pool.begin_with(AssertSqlSafe(begin)).await?;
        let spent = lock_counter(&mut tx, key).await?;
        clear_dead(&mut tx, key).await?;
        let seen = self.seen(&mut tx, key).await?;
        let own_live = seen.own_live;
        let gateways = seen.live_gateways.saturating_add(1);
        let measure = |cap: Option<i64>, spent: i64, others: Option<i64>, held: i64| {
            cap.map(|cap| {
                if own_live {
                    size(cap, spent, others, gateways, held)
                } else {
                    held.max(0)
                }
            })
        };
        let micros = measure(micros_cap, spent.micros, seen.others.micros, held.micros);
        let tokens = measure(tokens_cap, spent.tokens, seen.others.tokens, held.tokens);
        #[cfg(feature = "mcp")]
        let tool_calls = measure(
            tool_calls_cap,
            spent.tool_calls,
            seen.others.tool_calls,
            held.tool_calls,
        );
        #[cfg(feature = "mcp")]
        let tool_calls_open = tool_calls.is_none_or(|claim| claim > held.tool_calls);
        #[cfg(not(feature = "mcp"))]
        let tool_calls_open = true;
        let open = own_live
            && micros.is_none_or(|claim| claim > held.micros)
            && tokens.is_none_or(|claim| claim > held.tokens)
            && tool_calls_open;
        #[cfg(feature = "mcp")]
        let tool_calls_nothing = tool_calls.is_none_or(|claim| claim == 0);
        #[cfg(not(feature = "mcp"))]
        let tool_calls_nothing = true;
        let nothing = micros.is_none_or(|claim| claim == 0)
            && tokens.is_none_or(|claim| claim == 0)
            && tool_calls_nothing;
        // A gateway that isn't live keeps no row: its claim is void, and
        // others may already be using its room.
        let written = !nothing && own_live;
        if !written {
            self.remove(&mut tx, key).await?;
        } else {
            #[cfg(feature = "mcp")]
            {
                sqlx::query(
                    "INSERT INTO budget_claims
                         (gateway_id, subject_kind, subject_id, period, period_start,
                          claim_micros, claim_tokens, claim_tool_calls)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                     ON CONFLICT (gateway_id, subject_kind, subject_id, period, period_start)
                     DO UPDATE SET claim_micros = EXCLUDED.claim_micros,
                                   claim_tokens = EXCLUDED.claim_tokens,
                                   claim_tool_calls = EXCLUDED.claim_tool_calls,
                                   written_at = now()",
                )
                .bind(self.gateway)
                .bind(key.kind())
                .bind(key.subject)
                .bind(key.period.as_str())
                .bind(key.start)
                .bind(micros)
                .bind(tokens)
                .bind(tool_calls)
                .execute(&mut *tx)
                .await?;
            }
            #[cfg(not(feature = "mcp"))]
            {
                sqlx::query(
                    "INSERT INTO budget_claims
                         (gateway_id, subject_kind, subject_id, period, period_start,
                          claim_micros, claim_tokens)
                     VALUES ($1, $2, $3, $4, $5, $6, $7)
                     ON CONFLICT (gateway_id, subject_kind, subject_id, period, period_start)
                     DO UPDATE SET claim_micros = EXCLUDED.claim_micros,
                                   claim_tokens = EXCLUDED.claim_tokens,
                                   written_at = now()",
                )
                .bind(self.gateway)
                .bind(key.kind())
                .bind(key.subject)
                .bind(key.period.as_str())
                .bind(key.start)
                .bind(micros)
                .bind(tokens)
                .execute(&mut *tx)
                .await?;
            }
        }
        tx.commit().await?;
        Ok(Claim {
            micros,
            tokens,
            #[cfg(feature = "mcp")]
            tool_calls,
            open: open && written,
        })
    }

    /// Removes this gateway's claim on `key`: once nothing it admitted from
    /// memory there is unsettled.
    ///
    /// # Errors
    ///
    /// Any database error, or no answer within the client's bound
    /// ([`ClaimError::TimedOut`]).
    pub async fn release(&self, key: BudgetKey) -> Result<(), ClaimError> {
        self.bounded(self.remove_alone(key)).await
    }

    /// The release's delete, in a transaction bounded on the server as a
    /// claim is.
    async fn remove_alone(&self, key: BudgetKey) -> Result<(), sqlx::Error> {
        let begin = begin_with_timeouts(self.timeout, self.timeout.saturating_mul(2));
        let mut tx = self.pool.begin_with(AssertSqlSafe(begin)).await?;
        self.remove(&mut tx, key).await?;
        tx.commit().await
    }

    /// Every live claim on `key`, this gateway's included: what the near
    /// zone counts beside the counter.
    ///
    /// # Errors
    ///
    /// Any database error.
    pub async fn live_total(&self, key: BudgetKey) -> Result<ClaimTotal, sqlx::Error> {
        let mut conn = self.pool.acquire().await?;
        live_claims(&mut conn, key, None).await
    }

    async fn remove(&self, conn: &mut PgConnection, key: BudgetKey) -> Result<(), sqlx::Error> {
        sqlx::query(
            "DELETE FROM budget_claims
             WHERE gateway_id = $1 AND subject_kind = $2 AND subject_id = $3
               AND period = $4 AND period_start = $5",
        )
        .bind(self.gateway)
        .bind(key.kind())
        .bind(key.subject)
        .bind(key.period.as_str())
        .bind(key.start)
        .execute(conn)
        .await?;
        Ok(())
    }

    /// The other gateways' live claims on `key`, how many gateways are
    /// live, and this gateway's own heartbeat, in one read.
    async fn seen(&self, conn: &mut PgConnection, key: BudgetKey) -> Result<Seen, sqlx::Error> {
        let others = live_claims(conn, key, Some(self.gateway)).await?;
        let (live_gateways, own_live): (i64, bool) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE h.live_for_ms IS NOT NULL AND h.last_seen >= now() - h.live_for_ms * interval '1 millisecond'),
                    coalesce(bool_or(h.gateway_id = $1 AND h.live_for_ms IS NOT NULL AND h.last_seen >= now() - h.live_for_ms * interval '1 millisecond'), false)
             FROM gateway_heartbeats h",
        )
        .bind(self.gateway)
        .fetch_one(conn)
        .await?;
        Ok(Seen {
            others,
            live_gateways,
            own_live,
        })
    }
}

struct Seen {
    others: ClaimTotal,
    live_gateways: i64,
    own_live: bool,
}

/// Deletes the claims on `key` whose gateway's heartbeat is past its
/// window (or gone): their room is free, and they must never count again.
async fn clear_dead(conn: &mut PgConnection, key: BudgetKey) -> Result<(), sqlx::Error> {
    sqlx::query(
        "DELETE FROM budget_claims c
         WHERE c.subject_kind = $1 AND c.subject_id = $2 AND c.period = $3
           AND c.period_start = $4
           AND NOT EXISTS (SELECT 1 FROM gateway_heartbeats h
                           WHERE h.gateway_id = c.gateway_id AND h.live_for_ms IS NOT NULL AND h.last_seen >= now() - h.live_for_ms * interval '1 millisecond')",
    )
    .bind(key.kind())
    .bind(key.subject)
    .bind(key.period.as_str())
    .bind(key.start)
    .execute(conn)
    .await?;
    Ok(())
}

/// Creates the budget's counter if missing, then locks it as admission and
/// settlement do (`FOR NO KEY UPDATE`), and returns its spend.
async fn lock_counter(
    conn: &mut PgConnection,
    key: BudgetKey,
) -> Result<super::counters::Spent, sqlx::Error> {
    sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
         VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING",
    )
    .bind(key.kind())
    .bind(key.subject)
    .bind(key.period.as_str())
    .bind(key.start)
    .execute(&mut *conn)
    .await?;
    #[cfg(feature = "mcp")]
    {
        let (micros, tokens, tool_calls): (i64, i64, i64) = sqlx::query_as(
            "SELECT spent_micros, spent_tokens, spent_tool_calls FROM spend_counters
             WHERE subject_kind = $1 AND subject_id = $2 AND period = $3 AND period_start = $4
             FOR NO KEY UPDATE",
        )
        .bind(key.kind())
        .bind(key.subject)
        .bind(key.period.as_str())
        .bind(key.start)
        .fetch_one(conn)
        .await?;
        Ok(super::counters::Spent {
            micros,
            tokens,
            tool_calls,
        })
    }
    #[cfg(not(feature = "mcp"))]
    {
        let (micros, tokens): (i64, i64) = sqlx::query_as(
            "SELECT spent_micros, spent_tokens FROM spend_counters
             WHERE subject_kind = $1 AND subject_id = $2 AND period = $3 AND period_start = $4
             FOR NO KEY UPDATE",
        )
        .bind(key.kind())
        .bind(key.subject)
        .bind(key.period.as_str())
        .bind(key.start)
        .fetch_one(conn)
        .await?;
        Ok(super::counters::Spent { micros, tokens })
    }
}

/// The live claims on `key`, leaving out `except`'s, summed per measure.
async fn live_claims(
    conn: &mut PgConnection,
    key: BudgetKey,
    except: Option<Uuid>,
) -> Result<ClaimTotal, sqlx::Error> {
    #[cfg(feature = "mcp")]
    {
        let (
            micros,
            micros_unbounded,
            tokens,
            tokens_unbounded,
            tool_calls,
            tool_calls_unbounded,
        ): (i64, bool, i64, bool, i64, bool) = sqlx::query_as(
            "SELECT LEAST(coalesce(sum(c.claim_micros), 0), 9223372036854775807)::bigint,
                    coalesce(bool_or(c.claim_micros IS NULL), false),
                    LEAST(coalesce(sum(c.claim_tokens), 0), 9223372036854775807)::bigint,
                    coalesce(bool_or(c.claim_tokens IS NULL), false),
                    LEAST(coalesce(sum(c.claim_tool_calls), 0), 9223372036854775807)::bigint,
                    coalesce(bool_or(c.claim_tool_calls IS NULL), false)
             FROM budget_claims c JOIN gateway_heartbeats h USING (gateway_id)
             WHERE c.subject_kind = $1 AND c.subject_id = $2 AND c.period = $3
               AND c.period_start = $4
               AND ($5::uuid IS NULL OR c.gateway_id <> $5)
               AND h.live_for_ms IS NOT NULL AND h.last_seen >= now() - h.live_for_ms * interval '1 millisecond'",
        )
        .bind(key.kind())
        .bind(key.subject)
        .bind(key.period.as_str())
        .bind(key.start)
        .bind(except)
        .fetch_one(conn)
        .await?;
        Ok(ClaimTotal {
            micros: (!micros_unbounded).then_some(micros),
            tokens: (!tokens_unbounded).then_some(tokens),
            tool_calls: (!tool_calls_unbounded).then_some(tool_calls),
        })
    }
    #[cfg(not(feature = "mcp"))]
    {
        let (micros, micros_unbounded, tokens, tokens_unbounded): (i64, bool, i64, bool) =
            sqlx::query_as(
                "SELECT LEAST(coalesce(sum(c.claim_micros), 0), 9223372036854775807)::bigint,
                        coalesce(bool_or(c.claim_micros IS NULL), false),
                        LEAST(coalesce(sum(c.claim_tokens), 0), 9223372036854775807)::bigint,
                        coalesce(bool_or(c.claim_tokens IS NULL), false)
                 FROM budget_claims c JOIN gateway_heartbeats h USING (gateway_id)
                 WHERE c.subject_kind = $1 AND c.subject_id = $2 AND c.period = $3
                   AND c.period_start = $4
                   AND ($5::uuid IS NULL OR c.gateway_id <> $5)
                   AND h.live_for_ms IS NOT NULL AND h.last_seen >= now() - h.live_for_ms * interval '1 millisecond'",
            )
            .bind(key.kind())
            .bind(key.subject)
            .bind(key.period.as_str())
            .bind(key.start)
            .bind(except)
            .fetch_one(conn)
            .await?;
        Ok(ClaimTotal {
            micros: (!micros_unbounded).then_some(micros),
            tokens: (!tokens_unbounded).then_some(tokens),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lazy_claims(timeout: Duration) -> BudgetClaims {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://nobody@127.0.0.1:1/none")
            .expect("a lazy pool needs no server");
        BudgetClaims::on_pool(pool, Uuid::new_v4(), timeout)
    }

    #[tokio::test(start_paused = true)]
    async fn work_past_the_client_bound_is_a_timeout_not_a_pool_wait() {
        // Arrange: work that never answers, as a hung `COMMIT` would.
        let claims = lazy_claims(Duration::from_millis(100));
        let hung = std::future::pending::<Result<(), sqlx::Error>>();

        // Act
        let error = claims.bounded(hung).await.expect_err("never answers");

        // Assert: said as what happened, never as the pool's own timeout.
        assert!(matches!(error, ClaimError::TimedOut), "{error:?}");
        let text = error.to_string();
        assert!(!text.contains("pool"), "{text}");
        assert!(error.as_database_error().is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn a_database_error_inside_the_bound_keeps_its_code() {
        // Arrange
        let claims = lazy_claims(Duration::from_millis(100));
        let failed = async { Err::<(), _>(sqlx::Error::RowNotFound) };

        // Act
        let error = claims.bounded(failed).await.expect_err("failed");

        // Assert
        assert!(
            matches!(error, ClaimError::Database(sqlx::Error::RowNotFound)),
            "{error:?}"
        );
    }

    #[test]
    fn a_claim_is_half_the_headroom_split_across_the_live_gateways() {
        // Arrange: a $100 cap, $20 spent, $10 claimed by others, one other
        // live gateway (N = 2), nothing held.
        // Act
        let claim = size(100, 20, Some(10), 2, 0);

        // Assert: (100 − 20 − 10) / (2 × 2)
        assert_eq!(claim, 17);
    }

    #[test]
    fn a_claim_never_shrinks_below_what_is_held() {
        // Arrange: no headroom left, 7 held.
        // Act
        let claim = size(100, 95, Some(10), 3, 7);

        // Assert
        assert_eq!(claim, 7);
    }

    #[test]
    fn an_unbounded_claim_elsewhere_leaves_no_headroom() {
        // Act
        let claim = size(100, 0, None, 1, 0);

        // Assert
        assert_eq!(claim, 0);
    }

    #[test]
    fn the_size_saturates_instead_of_overflowing() {
        // Act
        let claim = size(i64::MAX, i64::MIN, Some(i64::MIN), i64::MAX, -5);

        // Assert: no panic, and never negative.
        assert!(claim >= 0);
    }
}
