//! The spend resync (milestone 5a, ADR 0007 point 2): about once a second,
//! each gateway rereads every current spend counter from Postgres into its
//! in-memory copy ([`Outage`]), so it sees what the other gateways on the
//! same database have spent, and writes its heartbeat in the same statement.
//!
//! While the last resync is fresh (younger than [`STALE_AFTER`] intervals),
//! the soft cap (`loose`) admits from memory, with no Postgres on its
//! request path; past that it asks Postgres again, as before. A failed or
//! slow resync therefore only sends loose admission back to Postgres. The
//! hard cap (`strict`) is unchanged: it still reserves in Postgres.
//!
//! **What the copy may miss.** A gateway normally sees another's spend one
//! resync later (plus the read's own time); while resyncs fail, the copy
//! is trusted for up to [`STALE_AFTER`] intervals before loose asks
//! Postgres again. So with several gateways the soft cap can be passed by
//! what the others admit in that window, on top of what is in flight, as
//! `docs/limitations.md` says. A change this gateway makes while a read is
//! under way, or commits just before a read replaces the copy, may or may
//! not be in what the read returns: its increases are added on top, its
//! decreases left for the next resync, so the copy over-counts until then,
//! never under ([`Outage::counted_since`]).
//!
//! **Heartbeat.** The same statement upserts this gateway's row in
//! `gateway_heartbeats` (last seen on Postgres's clock, and how long it
//! stays live for budget claims) and deletes rows unseen for a week; a
//! heartbeat that had lapsed voids its gateway's claims as it comes back. Two-zone strict (5a slice 3) reads them.
//!
//! The resync never changes `/readyz`: a store outage doesn't make a
//! gateway unready. Its age is the gauge `garmr_spend_resync_age_seconds`.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::future::BoxFuture;
use sqlx::{
    Connection, PgConnection, PgPool, pool::PoolConnectionMetadata, postgres::PgPoolOptions,
};
use time::{Date, UtcDateTime};
use tokio::task::JoinHandle;
use uuid::Uuid;

use super::{PgStore, claims::BudgetClaims, counters::Spent, outage::Outage, two_zone::TwoZone};
use crate::{
    control::{AlreadySet, ControlCache},
    logging::LogThrottle,
    period::{Period, PeriodStarts},
};

/// The copy is stale, and loose admission asks Postgres, once the last
/// resync is older than this many intervals.
pub const STALE_AFTER: u32 = 3;
/// The resync's own connections: one, so it never takes the gateway's.
const RESYNC_CONNECTIONS: u32 = 1;
/// The longest one resync may take, at the least; an interval longer than
/// this bounds it instead.
const MIN_RESYNC_TIMEOUT: Duration = Duration::from_secs(1);
// Two-zone strict's shortest interval is this floor, so with it on a resync
// runs its statements for at most one interval, as the far zone's
// deadlines count them.
const _: () = assert!(
    MIN_RESYNC_TIMEOUT.as_millis() == crate::config::MIN_TWO_ZONE_RESYNC_INTERVAL_MS as u128
);
/// The client waits this much longer than the server-side timeout.
const CLIENT_MARGIN: Duration = Duration::from_millis(50);
/// One resync, from asking for the connection to the statement's answer,
/// takes at most this many timeouts (plus [`CLIENT_MARGIN`]). The wait for
/// the connection gets all of it: a statement the far zone's upkeep cut at
/// its deadline still holds the one connection on the server for up to a
/// timeout, and a closed connection is opened again within the same wait.
/// The statement after it gets at most one timeout of what is left. A
/// connection whose network path silently died (no reset: a NAT or load
/// balancer dropped it) is given up by [`bounded_check`] within one timeout,
/// whether it was cut or idle, and a new one opened in what is left.
pub(super) const RESYNC_TIMEOUTS: u32 = 2;

