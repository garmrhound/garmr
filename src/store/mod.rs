//! Postgres, Garmr's only durable store (ADR 0002).
//!
//! Every query is a runtime `sqlx::query`, so building needs no database.
//! Migrations are embedded in the binary and applied at startup.

mod backlog;
mod batch;
mod check;
mod counters;
mod detail;
mod gate;
mod ledger;
mod memory;
mod outage;
mod refresh;
mod rules;
mod snapshot;
mod spend;
mod writer;

use std::{net::IpAddr, str::FromStr, time::Duration};

use sqlx::{
    Connection, PgConnection, PgPool,
    migrate::{MigrateError, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};

pub use gate::PgBudgetGate;
pub use ledger::{LedgerSink, ledger};
pub use memory::{MemoryBudgetGate, MemorySink, memory_store};
pub use outage::{Health, MIN_OUTAGE_BUFFER, Outage, OutageStats};
pub use refresh::Refresher;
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

/// A `BEGIN` that also sets the transaction's statement and lock timeouts,
/// sent as one simple query: one round trip instead of two. The value is a
/// whole number of milliseconds, never text from outside.
fn begin_with_timeouts(timeout: Duration) -> String {
    let ms = timeout.as_millis().max(1);
    format!("BEGIN; SET LOCAL statement_timeout = {ms}; SET LOCAL lock_timeout = {ms}")
}

/// Bounds the current transaction's statements and lock waits on the
/// server, as `timeout` (a Postgres interval such as `250ms`).
async fn set_timeouts(conn: &mut PgConnection, timeout: &str) -> Result<(), sqlx::Error> {
    sqlx::query(
        "SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $1, true)",
    )
    .bind(timeout)
    .execute(conn)
    .await?;
    Ok(())
}

/// Whether `url` lets the connection to a non-local server go unprotected:
/// `sslmode` is `disable`, `allow` or `prefer` (the default, which silently
/// falls back to plain text), or `require`, which encrypts but doesn't check
/// the server's certificate, so anyone on the path can pose as the server.
/// Only `verify-ca` and `verify-full` pass. A malformed URL answers `false`;
/// connecting reports it.
#[must_use]
pub fn is_cleartext_remote(url: &str) -> bool {
    let Ok(options) = PgConnectOptions::from_str(url) else {
        return false;
    };
    let host = options.get_host();
    let local = options.get_socket().is_some()
        || host.starts_with('/')
        || host.eq_ignore_ascii_case("localhost")
        || host
            .trim_matches(['[', ']'])
            .parse::<IpAddr>()
            .is_ok_and(|ip| ip.is_loopback());
    let verified = matches!(
        options.get_ssl_mode(),
        PgSslMode::VerifyCa | PgSslMode::VerifyFull
    );
    !local && !verified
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
    fn only_a_remote_server_without_verified_tls_is_cleartext() {
        let cases = [
            ("postgres://u:p@db.internal/garmr", true),
            ("postgres://u:p@db.internal/garmr?sslmode=prefer", true),
            ("postgres://u:p@10.0.0.5/garmr?sslmode=disable", true),
            ("postgres://u:p@db.internal/garmr?sslmode=require", true),
            ("postgres://u:p@db.internal/garmr?sslmode=verify-ca", false),
            (
                "postgres://u:p@db.internal/garmr?sslmode=verify-full",
                false,
            ),
            ("postgres://u:p@localhost/garmr", false),
            ("postgres://u:p@127.0.0.1/garmr", false),
            ("postgres://u:p@[::1]/garmr", false),
            ("postgres://u:p@%2Fvar%2Frun%2Fpostgresql/garmr", false),
            ("not a url", false),
        ];

        for (url, expected) in cases {
            assert_eq!(is_cleartext_remote(url), expected, "{url}");
        }
    }
}
