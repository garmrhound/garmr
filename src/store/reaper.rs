//! The hold reaper: every strict hold in Postgres ends settled or expired,
//! even when the gateway that took it never settles it.
//!
//! A strict reservation writes its `reserve` entry and adds its estimate to
//! the counters in one transaction; the request's settlement later writes
//! the `settle` entry and moves the counters by `final − held`. A hold can
//! be left without its settle: the gateway crashed or was killed between
//! the two, its settlement queue was full, a write failed for good, or a
//! settlement arrived after shutdown (each logged as an error by `ledger`).
//! The counters then keep the estimate, which is already what an expired
//! hold should count, but the ledger has a reserve with no settle.
//!
//! [`HoldReaper`] closes those holds. Once a hold is older than its
//! lifetime ([`ReaperTiming::ttl`], 72 hours), it writes the hold's `settle`
//! entry at the estimate, with outcome and flag `hold_expired`. The counters
//! don't move (`final − held` is 0), so a reap never changes what a budget
//! has left: it only makes the ledger say what the counters already count.
//!
//! - **Exactly once.** The settle is inserted with the ledger's key
//!   `(request_id, kind)` and `ON CONFLICT DO NOTHING`, so two passes, or two
//!   gateways reaping at once, write one settle, and a hold the gateway
//!   settled is never reaped. Every gateway runs a reaper; they need no
//!   coordination.
//! - **After the request, not during it.** The lifetime is far longer than
//!   any request should take. A settlement that arrives after its hold was
//!   reaped is a replay to the ledger and changes nothing: the request stays
//!   counted at its estimate. Garmr has no body deadline yet (README, "Not
//!   there yet"), so a stream that outlives 72 hours is the one way to see it.
//! - **Off the request path.** On a one-connection pool of its own, never
//!   the admission pool. Each statement is bounded by `statement_timeout`
//!   and `lock_timeout`. It reads the ledger one window of `at` (the insert
//!   time) at a time, from a watermark it keeps in memory; a window that
//!   times out is halved and read again (down to one second), and grows back
//!   after reads that succeed, so one busy hour never stops the reaper.
//!   A new reaper starts [`ReaperTiming::lookback`] (7 days) before the
//!   lifetime's cut-off; a hold older than that when the reaper first reads
//!   (one already in the ledger more than 10 days at the upgrade that brings
//!   the reaper, or after a week with no instance running) stays open, and
//!   is listed by the query in `docs/operations.md`.
//! - **Its index, built at runtime.** It reads through the BRIN index
//!   `ledger_entries_at_brin` on `at`, which [`ensure_index`] builds with
//!   `CREATE INDEX CONCURRENTLY` rather than a migration: a migration runs
//!   under sqlx's advisory lock, and a concurrent build waits for every older
//!   snapshot, including another replica's wait on that lock, a deadlock on
//!   any rollout of two replicas at once. Here only the instance that takes
//!   [`INDEX_LOCK`] (non-blocking) builds, an invalid index left by an
//!   interrupted build is dropped and rebuilt under that lock, and the
//!   reaper doesn't read until the index is valid. Startup never waits for
//!   it. The ledger is append-only and `at` rises with its physical order,
//!   so a BRIN index costs the reserve insert almost nothing.
//! - **Not during an outage.** It reads only while this instance's store is
//!   up ([`Health::Up`]), so a settlement buffered by a long outage is
//!   replayed before its hold can be reaped. Another instance's buffer is
//!   not visible to it: an outage of more than 72 hours that one instance
//!   recovers from before another can still lose that one's late settles to
//!   the estimate.
//! - **Postgres's clock.** The cut-off is `now()` on the server, the clock
//!   that wrote `at`, never the host's. `at` is a transaction's start, not
//!   its commit, so the watermark relies on no ledger transaction staying
//!   open anywhere near the lifetime; the gate and the writer bound theirs
//!   to seconds (`statement_timeout`, `idle_in_transaction_session_timeout`).
//! - **Seen on `/metrics`.** With metrics attached ([`HoldReaper::with_metrics`]),
//!   `garmr_holds_expired_total` counts what it settles,
//!   `garmr_reaper_pass_failures_total{reason}` each pass that stopped short
//!   (`index`, `timeout`, `read`), and `garmr_reaper_behind_seconds` the time
//!   since a pass last read up to the cut-off, so a reaper that stops making
//!   progress (a window it can't get past, an index it can't build, a store
//!   that stays down) shows as a gauge that keeps growing, not only as one
//!   warning a minute. A failed read also checks the index again next pass,
//!   so one dropped after it was built is rebuilt.
//!
//! Loose requests hold nothing in Postgres: their zero `reserve` is written
//! with their settle, in one transaction, so only `strict` reserves are read.