/// Why a resync failed. Either way the copy is not replaced, and
/// [`SpendResync::pass`] fences the far zone, if any.
#[derive(Debug, thiserror::Error)]
pub enum ResyncError {
    /// The database refused the statement, or the connection failed or
    /// could not be opened.
    #[error(transparent)]
    Database(#[from] sqlx::Error),
    /// The resync's one connection was not free within its bound
    /// ([`RESYNC_TIMEOUTS`] timeouts plus a margin; its pool's
    /// `acquire_timeout` is the same bound, so the pool giving up is this
    /// too): a claim, a cut statement or a silent network path held it. No
    /// statement was sent, so no heartbeat was written.
    #[error("the spend resync could not get its connection in time")]
    NoConnection,
    /// The statement got no answer within what was left of the bound:
    /// whether the heartbeat was written is unknown.
    #[error("the spend resync got no answer within its time limit")]
    TimedOut,
}

/// How many resync intervals a heartbeat stays live for budget claims: the
/// gateway fences itself after [`STALE_AFTER`] without a resync, and the
/// others stop counting its claims two intervals after that.
pub const LIVE_FOR_INTERVALS: u32 = STALE_AFTER + 2;

/// The window a heartbeat is written with, in whole milliseconds (at least
/// one, and never past a day: Postgres's interval arithmetic must not
/// overflow).
pub(super) fn live_for_ms(interval: std::time::Duration) -> i64 {
    let window = interval.saturating_mul(LIVE_FOR_INTERVALS).as_millis();
    i64::try_from(window.clamp(1, 86_400_000)).unwrap_or(86_400_000)
}

/// [`bounded_check`] with its bound, as the pool's hooks take it.
fn checker(
    bound: Duration,
) -> impl for<'c> Fn(
    &'c mut PgConnection,
    PoolConnectionMetadata,
) -> BoxFuture<'c, Result<bool, sqlx::Error>>
+ Clone
+ Send
+ Sync
+ 'static {
    move |conn, _| bounded_check(conn, bound)
}

/// A ping that gives up after `bound`: an error, so sqlx closes the
/// connection without a `Terminate` and without waiting for an answer. A connection coming back
/// with a statement cut on it first waits for that statement's answer, which
/// Postgres gives within one statement timeout; `bound` is that plus the
/// client's margin. A slow but healthy connection that misses it is only
/// replaced by a new one.
fn bounded_check(
    conn: &mut PgConnection,
    bound: Duration,
) -> BoxFuture<'_, Result<bool, sqlx::Error>> {
    Box::pin(async move {
        match tokio::time::timeout(bound, conn.ping()).await {
            Ok(Ok(())) => Ok(true),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(sqlx::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the resync's connection did not answer its check in time",
            ))),
        }
    })
}

/// Abandons the read under way when dropped (see [`SpendResync::once`]).
struct ReadGuard<'a>(&'a Outage);

impl Drop for ReadGuard<'_> {
    fn drop(&mut self) {
        self.0.abandon_resync_read();
    }
}

/// Rereads every gateway's spend into this gateway's memory, and keeps its
/// heartbeat. [`SpendResync::spawn`] runs it.
pub struct SpendResync {
    pool: PgPool,
    outage: Arc<Outage>,
    gateway: Uuid,
    interval: Duration,
    far: Option<Far>,
}

/// Strict's far zone, kept by the resync task (5a slice 3).
struct Far {
    two_zone: Arc<TwoZone>,
    claims: BudgetClaims,
    cache: Arc<ControlCache>,
}

impl SpendResync {
    /// A resync for `outage`'s copy every `interval` (from now on, loose
    /// admission may judge by that copy once a read has replaced it), on a one-connection
    /// pool of its own on `store`'s database (connects lazily). The gateway
    /// gets a new id.
    #[must_use]
    pub fn new(store: &PgStore, outage: Arc<Outage>, interval: Duration) -> Self {
        let timeout = interval.max(MIN_RESYNC_TIMEOUT);
        let options = (*store.pool().connect_options())
            .clone()
            .options([("statement_timeout", format!("{}ms", timeout.as_millis()))]);
        // sqlx checks a connection with a ping before reuse and again as it
        // comes back, and neither ping has a bound: on a path that died with
        // no reset (a cut claim's, or an idle one's), it waits as long as
        // the kernel does, and the pool's one connection with it. Our own
        // check, bounded, replaces the first and runs before the second; a
        // connection that fails it is closed without a `Terminate` and without
        // waiting for an answer.
        let check = checker(timeout + CLIENT_MARGIN);
        let pool = PgPoolOptions::new()
            .max_connections(RESYNC_CONNECTIONS)
            .acquire_timeout(timeout.saturating_mul(RESYNC_TIMEOUTS))
            .test_before_acquire(false)
            .before_acquire(check.clone())
            .after_release(check)
            .connect_lazy_with(options);
        outage.start_resync(interval * STALE_AFTER);
        Self {
            pool,
            outage,
            gateway: Uuid::new_v4(),
            interval,
            far: None,
        }
    }

