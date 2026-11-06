//! Gateway configuration: a TOML file for settings, environment variables
//! (or files they name) for secrets.

use std::{
    fmt,
    io::Read,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use url::Url;

pub use self::providers::{ModelConfig, ProviderConfig};
use crate::{
    provider::{UpstreamAuth, WireFormat},
    toml_error::RedactedParseError,
};

mod providers;

pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub const DATABASE_URL_ENV: &str = "DATABASE_URL";
/// The admin API's bearer token. Required when `[admin]` is set.
pub const ADMIN_TOKEN_ENV: &str = "GARMR_ADMIN_TOKEN";
/// Shortest admin token accepted: 32 bytes, such as `openssl rand -hex 32`.
pub const MIN_ADMIN_TOKEN_BYTES: usize = 32;
const DEFAULT_ADMIN_LISTEN_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 8081);
/// The metrics listener's optional bearer token. Without it, scrapes need
/// no token (as Prometheus expects), so keep the port private.
pub const METRICS_TOKEN_ENV: &str = "GARMR_METRICS_TOKEN";
/// Shortest metrics token accepted, when one is set.
pub const MIN_METRICS_TOKEN_BYTES: usize = 32;
/// 9464 is the port Prometheus exporters conventionally use.
const DEFAULT_METRICS_LISTEN_ADDR: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 9464);
/// Appended to a secret's variable name to name a file holding it instead,
/// as Docker and Kubernetes secrets mount them.
const FILE_SUFFIX: &str = "_FILE";
/// Secrets are short; a bigger file is a mistake (or `/dev/zero`).
const MAX_SECRET_FILE_BYTES: u64 = 64 * 1024;

const DEFAULT_UPSTREAM_BASE_URL: &str = "https://api.anthropic.com";
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
/// Longest silence allowed from upstream. Long, because a non-streaming
/// response from a large model sends nothing until it is fully generated.
const DEFAULT_READ_TIMEOUT_SECS: u64 = 600;

/// Reloads, the ledger and admin calls share the pool and mustn't starve
/// each other. (The change listener has a connection of its own.)
const DATABASE_CONNECTIONS: std::ops::RangeInclusive<u32> = 4..=1000;
const DEFAULT_DATABASE_CONNECTIONS: u32 = 16;
const DATABASE_CONNECT_TIMEOUT_SECS: std::ops::RangeInclusive<u64> = 1..=300;
const DEFAULT_DATABASE_CONNECT_TIMEOUT_SECS: u64 = 5;
/// The timer is the backstop for a missed notice, so it bounds how long a
/// revocation can take while the listener is reconnecting.
/// Server-tool uses assumed when a tool sets no `max_uses`.
const SERVER_TOOL_USES: std::ops::RangeInclusive<u64> = 0..=1000;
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
const REFRESH_INTERVAL_SECS: std::ops::RangeInclusive<u64> = 1..=300;
const DEFAULT_REFRESH_INTERVAL_SECS: u64 = 30;

const KEYS_MOVED: &str = "[[keys]] is no longer read from the gateway config: keys live in \
     the database. Move each entry to the seed file ([database] seed_file; see \
     config/seed.example.toml), giving it a label and naming its org, team and developer";

/// Underlying causes are exposed via `source()`, not repeated in the message,
/// so printing the chain with `{:#}` shows each cause once.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Malformed TOML or an unknown field. Only the line and a message with
    /// quoted values removed are kept: the parser's own error quotes the
    /// source line, which could hold a pasted secret.
    #[error("invalid config file at line {line}: {message}")]
    Parse { line: usize, message: String },
    #[error("environment variable {0} (or {0}_FILE) is missing or empty")]
    MissingEnv(String),
    #[error("cannot read the file named by {var}_FILE ({})", path.display())]
    SecretFile {
        var: String,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid config: {0}")]
    Invalid(String),
}

/// A secret string whose `Debug` output is redacted, so it never lands in logs.
/// Deliberately has no `PartialEq`, `Display` or `Serialize`.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(***)")
    }
}

/// Validated configuration used by the running gateway.
#[derive(Debug, Clone)]
pub struct Config {
    pub listen_addr: SocketAddr,
    /// The `anthropic` provider: `[upstream]`, its `[[providers]]` entry, or
    /// the defaults.
    pub upstream: UpstreamConfig,
    /// Every other `[[providers]]` entry, in file order.
    pub providers: Vec<ProviderConfig>,
    pub database: DatabaseConfig,
    pub budget: BudgetConfig,
    /// The admin API; `None` when the file has no `[admin]` section.
    pub admin: Option<AdminConfig>,
    /// Prometheus metrics; `None` when the file has no `[metrics]` section.
    pub metrics: Option<MetricsConfig>,
}