use std::{sync::Arc, time::Duration};

use sqlx::{PgPool, Postgres, Transaction, postgres::PgPoolOptions};
use time::OffsetDateTime;
use tokio::task::JoinHandle;

use super::{Health, Outage, PgStore};
use crate::metrics::{Metrics, ReaperFailure};

/// How long a hold lives before the reaper settles it at its estimate.
const HOLD_TTL: Duration = Duration::from_secs(72 * 60 * 60);
/// How often the reaper looks for expired holds.
const REAP_EVERY: Duration = Duration::from_secs(60);
/// How far before the cut-off a new reaper starts looking.
const LOOKBACK: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The most of the ledger, by `at`, one statement reads.
const WINDOW: Duration = Duration::from_secs(5 * 60);
/// The least a timed-out window is halved to.
const MIN_WINDOW: Duration = Duration::from_secs(1);
/// Server-side limits on one reaping statement and its lock waits.
const STATEMENT_TIMEOUT: Duration = Duration::from_secs(5);
const LOCK_TIMEOUT: &str = "2s";
/// The least statement limit: Postgres reads 0 as no limit at all.
const MIN_STATEMENT_TIMEOUT: Duration = Duration::from_millis(1);
/// The most Postgres takes (`i32::MAX` milliseconds); above it every
/// `SET LOCAL` would fail.
const MAX_STATEMENT_TIMEOUT: Duration = Duration::from_millis(i32::MAX as u64);
/// How long the reaper waits for its one connection.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);
/// The outcome and the flag of a reaped hold's settle.
pub const HOLD_EXPIRED: &str = "hold_expired";
/// The most reaped request IDs one pass logs one by one.
const LOGGED_PER_PASS: usize = 100;
/// The index the reaper reads through.
pub const REAPER_INDEX: &str = "ledger_entries_at_brin";
/// The session advisory lock one instance takes to build [`REAPER_INDEX`]
/// (`garmr` in ASCII, then 1; sqlx's migration lock is derived from the
/// database name, so they can't collide in practice).
pub const INDEX_LOCK: i64 = 0x6761_726d_7200_0001;
/// Postgres's SQLSTATE for a statement cancelled by `statement_timeout`.
const QUERY_CANCELED: &str = "57014";

/// The reaper's lifetime, interval, lookback, window and statement limit.
/// `Default` is production's; tests pass shorter ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReaperTiming {
    /// How long a hold lives before it is settled at its estimate (72 h).
    pub ttl: Duration,
    /// How often the reaper looks (60 s).
    pub every: Duration,
    /// How far before the cut-off a new reaper starts (7 days).
    pub lookback: Duration,
    /// The most of the ledger, by insert time, one statement reads (5 min).
    pub window: Duration,
    /// The server-side limit on one reaping statement (5 s); a window that
    /// passes it is halved.
    pub statement_timeout: Duration,
}

impl Default for ReaperTiming {
    fn default() -> Self {
        Self {
            ttl: HOLD_TTL,
            every: REAP_EVERY,
            lookback: LOOKBACK,
            window: WINDOW,
            statement_timeout: STATEMENT_TIMEOUT,
        }
    }
}

impl ReaperTiming {
    /// `self` with a usable interval, window and statement limit: a zero
    /// interval or window would spin, and a zero limit is none at all.
    fn floored(self) -> Self {
        Self {
            every: self.every.max(super::timing::MIN_WAIT),
            window: self.window.max(MIN_WINDOW),
            statement_timeout: self
                .statement_timeout
                .clamp(MIN_STATEMENT_TIMEOUT, MAX_STATEMENT_TIMEOUT),
            ..self
        }
    }
}

