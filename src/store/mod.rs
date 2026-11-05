//! Postgres, Garmr's only durable store (ADR 0002).
//!
//! Every query is a runtime `sqlx::query`, so building needs no database.
//! Migrations are embedded in the binary and applied at startup.

mod counters;
mod gate;
mod ledger;
mod refresh;
mod rules;
mod snapshot;

use std::{net::IpAddr, str::FromStr, time::Duration};

use sqlx::{
    PgPool,
    migrate::{MigrateError, Migrator},
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};

pub use gate::PgBudgetGate;
pub use ledger::{LedgerSink, LedgerWriter, ledger};
pub use refresh::Refresher;

/// SQLSTATE raised when the schema refuses a change: an UPDATE, DELETE or
/// TRUNCATE of a history row, a change to a column that must not change, or
/// un-revoking a key. Raised by the triggers in `migrations/`.
pub const FORBIDDEN_CHANGE_SQLSTATE: &str = "GR001";

/// How big the pool is, and how long to wait for a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolSettings {
    /// Upper bound on open connections. Authentication reads from memory, so
    /// the pool serves reloads, ledger writes, reservations and admin calls.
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