/// The metrics listener: `GET /metrics`, from memory only.
#[derive(Debug, Clone)]
pub struct MetricsConfig {
    pub listen_addr: SocketAddr,
    /// Adds a `developer` label to requests and spend: one series per
    /// developer, so off by default.
    pub per_developer: bool,
    /// Required as a bearer token when set.
    pub token: Option<Secret>,
}

/// The admin API's own listener and bearer token.
#[derive(Debug, Clone)]
pub struct AdminConfig {
    pub listen_addr: SocketAddr,
    pub token: Secret,
}

/// How budgets are checked. Limits and policies live in the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetConfig {
    /// Web searches or fetches assumed in an estimate for a tool offered
    /// without `max_uses`.
    pub default_server_tool_uses: u64,
}

/// How to reach one provider. `Debug` hides any `user:password` in the URL.
#[derive(Clone)]
pub struct UpstreamConfig {
    pub format: WireFormat,
    /// May hold `user:password`: never log or display it.
    pub base_url: Url,
    pub auth: UpstreamAuth,
    pub connect_timeout: Duration,
    /// Longest silence from upstream, not a total deadline: a stream that keeps
    /// sending may run as long as it needs.
    pub read_timeout: Duration,
}

impl fmt::Debug for UpstreamConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamConfig")
            .field("format", &self.format)
            .field("base_url", &without_userinfo(&self.base_url).as_str())
            .field("auth", &self.auth)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .finish()
    }
}

/// `url` with any user name and password replaced by `***`, for display.
fn without_userinfo(url: &Url) -> Url {
    let mut shown = url.clone();
    if !url.username().is_empty() || url.password().is_some() {
        // Only fails for URLs that can't have userinfo, which this one has.
        let _ = shown.set_username("***");
        let _ = shown.set_password(None);
    }
    shown
}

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
    /// Room for settlements waiting to be written.
    pub settle_queue_entries: usize,
    /// Room for ledger writes waiting for Postgres during an outage, under
    /// the `allow` policy.
    pub outage_buffer_entries: usize,
    /// Applied at startup while the database has no orgs.
    pub seed_file: Option<PathBuf>,
}