/// Why a pass stopped short, with what it reaped before it did (those
/// windows stay read; the rest are read again next pass).
#[derive(Debug)]
pub struct ReapError {
    /// The stage that failed, as `garmr_reaper_pass_failures_total` labels it.
    pub failure: ReaperFailure,
    /// The database error.
    pub source: sqlx::Error,
    /// Holds settled in the windows read before the failure.
    pub reaped: Vec<Reaped>,
}

impl ReapError {
    fn new(failure: ReaperFailure, source: sqlx::Error) -> Self {
        Self {
            failure,
            source,
            reaped: Vec::new(),
        }
    }

    /// Static text for the log line; the database error goes beside it.
    fn failure_text(&self) -> &'static str {
        match self.failure {
            ReaperFailure::Index => {
                "the hold reaper could not check or build its index; trying again at the next pass"
            }
            ReaperFailure::Timeout => {
                "a hold reaper read timed out at its smallest window; trying again at the next pass"
            }
            ReaperFailure::Read => {
                "the hold reaper could not read or settle the ledger; trying again at the next pass"
            }
        }
    }
}

impl std::fmt::Display for ReapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.failure_text())
    }
}

impl std::error::Error for ReapError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// One reaped hold.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Reaped {
    /// The request whose hold expired.
    pub request_id: String,
    /// What it stays counted at: its estimate, in micro-USD.
    pub amount_micros: i64,
    /// Tool calls held on the expired reserve (0 for model calls).
    #[cfg(feature = "mcp")]
    pub tool_calls: i64,
}

/// Finds holds older than their lifetime with no settle, and settles them
/// at their estimate. Keeps how far it has read; see the module docs.
pub struct HoldReaper {
    pool: PgPool,
    timing: ReaperTiming,
    outage: Option<Arc<Outage>>,
    metrics: Option<Arc<Metrics>>,
    /// Everything inserted before this has been read.
    read_to: Option<OffsetDateTime>,
    /// The window it reads next: `timing.window`, or less after a timeout.
    window: Duration,
    /// Whether [`REAPER_INDEX`] has been seen valid.
    indexed: bool,
}

impl std::fmt::Debug for HoldReaper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HoldReaper")
            .field("timing", &self.timing)
            .field("read_to", &self.read_to)
            .field("window", &self.window)
            .field("indexed", &self.indexed)
            .finish_non_exhaustive()
    }
}

impl HoldReaper {
    /// A reaper on a one-connection pool of its own, reading only while
    /// `outage` says the store is up, with production's timing.
    #[must_use]
    pub fn new(store: &PgStore, outage: Arc<Outage>) -> Self {
        Self::with_timing(store, ReaperTiming::default()).watching(outage)
    }

    /// As [`HoldReaper::new`], with `timing` (tests shorten it) and no
    /// outage state (it reads whenever asked).
    #[doc(hidden)]
    #[must_use]
    pub fn with_timing(store: &PgStore, timing: ReaperTiming) -> Self {
        let timing = timing.floored();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(ACQUIRE_TIMEOUT)
            .connect_lazy_with((*store.pool().connect_options()).clone());
        Self {
            pool,
            timing,
            outage: None,
            metrics: None,
            read_to: None,
            window: timing.window,
            indexed: false,
        }
    }

    /// Reads only while `outage` says the store is up.
    #[doc(hidden)]
    #[must_use]
    pub fn watching(self, outage: Arc<Outage>) -> Self {
        Self {
            outage: Some(outage),
            ..self
        }
    }

    /// Counts what it reaps, its failures and its lag in `metrics`, and
    /// starts the lag's clock now.
    #[must_use]
    pub fn with_metrics(self, metrics: Arc<Metrics>) -> Self {
        metrics.reaper_started();
        Self {
            metrics: Some(metrics),
            ..self
        }
    }

    /// The window the next read takes (shrinks after a timeout).
    #[doc(hidden)]
    #[must_use]
    pub fn window(&self) -> Duration {
        self.window
    }

