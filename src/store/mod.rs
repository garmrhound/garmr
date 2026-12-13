//! Postgres, Garmr's only durable store (ADR 0002).
//!
//! Every query is a runtime `sqlx::query`, so building needs no database.
//! Migrations are embedded in the binary and applied at startup.

mod backlog;
mod batch;
mod check;
mod claims;
mod counters;
mod decisions;
mod detail;
mod failpoint;
mod far_zone;
mod gate;
mod ledger;
#[cfg(feature = "mcp")]
mod mcp_grants;
mod memory;
mod outage;
mod reaper;
mod refresh;
mod resync;
mod rules;
mod snapshot;
mod spend;
mod timing;
mod two_zone;
mod writer;

use std::{str::FromStr, time::Duration};

use sqlx::{
    Connection, PgConnection, PgPool,
    migrate::{MigrateError, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
};

pub use claims::{BudgetClaims, BudgetKey, Claim, ClaimError, ClaimTotal, Held};
pub use decisions::{
    BATCH as DECISION_BATCH, DECISION_QUEUE_ENTRIES, DecisionExpiry, DecisionExpiryHandle,
    DecisionSink, DecisionTiming, DecisionWriter, EXPIRY_BATCH, EXPIRY_PASS_LIMIT,
    LINGER as DECISION_LINGER, decision_store, decision_store_with_timing,
};
#[cfg(feature = "failpoints")]
pub use failpoint::{Failpoint, Failpoints};
pub use far_zone::{ClaimOutcome, FarHold, FarZone, FarZoneStats, Renewal};
pub use gate::PgBudgetGate;
#[cfg(feature = "failpoints")]
pub use ledger::ledger_with_failpoints;
pub use ledger::{FAR_ZONE_FLAG, LedgerSink, ledger, ledger_with_timing};
pub use memory::{MemoryBudgetGate, MemorySink, memory_store};
pub use outage::{Health, MIN_OUTAGE_BUFFER, Outage, OutageStats};
pub use reaper::{
    HOLD_EXPIRED, HoldReaper, INDEX_LOCK, REAPER_INDEX, ReapError, Reaped, ReaperHandle,
    ReaperTiming, ensure_index,
};
pub use refresh::{RefreshTiming, Refresher};
#[cfg(feature = "failpoints")]
pub use resync::ended_transactions;
pub use resync::{ResyncError, ResyncHandle, STALE_AFTER, SpendResync};
pub use timing::{GateTiming, WriterTiming};
pub use two_zone::TwoZone;
pub use writer::LedgerWriter;

/// SQLSTATE raised when the schema refuses a change: an UPDATE, DELETE or
/// TRUNCATE of a history row, a change to a column that must not change, or
/// un-revoking a key. Raised by the triggers in `migrations/`.
pub const FORBIDDEN_CHANGE_SQLSTATE: &str = "GR001";

/// Connections in the admin API's own pool ([`PgStore::admin_pool`]).
pub const ADMIN_CONNECTIONS: u32 = 4;
const ADMIN_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);
/// Longest any admin statement may run, as a Postgres interval.
pub const ADMIN_STATEMENT_TIMEOUT: &str = "5s";
const ADMIN_LOCK_TIMEOUT: &str = "2s";
/// Connections in the settlement writer's own pool
/// ([`PgStore::writer_store`]): it writes one transaction at a time.
const WRITER_CONNECTIONS: u32 = 2;
const WRITER_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(2);
/// Connections in the pool admission asks on whether a commit that got no
/// answer went through ([`PgStore::lookup_pool`]).
const LOOKUP_CONNECTIONS: u32 = 2;

/// Connections a durable gateway holds besides its main pool and the admin
/// API's: the writer's and the commit lookup's pools, and the one-connection
/// pools of the spend resync, the hold reaper, the change listener, and the
/// decision store's writer and expiry (`docs/operations.md`, "Count Postgres
/// connections").
const OWN_POOL_CONNECTIONS: u32 = WRITER_CONNECTIONS + LOOKUP_CONNECTIONS + 5;

/// The most Postgres connections one durable gateway opens: its main pool
/// of `pool` (`database.max_connections`), its own small pools, and the
/// admin API's when it is served. What [`crate::accept::open_files_at_caps`]
/// counts for the database.
#[must_use]
pub const fn connections_at_most(pool: u32, admin: bool) -> u32 {
    let admin = if admin { ADMIN_CONNECTIONS } else { 0 };
    pool.saturating_add(OWN_POOL_CONNECTIONS)
        .saturating_add(admin)
}

/// How big the pool is, and how long to wait for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSettings {
    /// Upper bound on open connections. Authentication reads from memory, so
    /// the pool serves reloads, ledger writes and reservations. (The admin
    /// API has a pool of its own.)
    /// The change listener has one more connection of its own.
    pub max_connections: u32,
    /// How long to wait for a free connection (or the first connect) before
    /// reporting the store as unavailable.
    pub acquire_timeout: Duration,
}