// ---- Raw file shape (before validation) ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    server: FileServer,
    /// Kept apart from the defaults, so a `[[providers]]` entry for
    /// `anthropic` can be refused when it is also set.
    upstream: Option<FileUpstream>,
    #[serde(default)]
    providers: Vec<providers::FileProvider>,
    #[serde(default)]
    database: FileDatabase,
    #[serde(default)]
    budget: FileBudget,
    admin: Option<FileAdmin>,
    metrics: Option<FileMetrics>,
    /// Only so an old config gets a helpful error instead of "unknown field".
    keys: Option<toml::Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileServer {
    listen_addr: SocketAddr,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileUpstream {
    base_url: Option<String>,
    connect_timeout_secs: Option<u64>,
    read_timeout_secs: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileAdmin {
    listen_addr: Option<SocketAddr>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileMetrics {
    listen_addr: Option<SocketAddr>,
    per_developer: Option<bool>,
    allow_unauthenticated: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileBudget {
    default_server_tool_uses: Option<u64>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileDatabase {
    max_connections: Option<u32>,
    connect_timeout_secs: Option<u64>,
    refresh_interval_secs: Option<u64>,
    migrate_on_start: Option<bool>,
    reserve_timeout_ms: Option<u64>,
    settle_queue_entries: Option<usize>,
    outage_buffer_entries: Option<usize>,
    seed_file: Option<PathBuf>,
}

impl Config {
    /// Reads the config file at `path` and secrets from the process environment.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let source = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&source, |name| std::env::var(name).ok())
    }

    /// Parses and validates config text. `env` looks up environment variables,
    /// injected so tests don't touch the real process environment. A secret
    /// may instead be in the file that `<NAME>_FILE` names.
    pub fn parse(source: &str, env: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let file: FileConfig = toml::from_str(source).map_err(|error| {
            let RedactedParseError { line, message } = RedactedParseError::new(source, &error);
            ConfigError::Parse { line, message }
        })?;
        if file.keys.is_some() {
            return Err(ConfigError::Invalid(KEYS_MOVED.to_string()));
        }
        let (upstream, providers) = providers::validate(file.upstream, file.providers, &env)?;
        let database_url = secret(&env, DATABASE_URL_ENV)?;
        let admin = file
            .admin
            .map(|admin| validate_admin(admin, file.server.listen_addr, &env))
            .transpose()?;
        let admin_addr = admin.as_ref().map(|admin| admin.listen_addr);
        let metrics = file
            .metrics
            .map(|metrics| validate_metrics(metrics, file.server.listen_addr, admin_addr, &env))
            .transpose()?;

        Ok(Self {
            listen_addr: file.server.listen_addr,
            upstream,
            providers,
            database: validate_database(file.database, database_url)?,
            budget: BudgetConfig {
                default_server_tool_uses: in_range(
                    "budget.default_server_tool_uses",
                    file.budget
                        .default_server_tool_uses
                        .unwrap_or(crate::budget::DEFAULT_SERVER_TOOL_USES),
                    SERVER_TOOL_USES,
                )?,
            },
            admin,
            metrics,
        })
    }
}

fn validate_admin(
    raw: FileAdmin,
    gateway: SocketAddr,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<AdminConfig, ConfigError> {
    let listen_addr = raw.listen_addr.unwrap_or(DEFAULT_ADMIN_LISTEN_ADDR);
    if overlaps(listen_addr, gateway) {
        return Err(ConfigError::Invalid(
            "admin.listen_addr must differ from server.listen_addr".to_string(),
        ));
    }
    let token = secret(env, ADMIN_TOKEN_ENV)?;
    if token.expose().len() < MIN_ADMIN_TOKEN_BYTES {
        return Err(ConfigError::Invalid(format!(
            "{ADMIN_TOKEN_ENV} must be at least {MIN_ADMIN_TOKEN_BYTES} bytes"
        )));
    }
    Ok(AdminConfig { listen_addr, token })
}

fn validate_metrics(
    raw: FileMetrics,
    gateway: SocketAddr,
    admin: Option<SocketAddr>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<MetricsConfig, ConfigError> {
    let listen_addr = raw.listen_addr.unwrap_or(DEFAULT_METRICS_LISTEN_ADDR);
    if overlaps(listen_addr, gateway) || admin.is_some_and(|admin| overlaps(listen_addr, admin)) {
        return Err(ConfigError::Invalid(
            "metrics.listen_addr must differ from server.listen_addr and admin.listen_addr"
                .to_string(),
        ));
    }
    let token = optional_secret(env, METRICS_TOKEN_ENV)?;
    // Spend by team and model, health and snapshot age: reachable from the
    // network only with a token, or by saying so.
    if token.is_none()
        && !listen_addr.ip().is_loopback()
        && !raw.allow_unauthenticated.unwrap_or(false)
    {
        return Err(ConfigError::Invalid(format!(
            "metrics.listen_addr is beyond loopback: set {METRICS_TOKEN_ENV}, or \
             metrics.allow_unauthenticated = true for a private network"
        )));
    }
    if token
        .as_ref()
        .is_some_and(|token| token.expose().len() < MIN_METRICS_TOKEN_BYTES)
    {
        return Err(ConfigError::Invalid(format!(
            "{METRICS_TOKEN_ENV} must be at least {MIN_METRICS_TOKEN_BYTES} bytes"
        )));
    }
    Ok(MetricsConfig {
        listen_addr,
        per_developer: raw.per_developer.unwrap_or(false),
        token,
    })
}

/// Like [`secret`], but `None` when neither `name` nor `<name>_FILE` is set.
fn optional_secret(
    env: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<Option<Secret>, ConfigError> {
    let file_var = format!("{name}{FILE_SUFFIX}");
    if env(name).is_none() && env(&file_var).is_none() {
        return Ok(None);
    }
    secret(env, name).map(Some)
}

/// Whether two listeners would claim the same port: the same port on the
/// same address, or on any address when one of them is unspecified.
fn overlaps(a: SocketAddr, b: SocketAddr) -> bool {
    a.port() == b.port() && (a.ip() == b.ip() || a.ip().is_unspecified() || b.ip().is_unspecified())
}

/// The secret in `name`, or in the file `<name>_FILE` names; never both.
/// Trimmed, because secret mounts often end in a newline.
fn secret(env: &impl Fn(&str) -> Option<String>, name: &str) -> Result<Secret, ConfigError> {
    let file_var = format!("{name}{FILE_SUFFIX}");
    let value = match (env(name), env(&file_var)) {
        (Some(_), Some(_)) => {
            return Err(ConfigError::Invalid(format!(
                "set {name} or {file_var}, not both"
            )));
        }
        (Some(value), None) => value,
        (None, Some(path)) => read_secret_file(name, Path::new(&path))?,
        (None, None) => return Err(ConfigError::MissingEnv(name.to_owned())),
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(ConfigError::MissingEnv(name.to_owned()));
    }
    Ok(Secret(value.to_string()))
}

fn read_secret_file(var: &str, path: &Path) -> Result<String, ConfigError> {
    let failed = |source| ConfigError::SecretFile {
        var: var.to_owned(),
        path: path.to_path_buf(),
        source,
    };
    let file = std::fs::File::open(path).map_err(failed)?;
    // A FIFO or device would block startup or never end.
    if !file.metadata().map_err(failed)?.is_file() {
        return Err(ConfigError::Invalid(format!(
            "{var}{FILE_SUFFIX} must name a regular file"
        )));
    }
    let mut value = String::new();
    file.take(MAX_SECRET_FILE_BYTES + 1)
        .read_to_string(&mut value)
        .map_err(failed)?;
    if value.len() as u64 > MAX_SECRET_FILE_BYTES {
        return Err(ConfigError::Invalid(format!(
            "the file named by {var}{FILE_SUFFIX} is over {MAX_SECRET_FILE_BYTES} bytes"
        )));
    }
    Ok(value)
}

/// `[upstream]`: the `anthropic` provider, as it has always been set.
fn validate_upstream(raw: FileUpstream, api_key: Secret) -> Result<UpstreamConfig, ConfigError> {
    let raw_url = raw.base_url.as_deref().unwrap_or(DEFAULT_UPSTREAM_BASE_URL);
    let base_url =
        base_url(raw_url).map_err(|problem| ConfigError::Invalid(format!("upstream.{problem}")))?;
    let (connect_timeout, read_timeout) = timeouts(raw.connect_timeout_secs, raw.read_timeout_secs)
        .map_err(|problem| {
            ConfigError::Invalid(match problem {
                TimeoutProblem::Zero => format!("upstream {problem}"),
                TimeoutProblem::ConnectOverRead => format!("upstream.{problem}"),
            })
        })?;
    Ok(UpstreamConfig {
        format: WireFormat::AnthropicMessages,
        base_url,
        auth: UpstreamAuth::XApiKey(api_key),
        connect_timeout,
        read_timeout,
    })
}

/// Why a base URL is refused. Never holds the URL: it may contain
/// `user:password`.
#[derive(Debug)]
enum BaseUrlProblem {
    Unparsable(url::ParseError),
    Scheme,
}

impl fmt::Display for BaseUrlProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // `ParseError` describes the problem without quoting the input.
            Self::Unparsable(error) => write!(f, "base_url is not a valid URL ({error})"),
            Self::Scheme => f.write_str("base_url must use http or https"),
        }
    }
}

/// An `http` or `https` URL.
fn base_url(raw: &str) -> Result<Url, BaseUrlProblem> {
    let url = Url::parse(raw).map_err(BaseUrlProblem::Unparsable)?;
    if matches!(url.scheme(), "http" | "https") {
        Ok(url)
    } else {
        Err(BaseUrlProblem::Scheme)
    }
}

#[derive(Debug)]
enum TimeoutProblem {
    Zero,
    ConnectOverRead,
}

impl fmt::Display for TimeoutProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Zero => "timeouts must be greater than 0",
            Self::ConnectOverRead => "connect_timeout_secs must not exceed read_timeout_secs",
        })
    }
}