    /// One pass: once the index is valid (built here if no other instance
    /// is building it), reads the ledger from where the last pass stopped
    /// up to the cut-off (`now() − ttl` on the server), one window at a
    /// time, and settles each hold it finds without a settle. Returns what
    /// it reaped; nothing while the store is not up or the index not ready.
    /// Counted in the attached metrics either way.
    ///
    /// # Errors
    ///
    /// The first database error that halving the window doesn't cure, with
    /// what was reaped before it. The windows read before it stay read; the
    /// rest are read again next pass, which also checks the index again.
    pub async fn pass(&mut self) -> Result<Vec<Reaped>, ReapError> {
        let result = self.read().await;
        if let Some(metrics) = &self.metrics {
            match &result {
                Ok(Some(reaped)) => {
                    metrics.holds_expired(reaped.len());
                    metrics.reaper_caught_up();
                }
                Ok(None) => {}
                Err(error) => {
                    metrics.holds_expired(error.reaped.len());
                    metrics.reaper_failed(error.failure);
                }
            }
        }
        if result.is_err() {
            // An index dropped after it was seen valid would make every read
            // a sequential scan: look again before the next read.
            self.indexed = false;
        }
        result.map(Option::unwrap_or_default)
    }

    /// [`HoldReaper::pass`]'s work: `None` when it read nothing (store not
    /// up, index not ready), else what it reaped up to the cut-off.
    async fn read(&mut self) -> Result<Option<Vec<Reaped>>, ReapError> {
        if self
            .outage
            .as_ref()
            .is_some_and(|outage| outage.health() != Health::Up)
        {
            return Ok(None);
        }
        if !self.indexed {
            self.indexed = ensure_index(&self.pool)
                .await
                .map_err(|error| ReapError::new(ReaperFailure::Index, error))?;
            if !self.indexed {
                return Ok(None);
            }
        }
        let cutoff: OffsetDateTime = sqlx::query_scalar("SELECT now() - make_interval(secs => $1)")
            .bind(self.timing.ttl.as_secs_f64())
            .fetch_one(&self.pool)
            .await
            .map_err(|error| ReapError::new(ReaperFailure::Read, error))?;
        let mut from = self
            .read_to
            .unwrap_or_else(|| cutoff - self.timing.lookback);
        let mut reaped = Vec::new();
        while let Some((start, end)) = windows(from, cutoff, self.window).next() {
            match reap_window(&self.pool, start, end, self.timing.statement_timeout).await {
                Ok(found) => {
                    reaped.extend(found);
                    from = end;
                    self.read_to = Some(from);
                    self.window = next_window(self.window, self.timing.window, false);
                }
                Err(error) if is_timeout(&error) && self.window > MIN_WINDOW => {
                    self.window = next_window(self.window, self.timing.window, true);
                    tracing::info!(
                        window_ms = u64::try_from(self.window.as_millis()).unwrap_or(u64::MAX),
                        "a hold reaper read timed out; reading a smaller window"
                    );
                }
                Err(error) => {
                    let failure = if is_timeout(&error) {
                        ReaperFailure::Timeout
                    } else {
                        ReaperFailure::Read
                    };
                    return Err(ReapError {
                        failure,
                        source: error,
                        reaped,
                    });
                }
            }
        }
        Ok(Some(reaped))
    }

    /// Runs a pass every [`ReaperTiming::every`] until the handle is
    /// dropped. Failures are logged and retried at the next pass.
    #[must_use]
    pub fn spawn(mut self) -> ReaperHandle {
        let every = self.timing.every;
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(every);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                match self.pass().await {
                    Ok(reaped) => log_reaped(&reaped),
                    Err(error) => {
                        log_reaped(&error.reaped);
                        tracing::warn!(
                            reason = error.failure.as_str(),
                            error = %error.source,
                            "{error}"
                        );
                    }
                }
            }
        });
        ReaperHandle { task }
    }
}

/// The running reaper. Dropping it stops the task: a pass cut short only
/// leaves holds for the next reaper, since each settle is idempotent.
#[derive(Debug)]
pub struct ReaperHandle {
    task: JoinHandle<()>,
}