    /// This resync, keeping `two_zone`'s claims after each pass (fencing,
    /// claims, renewals and releases, [`TwoZone`]), on the resync's own
    /// connection, with
    /// limits read from `cache`; and voiding them on each reload of `cache`
    /// (its one reload hook). Give the same `two_zone` to the gate
    /// (`PgBudgetGate::with_two_zone`).
    ///
    /// The far zone's deadlines assume an interval of at least 1 s, which
    /// the config enforces (`two_zone_strict`); tests call this with
    /// shorter ones for speed.
    ///
    /// # Errors
    ///
    /// `cache` already has its reload hook: this far zone would never be
    /// voided on a reload.
    pub fn with_two_zone(
        mut self,
        two_zone: Arc<TwoZone>,
        cache: Arc<ControlCache>,
    ) -> Result<Self, AlreadySet> {
        let reloaded = Arc::clone(&two_zone);
        cache.on_replace(Box::new(move || reloaded.reloaded()))?;
        self.far = Some(Far {
            two_zone,
            // On the resync's own connection: a claim taken from the
            // gateway's pool waited behind a burst's admissions for longer
            // than the heartbeat's window, and a gateway that saw itself
            // lapse dropped the claim covering its open far-zone holds.
            claims: BudgetClaims::on_pool(self.pool.clone(), self.gateway, self.interval),
            cache,
        });
        Ok(self)
    }

