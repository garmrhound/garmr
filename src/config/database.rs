//! `[database]`: Postgres, the control plane and the ledger, as validated
//! settings. The database URL itself is a secret and comes from the
//! environment; [`database_tls`] judges it once, here.

use std::{path::PathBuf, time::Duration};

use serde::Deserialize;

use super::{ConfigError, Secret, database_tls, in_range};

/// Reloads, the ledger and admin calls share the pool and mustn't starve
/// each other. (The change listener has a connection of its own.)
const DATABASE_CONNECTIONS: std::ops::RangeInclusive<u32> = 4..=1000;
const DEFAULT_DATABASE_CONNECTIONS: u32 = 16;
const DATABASE_CONNECT_TIMEOUT_SECS: std::ops::RangeInclusive<u64> = 1..=300;
const DEFAULT_DATABASE_CONNECT_TIMEOUT_SECS: u64 = 5;
/// Settlements waiting to be written. Admission keeps room for every
/// request in flight and answers 503 past three quarters, so while Postgres
/// is up the queue never fills.
const SETTLE_QUEUE_ENTRIES: std::ops::RangeInclusive<usize> = 64..=1_000_000;
/// Room for the settlements of ~12,000 requests in flight (three quarters):
/// replies stream for 10–60 s, so a few hundred requests a second keep
/// thousands open. About 1 KB each.
const DEFAULT_SETTLE_QUEUE_ENTRIES: usize = 16_384;
const OUTAGE_BUFFER_ENTRIES: std::ops::RangeInclusive<usize> = 2..=200_000;
const DEFAULT_OUTAGE_BUFFER_ENTRIES: usize = 50_000;
/// How long a budget check may take before the store counts as down.
const RESERVE_TIMEOUT_MS: std::ops::RangeInclusive<u64> = 10..=10_000;
const DEFAULT_RESERVE_TIMEOUT_MS: u64 = 250;
/// How often each gateway rereads every gateway's spend (milestone 5a).
const SPEND_RESYNC_INTERVAL_MS: std::ops::RangeInclusive<u64> = 100..=60_000;
const DEFAULT_SPEND_RESYNC_INTERVAL_MS: u64 = 1_000;
/// The shortest resync interval `two_zone_strict` takes. A resync's
/// statements may run 1 s (`store::resync`'s floor), and the far zone's
/// deadlines count the heartbeat's statement as one interval: below this,
/// a slow Postgres could let a heartbeat lapse while far-zone holds are open.
/// `store::resync` checks that the two stay equal.
pub const MIN_TWO_ZONE_RESYNC_INTERVAL_MS: u64 = 1_000;
/// The timer is the backstop for a missed notice, so it bounds how long a
/// revocation can take while the listener is reconnecting.
const REFRESH_INTERVAL_SECS: std::ops::RangeInclusive<u64> = 1..=300;
const DEFAULT_REFRESH_INTERVAL_SECS: u64 = 30;
/// How long each request's decision records are kept for the admin
/// lookup (5a slice 5): best-effort rows, deleted after this many days.
/// 0 stores none, and is the default: with the store on, slice 5's bench
/// missed the relative latency bar in durable mode (decided 2026-12-10,
/// the 5a plan's "The store is opt-in").
const DECISION_RETENTION_DAYS: std::ops::RangeInclusive<u32> = 0..=90;
const DEFAULT_DECISION_RETENTION_DAYS: u32 = 0;

/// Postgres: the control plane and the ledger.
#[derive(Debug, Clone)]
pub struct DatabaseConfig {
    /// Holds the database password: never log or display it.
    pub url: Secret,
    pub max_connections: u32,
    /// How long to wait for a connection before giving up.
    pub connect_timeout: Duration,
    /// How often the control snapshot is reloaded even without a change
    /// notice, to catch any notice lost while the listener was reconnecting.
    pub refresh_interval: Duration,
    pub migrate_on_start: bool,
    /// The longest a request's budget check (strict reservation or loose
    /// read) may take; past it, the store counts as unavailable.
    pub reserve_timeout: Duration,
    /// How often the spend resync rereads every gateway's spend from
    /// Postgres; the soft cap admits from memory while the last resync is
    /// younger than three of these.
    pub spend_resync_interval: Duration,
    /// `[database] two_zone_strict`: the hard cap admits from memory within
    /// this gateway's budget claims while far from a cap (ADR 0007 Decision
    /// 3), and asks Postgres per request near one. Off by default: turn it
    /// on only once every gateway on the database runs a version that
    /// counts claims, since an older one admits near a cap without them.
    pub two_zone_strict: bool,
    /// Room for settlements waiting to be written.
    pub settle_queue_entries: usize,
    /// Room for ledger writes waiting for Postgres during an outage, under
    /// the `allow` policy.
    pub outage_buffer_entries: usize,
    /// Applied at startup while the database has no orgs.
    pub seed_file: Option<PathBuf>,
    /// `[database] decision_retention_days`: how many days each request's
    /// decision records are kept for `GET /admin/v1/requests/{id}`. 0, the
    /// default, stores no new records and deletes none
    /// (`store::decisions`); see [`DecisionStorage`].
    pub decision_retention_days: u32,
    /// `[database] allow_insecure_tls`: the URL may reach a non-local
    /// server without `sslmode=verify-full`.
    pub allow_insecure_tls: bool,
    /// What [`database_tls`] made of the URL at load; read through
    /// [`Self::is_cleartext_remote`], so the URL is parsed once.
    cleartext_remote: bool,
}

impl DatabaseConfig {
    /// Whether the URL reaches a non-local server without verified TLS:
    /// only possible with [`Self::allow_insecure_tls`], and worth a warning.
    #[must_use]
    pub fn is_cleartext_remote(&self) -> bool {
        self.cleartext_remote
    }
}