impl ReaperHandle {
    /// Whether the task has stopped.
    #[doc(hidden)]
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

impl Drop for ReaperHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Whether `error` is a statement cancelled by `statement_timeout`.
fn is_timeout(error: &sqlx::Error) -> bool {
    error
        .as_database_error()
        .and_then(|db| db.code())
        .is_some_and(|code| code == QUERY_CANCELED)
}

/// The next window: half of `current` after a timeout (at least
/// [`MIN_WINDOW`]), else double it, never above `max`.
fn next_window(current: Duration, max: Duration, timed_out: bool) -> Duration {
    if timed_out {
        (current / 2).max(MIN_WINDOW)
    } else {
        current.saturating_mul(2).min(max)
    }
}

/// Makes sure [`REAPER_INDEX`] exists and is valid. Returns `false` when
/// another instance holds [`INDEX_LOCK`] (it is building the index): the
/// caller tries again next pass. Under the lock, an invalid index is a
/// build that was interrupted, so it is dropped and built again. The build
/// runs with no statement timeout, on this connection only.
///
/// # Errors
///
/// A database error, including a build cancelled by Postgres (a deadlock
/// with a schema change, say): the next pass drops and rebuilds it.
pub async fn ensure_index(pool: &PgPool) -> Result<bool, sqlx::Error> {
    const VALID: &str = "SELECT i.indisvalid FROM pg_index i
                         JOIN pg_class c ON c.oid = i.indexrelid
                         WHERE c.relname = $1
                           AND c.relnamespace = current_schema()::regnamespace";
    let mut conn = pool.acquire().await?;
    let valid: Option<bool> = sqlx::query_scalar(VALID)
        .bind(REAPER_INDEX)
        .fetch_optional(&mut *conn)
        .await?;
    if valid == Some(true) {
        return Ok(true);
    }
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(INDEX_LOCK)
        .fetch_one(&mut *conn)
        .await?;
    if !locked {
        return Ok(false);
    }
    let built = build_index(&mut conn, VALID).await;
    let unlocked = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(INDEX_LOCK)
        .execute(&mut *conn)
        .await;
    if unlocked.is_err() {
        // A session lock that couldn't be released dies with the session.
        conn.close_on_drop();
    }
    built?;
    Ok(true)
}

/// Under [`INDEX_LOCK`]: drops an invalid [`REAPER_INDEX`], then builds it.
async fn build_index(conn: &mut sqlx::PgConnection, valid_sql: &str) -> Result<(), sqlx::Error> {
    let valid: Option<bool> = sqlx::query_scalar(sqlx::AssertSqlSafe(valid_sql.to_owned()))
        .bind(REAPER_INDEX)
        .fetch_optional(&mut *conn)
        .await?;
    match valid {
        Some(true) => return Ok(()),
        Some(false) => {
            tracing::warn!(
                index = REAPER_INDEX,
                "dropping an index an interrupted build left invalid"
            );
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "DROP INDEX CONCURRENTLY IF EXISTS {REAPER_INDEX}"
            )))
            .execute(&mut *conn)
            .await?;
        }
        None => {}
    }
    tracing::info!(
        index = REAPER_INDEX,
        "building the hold reaper's index, concurrently"
    );
    sqlx::query("SET statement_timeout = 0")
        .execute(&mut *conn)
        .await?;
    let built = sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE INDEX CONCURRENTLY IF NOT EXISTS {REAPER_INDEX}
             ON ledger_entries USING brin (at) WITH (autosummarize = on)"
    )))
    .execute(&mut *conn)
    .await;
    sqlx::query("RESET statement_timeout")
        .execute(&mut *conn)
        .await?;
    built.map(|_| ())
}

/// `[from, to)` cut into consecutive windows of at most `step`; none when
/// `from` is not before `to`.
fn windows(
    from: OffsetDateTime,
    to: OffsetDateTime,
    step: Duration,
) -> impl Iterator<Item = (OffsetDateTime, OffsetDateTime)> {
    let mut start = from;
    std::iter::from_fn(move || {
        if start >= to {
            return None;
        }
        let end = start
            .checked_add(time::Duration::try_from(step).ok()?)?
            .min(to);
        let window = (start, end);
        start = end;
        Some(window)
    })
}