/// The connect and read timeouts, defaulted: both above 0, connect within
/// read.
fn timeouts(
    connect_secs: Option<u64>,
    read_secs: Option<u64>,
) -> Result<(Duration, Duration), TimeoutProblem> {
    let connect_secs = connect_secs.unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS);
    let read_secs = read_secs.unwrap_or(DEFAULT_READ_TIMEOUT_SECS);
    if connect_secs == 0 || read_secs == 0 {
        return Err(TimeoutProblem::Zero);
    }
    if connect_secs > read_secs {
        return Err(TimeoutProblem::ConnectOverRead);
    }
    Ok((
        Duration::from_secs(connect_secs),
        Duration::from_secs(read_secs),
    ))
}

fn validate_database(raw: FileDatabase, url: Secret) -> Result<DatabaseConfig, ConfigError> {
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
    })
}

fn in_range<T: PartialOrd + fmt::Display>(
    field: &str,
    value: T,
    range: std::ops::RangeInclusive<T>,
) -> Result<T, ConfigError> {
    if range.contains(&value) {
        Ok(value)
    } else {
        Err(ConfigError::Invalid(format!(
            "{field} must be from {} to {}",
            range.start(),
            range.end()
        )))
    }
}

#[cfg(test)]
#[path = "config_tests.rs"]
mod tests;