/// Whether a durable gateway stores each request's decision records for
/// `GET /admin/v1/requests/{id}`: the one rule `main` builds the store by
/// and `garmr check` and the startup banner report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionStorage {
    /// Stored, and kept this many days.
    On { days: u32 },
    /// `decision_retention_days = 0`, the default.
    Off,
    /// A retention is set, but there is no `[admin]` to read the records.
    NoAdmin,
}

impl DecisionStorage {
    /// The rule: stored only with the admin API on and a retention above 0.
    #[must_use]
    pub fn of(database: &DatabaseConfig, admin: bool) -> Self {
        match (database.decision_retention_days, admin) {
            (0, _) => Self::Off,
            (_, false) => Self::NoAdmin,
            (days, true) => Self::On { days },
        }
    }

    #[must_use]
    pub fn is_on(self) -> bool {
        matches!(self, Self::On { .. })
    }

    /// One line for `garmr check` and the banner.
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::On { days } => format!(
                "decision storage on: each request's decisions kept {days} days for \
                 GET /admin/v1/requests/{{id}}"
            ),
            Self::Off => "decision storage off (decision_retention_days = 0, the default): \
                          GET /admin/v1/requests/{id} finds no records; set it above 0 to \
                          turn storage on"
                .to_owned(),
            Self::NoAdmin => "decision storage off: decision_retention_days is set but there \
                              is no [admin] to read the records"
                .to_owned(),
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(super) struct FileDatabase {
    max_connections: Option<u32>,
    connect_timeout_secs: Option<u64>,
    refresh_interval_secs: Option<u64>,
    migrate_on_start: Option<bool>,
    reserve_timeout_ms: Option<u64>,
    spend_resync_interval_ms: Option<u64>,
    two_zone_strict: Option<bool>,
    settle_queue_entries: Option<usize>,
    outage_buffer_entries: Option<usize>,
    seed_file: Option<PathBuf>,
    decision_retention_days: Option<u32>,
    allow_insecure_tls: Option<bool>,
}

pub(super) fn validate_database(
    raw: FileDatabase,
    url: Secret,
) -> Result<DatabaseConfig, ConfigError> {
    let max_connections = in_range(
        "database.max_connections",
        raw.max_connections.unwrap_or(DEFAULT_DATABASE_CONNECTIONS),
        DATABASE_CONNECTIONS,
    )?;
    let connect_secs = in_range(
        "database.connect_timeout_secs",
        raw.connect_timeout_secs
            .unwrap_or(DEFAULT_DATABASE_CONNECT_TIMEOUT_SECS),
        DATABASE_CONNECT_TIMEOUT_SECS,
    )?;
    let refresh_secs = in_range(
        "database.refresh_interval_secs",
        raw.refresh_interval_secs
            .unwrap_or(DEFAULT_REFRESH_INTERVAL_SECS),
        REFRESH_INTERVAL_SECS,
    )?;
    if raw
        .seed_file
        .as_ref()
        .is_some_and(|path| path.as_os_str().is_empty())
    {
        return Err(ConfigError::Invalid(
            "database.seed_file must not be empty".to_string(),
        ));
    }
    let spend_resync_ms = in_range(
        "database.spend_resync_interval_ms",
        raw.spend_resync_interval_ms
            .unwrap_or(DEFAULT_SPEND_RESYNC_INTERVAL_MS),
        SPEND_RESYNC_INTERVAL_MS,
    )?;
    let two_zone_strict = raw.two_zone_strict.unwrap_or(false);
    if two_zone_strict && spend_resync_ms < MIN_TWO_ZONE_RESYNC_INTERVAL_MS {
        return Err(ConfigError::Invalid(format!(
            "database.spend_resync_interval_ms must be at least \
             {MIN_TWO_ZONE_RESYNC_INTERVAL_MS} with two_zone_strict"
        )));
    }
    let allow_insecure_tls = raw.allow_insecure_tls.unwrap_or(false);
    let cleartext_remote = database_tls::check(url.expose(), allow_insecure_tls)?;
    Ok(DatabaseConfig {
        url,
        max_connections,
        connect_timeout: Duration::from_secs(connect_secs),
        refresh_interval: Duration::from_secs(refresh_secs),
        migrate_on_start: raw.migrate_on_start.unwrap_or(true),
        reserve_timeout: Duration::from_millis(in_range(
            "database.reserve_timeout_ms",
            raw.reserve_timeout_ms.unwrap_or(DEFAULT_RESERVE_TIMEOUT_MS),
            RESERVE_TIMEOUT_MS,
        )?),
        spend_resync_interval: Duration::from_millis(spend_resync_ms),
        two_zone_strict,
        settle_queue_entries: in_range(
            "database.settle_queue_entries",
            raw.settle_queue_entries
                .unwrap_or(DEFAULT_SETTLE_QUEUE_ENTRIES),
            SETTLE_QUEUE_ENTRIES,
        )?,
        outage_buffer_entries: in_range(
            "database.outage_buffer_entries",
            raw.outage_buffer_entries
                .unwrap_or(DEFAULT_OUTAGE_BUFFER_ENTRIES),
            OUTAGE_BUFFER_ENTRIES,
        )?,
        seed_file: raw.seed_file,
        decision_retention_days: in_range(
            "database.decision_retention_days",
            raw.decision_retention_days
                .unwrap_or(DEFAULT_DECISION_RETENTION_DAYS),
            DECISION_RETENTION_DAYS,
        )?,
        allow_insecure_tls,
        cleartext_remote,
    })
}