/// Settles, at their estimate, the strict holds inserted in `[from, to)`
/// that have no settle. One transaction, bounded by `statement_timeout`
/// and [`LOCK_TIMEOUT`].
async fn reap_window(
    pool: &PgPool,
    from: OffsetDateTime,
    to: OffsetDateTime,
    statement_timeout: Duration,
) -> Result<Vec<Reaped>, sqlx::Error> {
    let mut tx: Transaction<'_, Postgres> = pool.begin().await?;
    // A whole number of milliseconds, from a `Duration`: nothing to quote.
    let statement_ms = statement_timeout.as_millis().max(1);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET LOCAL statement_timeout = {statement_ms}"
    )))
    .execute(&mut *tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "SET LOCAL lock_timeout = '{LOCK_TIMEOUT}'"
    )))
    .execute(&mut *tx)
    .await?;
    // A settle copies its reserve's identity, start, provider and strategy
    // (the `ledger_entries_settle_matches_reserve` trigger checks all but
    // the provider, which since migration 0008 may differ), its
    // flags (say `during_outage`), and its amount and tokens: the estimate,
    // so `final − held` is 0 and no counter needs to move.
    #[cfg(feature = "mcp")]
    let reaped = sqlx::query_as::<_, Reaped>(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, tool_calls, requested_model,
             catalog_version, override_version, provider, enforcement, flags, outcome)
         SELECT r.request_id, 'settle', r.started_at, r.org_id, r.team_id, r.membership_id,
                r.key_id, r.amount_micros, r.tokens, r.tool_calls, r.requested_model,
                r.catalog_version, r.override_version, r.provider, r.enforcement,
                array_append(array_remove(r.flags, $3::text), $3::text), $3
         FROM ledger_entries r
         WHERE r.kind = 'reserve' AND r.enforcement = 'strict' AND r.at >= $1 AND r.at < $2
           AND NOT EXISTS (SELECT 1 FROM ledger_entries s
                           WHERE s.request_id = r.request_id AND s.kind = 'settle')
         ORDER BY r.at
         ON CONFLICT (request_id, kind) DO NOTHING
         RETURNING request_id, amount_micros, tool_calls",
    )
    .bind(from)
    .bind(to)
    .bind(HOLD_EXPIRED)
    .fetch_all(&mut *tx)
    .await?;
    // The default build copies `tool_calls` too: migration 0010 gave every
    // build the column, and in a fleet of both builds on one Postgres a
    // default gateway may reap an `mcp` gateway's tool-call hold.
    #[cfg(not(feature = "mcp"))]
    let reaped = sqlx::query_as::<_, Reaped>(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, tool_calls, requested_model,
             catalog_version, override_version, provider, enforcement, flags, outcome)
         SELECT r.request_id, 'settle', r.started_at, r.org_id, r.team_id, r.membership_id,
                r.key_id, r.amount_micros, r.tokens, r.tool_calls, r.requested_model,
                r.catalog_version, r.override_version, r.provider, r.enforcement,
                array_append(array_remove(r.flags, $3::text), $3::text), $3
         FROM ledger_entries r
         WHERE r.kind = 'reserve' AND r.enforcement = 'strict' AND r.at >= $1 AND r.at < $2
           AND NOT EXISTS (SELECT 1 FROM ledger_entries s
                           WHERE s.request_id = r.request_id AND s.kind = 'settle')
         ORDER BY r.at
         ON CONFLICT (request_id, kind) DO NOTHING
         RETURNING request_id, amount_micros",
    )
    .bind(from)
    .bind(to)
    .bind(HOLD_EXPIRED)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(reaped)
}