impl Default for PoolSettings {
    fn default() -> Self {
        Self {
            max_connections: 16,
            acquire_timeout: Duration::from_secs(5),
        }
    }
}

/// The schema, embedded at build time from `migrations/`.
///
/// `ignore_missing`: during a rolling deploy, an older replica may restart
/// after a newer one has applied migrations it doesn't know. It must still
/// start, so migrations are expand-only (see `migrations/README.md`).
static MIGRATOR: Migrator = Migrator {
    ignore_missing: true,
    ..sqlx::migrate!("./migrations")
};

/// Why the store could not be set up. The messages never include the
/// connection URL, which carries the database password.
#[derive(Debug, thiserror::Error)]
pub enum StoreInitError {
    /// The parse error is dropped: it can quote parts of the URL.
    #[error("DATABASE_URL is not a valid Postgres connection URL")]
    InvalidUrl,
    /// Postgres is unreachable or rejected the login. The source carries
    /// the server's message, which may name the user and host, never the
    /// password.
    #[error("cannot connect to Postgres")]
    Connect(#[source] sqlx::Error),
    /// A migration failed, or an applied one was edited after release.
    #[error("cannot apply database migrations")]
    Migrate(#[source] MigrateError),
}

/// A connection pool to the control-plane and ledger database.
#[derive(Debug, Clone)]
pub struct PgStore {
    pool: PgPool,
}

impl PgStore {
    /// Parses `url`, then opens a pool and one connection to prove it works.
    ///
    /// # Errors
    ///
    /// [`StoreInitError::InvalidUrl`] for a malformed URL, or
    /// [`StoreInitError::Connect`] when Postgres can't be reached or rejects
    /// the login.
    pub async fn connect(url: &str, settings: PoolSettings) -> Result<Self, StoreInitError> {
        // `PgConnectOptions` derives `Debug` and prints the password: never
        // log it or keep it in a struct.
        let options = PgConnectOptions::from_str(url).map_err(|_| StoreInitError::InvalidUrl)?;
        let pool = PgPoolOptions::new()
            .max_connections(settings.max_connections)
            .acquire_timeout(settings.acquire_timeout)
            .connect_with(options)
            .await
            .map_err(StoreInitError::Connect)?;
        Ok(Self { pool })
    }

    /// Wraps an existing pool, such as the per-test database from `#[sqlx::test]`.
    #[must_use]
    pub fn from_pool(pool: PgPool) -> Self {
        Self { pool }
    }

    /// A small pool of its own for the admin API, on the same database: a
    /// busy or abusive admin client can't take connections the gateway
    /// needs. Every statement on it is bounded by [`ADMIN_STATEMENT_TIMEOUT`]
    /// and every lock wait by `ADMIN_LOCK_TIMEOUT`. Connects lazily.
    #[must_use]
    pub fn admin_pool(&self) -> PgPool {
        let options = (*self.pool.connect_options()).clone().options([
            ("statement_timeout", ADMIN_STATEMENT_TIMEOUT),
            ("lock_timeout", ADMIN_LOCK_TIMEOUT),
            (
                "idle_in_transaction_session_timeout",
                ADMIN_STATEMENT_TIMEOUT,
            ),
        ]);
        PgPoolOptions::new()
            .max_connections(ADMIN_CONNECTIONS)
            .acquire_timeout(ADMIN_ACQUIRE_TIMEOUT)
            .connect_lazy_with(options)
    }

    /// The same database through a small pool of its own, for the
    /// settlement writer: requests queueing for the gateway's connections
    /// can't hold up settlements (whose backlog would turn every org's
    /// requests away). Connects lazily.
    #[must_use]
    pub fn writer_store(&self) -> Self {
        let pool = PgPoolOptions::new()
            .max_connections(WRITER_CONNECTIONS)
            .acquire_timeout(WRITER_ACQUIRE_TIMEOUT)
            .connect_lazy_with((*self.pool.connect_options()).clone());
        Self { pool }
    }

    /// A small pool of its own on the same database, for asking whether a
    /// reservation's `COMMIT` that got no answer went through: on the
    /// gateway's pool the question would queue behind every admission
    /// waiting there (the pool serves in turn), and under the load that
    /// slows commits it would time out unanswered. Waits at most
    /// `acquire_timeout` for a connection. Connects lazily.
    pub(super) fn lookup_pool(&self, acquire_timeout: Duration) -> PgPool {
        PgPoolOptions::new()
            .max_connections(LOOKUP_CONNECTIONS)
            .acquire_timeout(acquire_timeout)
            .connect_lazy_with((*self.pool.connect_options()).clone())
    }

    /// Applies any migrations not yet applied. sqlx holds a Postgres advisory
    /// lock while it runs, so replicas starting together don't race.
    ///
    /// # Errors
    ///
    /// [`StoreInitError::Migrate`] if a migration fails, or if an applied
    /// migration was edited after release (its checksum no longer matches).
    pub async fn migrate(&self) -> Result<(), StoreInitError> {
        MIGRATOR
            .run(&self.pool)
            .await
            .map_err(StoreInitError::Migrate)
    }

    /// The number of migrations embedded in this binary.
    #[must_use]
    pub fn migration_count() -> usize {
        MIGRATOR.iter().count()
    }

    /// The underlying pool, for queries in the `store` submodules and tests.
    #[must_use]
    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

/// SQLSTATEs that say the database is busy, not gone: serialisation
/// failure, deadlock, lock timeout, statement timeout.
const BUSY_SQLSTATES: [&str; 4] = ["40001", "40P01", "55P03", "57014"];

/// What a database error says about the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The connection failed: refused, reset, a broken handshake (a proxy
    /// that accepts and then hangs up shows up as `Protocol`), or the
    /// server shutting down (classes 08 and 57P).
    Down,
    /// The database answered but too slowly, or the pool had no free
    /// connection: contention, or a connection lost silently. Only a probe
    /// on a fresh connection can tell which.
    Busy,
    /// Anything else, such as a constraint violation: retrying won't help.
    Other,
}

fn fault(error: &sqlx::Error) -> Fault {
    match error {
        sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_)
        | sqlx::Error::WorkerCrashed => Fault::Down,
        sqlx::Error::PoolTimedOut => Fault::Busy,
        sqlx::Error::Database(error) => match error.code() {
            // 25006: a read-only transaction, what a connection to a
            // demoted primary sees after a failover.
            Some(code) if code.starts_with("08") || code.starts_with("57P") || code == "25006" => {
                Fault::Down
            }
            // Class 53: too many connections, out of memory or disk.
            Some(code) if BUSY_SQLSTATES.contains(&code.as_ref()) || code.starts_with("53") => {
                Fault::Busy
            }
            _ => Fault::Other,
        },
        _ => Fault::Other,
    }
}

/// Whether `error` means the database is down or overloaded, so the same
/// request may work later (the admin API answers 503), rather than a
/// request it will always refuse.
#[must_use]
pub fn is_unavailable(error: &sqlx::Error) -> bool {
    fault(error) != Fault::Other
}

/// Whether Postgres answers a trivial query on a new connection within
/// `within`. A fresh connection, not the pool's: a pool exhausted by
/// stuck connections must not look like a dead server, and a pooled
/// connection lost silently must not look like a live one.
async fn probe(store: &PgStore, within: Duration) -> bool {
    let options = store.pool().connect_options();
    let check = async {
        let mut conn = PgConnection::connect_with(&options).await?;
        sqlx::query("SELECT 1").execute(&mut conn).await?;
        conn.close().await
    };
    matches!(tokio::time::timeout(within, check).await, Ok(Ok(())))
}

/// A `BEGIN` that also sets the transaction's statement and lock timeouts
/// (`timeout`), and how long it may sit idle (between statements, or
/// waiting for its `COMMIT`) before Postgres ends the session and rolls it
/// back (`idle`), sent as one simple query: one round trip instead of
/// several. The values are whole numbers of milliseconds, never text from
/// outside.
fn begin_with_timeouts(timeout: Duration, idle: Duration) -> String {
    let ms = timeout.as_millis().max(1);
    let idle_ms = idle.as_millis().max(1);
    format!(
        "BEGIN; SET LOCAL statement_timeout = {ms}; SET LOCAL lock_timeout = {ms}; \
         SET LOCAL idle_in_transaction_session_timeout = {idle_ms}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_failures_are_down_and_slowness_is_busy() {
        // Arrange: a proxy that accepts and then hangs up shows up as a
        // protocol error during the handshake.
        let cases = [
            (
                sqlx::Error::Io(std::io::ErrorKind::ConnectionReset.into()),
                Fault::Down,
            ),
            (
                sqlx::Error::Protocol("unexpected response from SSLRequest: 0x00".into()),
                Fault::Down,
            ),
            (sqlx::Error::WorkerCrashed, Fault::Down),
            (sqlx::Error::PoolTimedOut, Fault::Busy),
            (sqlx::Error::RowNotFound, Fault::Other),
            (sqlx::Error::PoolClosed, Fault::Other),
            (sqlx::Error::ColumnNotFound("spent".into()), Fault::Other),
        ];

        // Act + Assert
        for (error, expected) in &cases {
            assert_eq!(fault(error), *expected, "{error:?}");
            assert_eq!(
                is_unavailable(error),
                *expected != Fault::Other,
                "{error:?}"
            );
        }
    }

    #[test]
    fn a_reservation_begins_with_its_statement_lock_and_idle_limits_in_milliseconds() {
        // Arrange
        let (timeout, idle) = (Duration::from_millis(250), Duration::from_secs(4));

        // Act
        let begin = begin_with_timeouts(timeout, idle);

        // Assert
        assert_eq!(
            begin,
            "BEGIN; SET LOCAL statement_timeout = 250; SET LOCAL lock_timeout = 250; \
             SET LOCAL idle_in_transaction_session_timeout = 4000"
        );
    }
}
