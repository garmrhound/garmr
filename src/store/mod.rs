//! Postgres, Garmr's only durable store (ADR 0002).
//!
//! Every query is a runtime `sqlx::query`, so building needs no database.
//! Migrations are embedded in the binary and applied at startup.

use std::{str::FromStr, time::Duration};

use sqlx::{
    PgPool,
    migrate::{MigrateError, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions},
};

/// SQLSTATE raised when the schema refuses a change: an UPDATE, DELETE or
/// TRUNCATE of a history row, a change to a column that must not change, or
/// un-revoking a key. Raised by the triggers in `migrations/`.
pub const FORBIDDEN_CHANGE_SQLSTATE: &str = "GR001";

/// Upper bound on open connections. The request path reads from memory, so
/// the pool serves ledger writes, reservations and admin calls only.
const MAX_CONNECTIONS: u32 = 16;
/// How long to wait for a free connection (or the first connect) before
/// reporting the store as unavailable.
const ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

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
    pub async fn connect(url: &str) -> Result<Self, StoreInitError> {
        // `PgConnectOptions` derives `Debug` and prints the password: never
        // log it or keep it in a struct.
        let options = PgConnectOptions::from_str(url).map_err(|_| StoreInitError::InvalidUrl)?;
        let pool = PgPoolOptions::new()
            .max_connections(MAX_CONNECTIONS)
            .acquire_timeout(ACQUIRE_TIMEOUT)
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