/// One warning per reaped hold, up to [`LOGGED_PER_PASS`], then a count.
fn log_reaped(reaped: &[Reaped]) {
    for hold in reaped.iter().take(LOGGED_PER_PASS) {
        tracing::warn!(
            request_id = %hold.request_id,
            amount_micros = hold.amount_micros,
            "a hold expired without a settlement: settled at its estimate (hold_expired)"
        );
    }
    if reaped.len() > LOGGED_PER_PASS {
        tracing::warn!(
            reaped = reaped.len(),
            logged = LOGGED_PER_PASS,
            "more holds expired in this pass than were logged one by one"
        );
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    #[test]
    fn windows_cover_the_range_once_in_order() {
        // Arrange
        let from = datetime!(2026-11-30 00:00 UTC);
        let to = datetime!(2026-11-30 02:30 UTC);

        // Act
        let got: Vec<_> = windows(from, to, Duration::from_secs(3600)).collect();

        // Assert: back to back, the last one cut short at `to`.
        assert_eq!(
            got,
            vec![
                (from, datetime!(2026-11-30 01:00 UTC)),
                (
                    datetime!(2026-11-30 01:00 UTC),
                    datetime!(2026-11-30 02:00 UTC)
                ),
                (datetime!(2026-11-30 02:00 UTC), to),
            ]
        );
    }

    #[test]
    fn no_windows_when_the_range_is_empty_or_backwards() {
        let at = datetime!(2026-11-30 00:00 UTC);
        assert_eq!(windows(at, at, Duration::from_secs(60)).count(), 0);
        assert_eq!(
            windows(at, at - time::Duration::hours(1), Duration::from_secs(60)).count(),
            0
        );
    }

    #[test]
    fn production_timing_outlives_any_request_and_reads_a_week_back() {
        let timing = ReaperTiming::default();
        assert_eq!(timing.ttl, Duration::from_secs(3 * 86_400));
        assert_eq!(timing.lookback, Duration::from_secs(7 * 86_400));
        assert!(
            timing.window <= timing.ttl,
            "a window never spans a whole lifetime"
        );
        assert_eq!(timing.statement_timeout, Duration::from_secs(5));
    }

    #[test]
    fn a_zero_interval_or_window_is_floored() {
        let timing = ReaperTiming {
            ttl: Duration::ZERO,
            every: Duration::ZERO,
            lookback: Duration::ZERO,
            window: Duration::ZERO,
            statement_timeout: Duration::ZERO,
        }
        .floored();
        assert!(timing.every > Duration::ZERO);
        assert!(timing.window > Duration::ZERO);
        assert!(
            timing.statement_timeout > Duration::ZERO,
            "0 would mean no limit"
        );
        let huge = ReaperTiming {
            statement_timeout: Duration::MAX,
            ..ReaperTiming::default()
        }
        .floored();
        assert_eq!(
            huge.statement_timeout, MAX_STATEMENT_TIMEOUT,
            "Postgres's most"
        );
    }

    #[test]
    fn a_timed_out_window_halves_down_to_a_second_then_grows_back_to_its_cap() {
        let max = Duration::from_secs(300);
        assert_eq!(next_window(max, max, true), Duration::from_secs(150));
        assert_eq!(
            next_window(Duration::from_millis(1500), max, true),
            MIN_WINDOW
        );
        assert_eq!(next_window(MIN_WINDOW, max, true), MIN_WINDOW);
        assert_eq!(
            next_window(Duration::from_secs(100), max, false),
            Duration::from_secs(200)
        );
        assert_eq!(next_window(Duration::from_secs(200), max, false), max);
        assert_eq!(next_window(max, max, false), max);
    }

    #[tokio::test]
    async fn a_reaper_reads_nothing_while_its_store_is_down() {
        // Arrange: a pool that would fail if it were ever used.
        let pool = PgPool::connect_lazy("postgres://garmr@127.0.0.1:1/none").expect("lazy pool");
        let outage = Arc::new(Outage::new(8));
        outage.mark_down(&"test");
        let mut reaper =
            HoldReaper::with_timing(&PgStore::from_pool(pool), ReaperTiming::default())
                .watching(outage);

        // Act
        let reaped = reaper.pass().await;

        // Assert: no database call was made, so no connection error.
        assert_eq!(reaped.expect("no read"), Vec::new());
    }

    #[test]
    fn each_failure_has_its_own_warning() {
        let texts: Vec<_> = ReaperFailure::ALL
            .map(|failure| ReapError::new(failure, sqlx::Error::PoolTimedOut).to_string())
            .into();
        assert!(texts[0].contains("index"));
        assert!(texts[1].contains("timed out"));
        assert!(texts[2].contains("read or settle"));
    }

    #[test]
    fn the_index_lock_is_garmrs_own() {
        assert_eq!(&INDEX_LOCK.to_be_bytes()[..5], b"garmr");
    }
}