    /// Whether no heartbeat without a window was seen in the last day: no
    /// gateway from before budget claims (which would admit near a cap
    /// without counting them) is running, whatever its own resync interval
    /// (a day is the longest window a heartbeat may carry). Any error: no.
    async fn windows_ok(&self) -> bool {
        let read = sqlx::query_scalar::<_, bool>(
            "SELECT NOT EXISTS (SELECT 1 FROM gateway_heartbeats
                                WHERE live_for_ms IS NULL
                                  AND last_seen >= now() - interval '1 day')",
        )
        .fetch_one(&self.pool);
        match tokio::time::timeout(self.timeout() + CLIENT_MARGIN, read).await {
            Ok(Ok(ok)) => ok,
            Ok(Err(error)) => {
                tracing::warn!(%error, "cannot read the heartbeats' windows; the far zone stays closed");
                false
            }
            Err(_) => false,
        }
    }

    /// One resync, then the far zone's upkeep if this gateway has one.
    /// Public for tests.
    ///
    /// # Errors
    ///
    /// As [`SpendResync::once`]; the far zone is fenced then.
    #[doc(hidden)]
    pub async fn pass(&self) -> Result<bool, ResyncError> {
        let began = Instant::now();
        let result = self.once().await;
        if let Some(far) = &self.far {
            far.two_zone
                .after_resync(
                    matches!(result, Ok(true)),
                    began,
                    self.windows_ok(),
                    &far.claims,
                    &far.cache,
                )
                .await;
        }
        result
    }

    /// The resync's own one-connection pool, for tests only: whoever holds
    /// its connection holds up the heartbeat.
    #[cfg(feature = "failpoints")]
    #[doc(hidden)]
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    /// This gateway's id in `gateway_heartbeats`.
    #[must_use]
    pub fn gateway_id(&self) -> Uuid {
        self.gateway
    }

    /// How long one resync may take.
    fn timeout(&self) -> Duration {
        self.interval.max(MIN_RESYNC_TIMEOUT)
    }

    /// One resync: the heartbeat, then the copy replaced, unless the store
    /// isn't up (the copy then holds buffered spend Postgres lacks). Returns
    /// whether it replaced the copy. Run by the task; public for tests.
    ///
    /// # Errors
    ///
    /// Any database error ([`ResyncError::Database`]); no connection within
    /// the resync's own bound ([`ResyncError::NoConnection`]); or no answer
    /// to the statement within it ([`ResyncError::TimedOut`]).
    #[doc(hidden)]
    pub async fn once(&self) -> Result<bool, ResyncError> {
        // No connection is asked for while the store isn't up.
        if self.outage.health() != super::Health::Up {
            return Ok(false);
        }
        let deadline =
            Instant::now() + self.timeout().saturating_mul(RESYNC_TIMEOUTS) + CLIENT_MARGIN;
        // The wait for the connection has a bound of its own, apart from the
        // statement's: it may wait out a cut statement still running on it.
        let mut conn = match tokio::time::timeout_at(deadline.into(), self.pool.acquire()).await {
            Ok(Ok(conn)) => conn,
            // The pool is the resync's own, and its `acquire_timeout` is the
            // same two-timeout bound, so its give-up is the resync's.
            Ok(Err(sqlx::Error::PoolTimedOut)) | Err(_) => return Err(ResyncError::NoConnection),
            Ok(Err(error)) => return Err(error.into()),
        };
        let starts = PeriodStarts::at(UtcDateTime::now());
        let (periods, dates): (Vec<&str>, Vec<Date>) = Period::ALL
            .iter()
            .map(|&period| (period.as_str(), starts.get(period)))
            .unzip();
        if !self.outage.begin_resync_read() {
            return Ok(false);
        }
        // Forgets the changes kept for the read if it fails, or if this
        // future is dropped (the task aborted) before it finishes.
        let read_guard = ReadGuard(&self.outage);
        #[cfg(feature = "mcp")]
        let replaced = {
            let read = sqlx::query_as::<_, (Uuid, String, Date, i64, i64, i64)>(
                "WITH beat AS (
                     INSERT INTO gateway_heartbeats (gateway_id, live_for_ms) VALUES ($3, $4)
                     ON CONFLICT (gateway_id) DO UPDATE
                         SET last_seen = greatest(now(), gateway_heartbeats.last_seen),
                             live_for_ms = EXCLUDED.live_for_ms
                 ), lapsed AS (
                     -- Every part of the statement sees the row as it was, so
                     -- a heartbeat past its window voids its gateway's claims
                     -- as it comes back: others may have used that room.
                     DELETE FROM budget_claims
                     WHERE gateway_id = $3
                       AND EXISTS (SELECT 1 FROM gateway_heartbeats
                                   WHERE gateway_id = $3
                                     AND (live_for_ms IS NULL
                                          OR last_seen < now() - live_for_ms * interval '1 millisecond'))
                 ), gone AS (
                     DELETE FROM gateway_heartbeats
                     WHERE last_seen < now() - interval '7 days' AND gateway_id <> $3
                 )
                 SELECT subject_id, period, period_start, spent_micros, spent_tokens,
                        spent_tool_calls
                 FROM spend_counters
                 WHERE period_start >= (SELECT min(d) FROM unnest($2::date[]) AS d)
                   AND (period, period_start) IN (SELECT * FROM unnest($1::text[], $2::date[]))",
            )
            .bind(&periods)
            .bind(&dates)
            .bind(self.gateway)
            .bind(live_for_ms(self.interval))
            .fetch_all(&mut *conn);
            let limit = deadline.min(Instant::now() + self.timeout() + CLIENT_MARGIN);
            let rows = match tokio::time::timeout_at(limit.into(), read).await {
                Ok(Ok(rows)) => rows,
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => return Err(ResyncError::TimedOut),
            };
            std::mem::forget(read_guard);
            self.outage.finish_resync_read(
                starts,
                rows.into_iter().filter_map(
                    |(subject, period, start, micros, tokens, tool_calls)| {
                        let period = Period::from_stored(&period)?;
                        Some((
                            (subject, period, start),
                            Spent {
                                micros,
                                tokens,
                                tool_calls,
                            },
                        ))
                    },
                ),
            )
        };
        #[cfg(not(feature = "mcp"))]
        let replaced = {
            let read = sqlx::query_as::<_, (Uuid, String, Date, i64, i64)>(
                "WITH beat AS (
                     INSERT INTO gateway_heartbeats (gateway_id, live_for_ms) VALUES ($3, $4)
                     ON CONFLICT (gateway_id) DO UPDATE
                         SET last_seen = greatest(now(), gateway_heartbeats.last_seen),
                             live_for_ms = EXCLUDED.live_for_ms
                 ), lapsed AS (
                     -- Every part of the statement sees the row as it was, so
                     -- a heartbeat past its window voids its gateway's claims
                     -- as it comes back: others may have used that room.
                     DELETE FROM budget_claims
                     WHERE gateway_id = $3
                       AND EXISTS (SELECT 1 FROM gateway_heartbeats
                                   WHERE gateway_id = $3
                                     AND (live_for_ms IS NULL
                                          OR last_seen < now() - live_for_ms * interval '1 millisecond'))
                 ), gone AS (
                     DELETE FROM gateway_heartbeats
                     WHERE last_seen < now() - interval '7 days' AND gateway_id <> $3
                 )
                 SELECT subject_id, period, period_start, spent_micros, spent_tokens
                 FROM spend_counters
                 WHERE period_start >= (SELECT min(d) FROM unnest($2::date[]) AS d)
                   AND (period, period_start) IN (SELECT * FROM unnest($1::text[], $2::date[]))",
            )
            .bind(&periods)
            .bind(&dates)
            .bind(self.gateway)
            .bind(live_for_ms(self.interval))
            .fetch_all(&mut *conn);
            let limit = deadline.min(Instant::now() + self.timeout() + CLIENT_MARGIN);
            let rows = match tokio::time::timeout_at(limit.into(), read).await {
                Ok(Ok(rows)) => rows,
                Ok(Err(error)) => return Err(error.into()),
                Err(_) => return Err(ResyncError::TimedOut),
            };
            std::mem::forget(read_guard);
            self.outage.finish_resync_read(
                starts,
                rows.into_iter()
                    .filter_map(|(subject, period, start, micros, tokens)| {
                        let period = Period::from_stored(&period)?;
                        Some(((subject, period, start), Spent { micros, tokens }))
                    }),
            )
        };
        if replaced {
            self.forget_ended_holds(&mut conn, deadline).await;
        }
        Ok(replaced)
    }

    /// Asks Postgres about each hold whose commit nobody could confirm
    /// ([`Outage::unanswered_transactions`]) and forgets those whose
    /// transaction ended: the next read, begun after this answer, sees
    /// what each left (its hold if it committed, nothing if it rolled
    /// back). One still in progress is asked again next time. If Postgres
    /// can't say now, every hold stays counted (over, never under): this
    /// never fails the resync.
    ///
    /// What counts as ended is [`ended_transactions`]'s rule. A check that
    /// fails or times out is logged at warn, at most once a minute, with
    /// how many were suppressed: one that fails every pass (a permissions
    /// change) would otherwise leave early refusals with no line saying why.
    async fn forget_ended_holds(&self, conn: &mut PgConnection, deadline: Instant) {
        let asked = self.outage.unanswered_transactions();
        if asked.is_empty() {
            return;
        }
        let limit = deadline.min(Instant::now() + self.timeout() + CLIENT_MARGIN);
        let ask = ended_transactions(conn, &asked);
        match tokio::time::timeout_at(limit.into(), ask).await {
            Ok(Ok(ended)) => self.outage.transactions_ended(&ended),
            Ok(Err(error)) => {
                if let Some(suppressed) = ENDED_CHECK_FAILED.allow() {
                    tracing::warn!(
                        %error,
                        suppressed,
                        "cannot ask whether unanswered budget holds committed: \
                         they stay counted in memory (an over-count) until it works"
                    );
                }
            }
            Err(_) => {
                if let Some(suppressed) = ENDED_CHECK_FAILED.allow() {
                    tracing::warn!(
                        suppressed,
                        "asking whether unanswered budget holds committed timed out: \
                         they stay counted in memory (an over-count) until it works"
                    );
                }
            }
        }
    }

    /// Runs the resync every interval until the handle is dropped. Loose
    /// admission judges by memory only from the first resync that succeeds.
    #[must_use]
    pub fn spawn(self) -> ResyncHandle {
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(self.interval);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            let mut failing = false;
            loop {
                tick.tick().await;
                match self.pass().await {
                    // Only a read that replaced the copy is working again:
                    // `Ok(false)` (the store not up) still is not.
                    Ok(true) if failing => {
                        failing = false;
                        tracing::info!("spend resync working again");
                    }
                    Ok(_) => {}
                    Err(error) if !failing => {
                        failing = true;
                        tracing::warn!(
                            %error,
                            "spend resync failed: the soft cap asks Postgres per request \
                             until it works again"
                        );
                    }
                    Err(_) => {}
                }
            }
        });
        ResyncHandle { task }
    }
}

/// One warn line a minute for a failing ended-transactions check.
static ENDED_CHECK_FAILED: LogThrottle = LogThrottle::per(60);

/// Of `asked` (transaction IDs as text), the ones Postgres says have
/// ended, so a read begun after this answer sees what each left.
///
/// Ended means rolled back (`aborted`), too old to remember (`NULL` from
/// `pg_xact_status`), or committed *and* visible to a new snapshot:
/// Postgres marks a commit in its log before it ends the transaction for
/// other sessions (with synchronous replication, the wait for the standby
/// sits between the two), and a read in that gap would miss it.
///
/// An ID at or past the snapshot's `xmax` is never reported. `xmax` is
/// one past the highest *completed* transaction ID, not the next one to
/// be assigned: a transaction still in progress and newer than everything
/// completed sits there, and so does an ID never assigned on this server
/// (a failover to a standby that was behind), which `pg_xact_status`
/// refuses. Either way it is "can't say yet": the hold stays counted (an
/// over-count) and is asked about again next pass. A promoted standby's
/// IDs pass the old ones within its next transactions (each resync's
/// heartbeat assigns one), so that case heals itself.
#[doc(hidden)]
pub async fn ended_transactions(
    conn: &mut PgConnection,
    asked: &[String],
) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar::<_, String>(
        "SELECT x FROM unnest($1::text[]) AS x,
             LATERAL (SELECT pg_current_snapshot() AS snap) AS s,
             LATERAL (SELECT CASE WHEN x::xid8 < pg_snapshot_xmax(s.snap)
                                  THEN pg_xact_status(x::xid8) END AS status) AS t
         WHERE x::xid8 < pg_snapshot_xmax(s.snap)
           AND (t.status IS NULL
                OR t.status = 'aborted'
                OR (t.status = 'committed' AND pg_visible_in_snapshot(x::xid8, s.snap)))",
    )
    .bind(asked)
    .fetch_all(&mut *conn)
    .await
}

/// The running resync. Dropping it stops the task; the copy then goes
/// stale and loose admission asks Postgres again.
#[derive(Debug)]
pub struct ResyncHandle {
    task: JoinHandle<()>,
}

impl Drop for ResyncHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resync_past_its_own_bound_says_which_wait_ran_out() {
        // Arrange
        let no_connection = ResyncError::NoConnection;
        let timed_out = ResyncError::TimedOut;

        // Act
        let shown = [no_connection.to_string(), timed_out.to_string()];

        // Assert: each names the resync's own limit and what it waited
        // for, never a pool wait, and the two read differently.
        assert_eq!(
            shown[0],
            "the spend resync could not get its connection in time"
        );
        assert_eq!(
            shown[1],
            "the spend resync got no answer within its time limit"
        );
        assert!(shown.iter().all(|text| !text.contains("pool")), "{shown:?}");
    }
}
