//! Gateway configuration: a TOML file for settings, environment variables
//! (or files they name) for secrets.

use std::{
    collections::HashMap,
    fmt,
    io::Read,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use url::Url;

use self::database::{FileDatabase, validate_database};
#[cfg(feature = "mcp")]
pub use self::mcp_servers::McpServerConfig;
pub use self::{
    database::{DatabaseConfig, DecisionStorage},
    extensions::{
        Capabilities, ClientTls, DataClassification, ExtensionConfig, ExtensionSlot, OnFailure,
    },
    providers::{ModelConfig, ProviderConfig},
};
use crate::{
    alias::{Deprecation, PER_MEMBER, Rename, Spellings, UPSTREAM_TABLE},
    provider::{UpstreamAuth, WireFormat},
    toml_error::RedactedParseError,
};

mod aliases;
mod database;
mod database_tls;
pub mod extensions;
pub use aliases::{AliasConfig, AliasTarget, MAX_ALIAS_TARGETS};
pub(crate) use database::MIN_TWO_ZONE_RESYNC_INTERVAL_MS;
#[cfg(feature = "mcp")]
mod mcp_servers;
mod providers;

/// Names the config file.
pub const CONFIG_PATH_ENV: &str = "GARMR_CONFIG";
/// The old name for [`CONFIG_PATH_ENV`], still read, with a warning.
pub const DEPRECATED_CONFIG_PATH_ENV: &str = "GATEWAY_CONFIG";
/// Read when neither variable is set, if it exists; otherwise there is no
/// file and every setting has its default.
pub const DEFAULT_CONFIG_PATH: &str = "config/gateway.toml";
/// Replaces `server.listen_addr`: how the image binds every interface
/// without a config file.
pub const LISTEN_ADDR_ENV: &str = "GARMR_LISTEN_ADDR";
/// The listen port, as container platforms set it. It replaces only the
/// port of the address, so alone it stays on loopback.
pub const PORT_ENV: &str = "PORT";
/// `1` allows ephemeral mode (in memory) with a config file, which
/// otherwise needs a database: a deployment that lost its `DATABASE_URL`
/// must not quietly start in memory. Without a file, ephemeral needs no
/// opt-in.
pub const ALLOW_EPHEMERAL_ENV: &str = "GARMR_ALLOW_EPHEMERAL";
const DEFAULT_LISTEN_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 8080);

pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
/// Set: durable mode (Postgres). Unset, with no `[database]`: ephemeral.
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

/// Server-tool uses assumed when a tool sets no `max_uses`.
const SERVER_TOOL_USES: std::ops::RangeInclusive<u64> = 0..=1000;

const KEYS_MOVED: &str = "[[keys]] is no longer read from the gateway config: keys live in \
     the database. Move each entry to the seed file ([database] seed_file; see \
     config/seed.example.toml), giving it a label and naming its org, team and member";

#[cfg(not(feature = "mcp"))]
const MCP_SERVERS_DISABLED: &str = "[[mcp_servers]] requires the `mcp` Cargo feature, which is \
     not enabled in this build. Rebuild with `--features mcp` or remove the [[mcp_servers]] \
     entries to start";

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
    /// The `anthropic` provider: its `[[providers]]` entry, `[upstream]`
    /// (deprecated), or the defaults when only `ANTHROPIC_API_KEY` is set;
    /// `None` without any of them.
    pub upstream: Option<UpstreamConfig>,
    /// Every other `[[providers]]` entry, in file order.
    pub providers: Vec<ProviderConfig>,
    /// `[aliases]`: names clients send on `/v1/chat/completions`, each
    /// tried at its targets in order, sorted by name.
    pub aliases: Vec<AliasConfig>,
    /// `[[extensions]]`: callouts, in file order (the order they run in
    /// within their slot).
    pub extensions: Vec<ExtensionConfig>,
    /// Declared remote MCP servers (`[[mcp_servers]]`), in file order.
    #[cfg(feature = "mcp")]
    pub mcp_servers: Vec<McpServerConfig>,
    pub store: StoreConfig,
    pub budget: BudgetConfig,
    /// The admin API; `None` when the file has no `[admin]` section.
    pub admin: Option<AdminConfig>,
    /// Prometheus metrics; `None` when the file has no `[metrics]` section.
    pub metrics: Option<MetricsConfig>,
    /// `server.single_port`: the admin API and metrics are served on the
    /// gateway's listener (their `listen_addr` is then the gateway's), each
    /// behind its own token. Off by default.
    pub single_port: bool,
    /// `server.header_read_timeout_ms` and `server.max_connections`: every
    /// listener's (gateway, admin, metrics) accept loop limits.
    pub listener_limits: crate::accept::Limits,
    /// `server.body_deadline_ms`: how long the gateway's routes may take to
    /// receive a request's whole body, from its headers.
    pub body_deadline: Duration,
    /// Old names the file used, each once, in first-use order: the caller
    /// shows them (`Config` itself logs nothing). See [`crate::alias`].
    pub deprecations: Vec<Deprecation>,
}

/// Where keys, budgets and spend live, chosen by whether `DATABASE_URL` is
/// set.
#[derive(Debug, Clone)]
pub enum StoreConfig {
    /// In memory, lost on restart; one instance, no admin API.
    Ephemeral,
    /// Postgres: every feature.
    Durable(DatabaseConfig),
}

impl Config {
    /// The database settings, in durable mode.
    #[must_use]
    pub fn database(&self) -> Option<&DatabaseConfig> {
        match &self.store {
            StoreConfig::Ephemeral => None,
            StoreConfig::Durable(database) => Some(database),
        }
    }

    /// Whether this gateway stores decision records, in durable mode.
    #[must_use]
    pub fn decision_storage(&self) -> Option<DecisionStorage> {
        self.database()
            .map(|database| DecisionStorage::of(database, self.admin.is_some()))
    }
}

/// Which config file to read, from [`CONFIG_PATH_ENV`] (or the deprecated
/// [`DEPRECATED_CONFIG_PATH_ENV`]), else [`DEFAULT_CONFIG_PATH`] if it
/// exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigLocation {
    /// `None`: no file; every setting has its default.
    pub file: Option<PathBuf>,
    /// The deprecated variable was set: worth a warning.
    pub deprecated_variable: bool,
}

impl ConfigLocation {
    /// `exists` says whether the default file is there ([`probe_default_file`]
    /// in `main`), injected so tests don't touch the file system.
    ///
    /// # Errors
    /// A variable set but empty, the two naming different files, or the
    /// default file can't be checked.
    pub fn from_env(
        env: impl Fn(&str) -> Option<String>,
        exists: impl Fn(&Path) -> Result<bool, ConfigError>,
    ) -> Result<Self, ConfigError> {
        let current = env(CONFIG_PATH_ENV);
        let deprecated = env(DEPRECATED_CONFIG_PATH_ENV);
        for (name, value) in [
            (CONFIG_PATH_ENV, &current),
            (DEPRECATED_CONFIG_PATH_ENV, &deprecated),
        ] {
            if value.as_deref().is_some_and(str::is_empty) {
                return Err(ConfigError::Invalid(format!("{name} must not be empty")));
            }
        }
        let deprecated_variable = deprecated.is_some();
        let file = match (current, deprecated) {
            (Some(current), Some(deprecated)) if current != deprecated => {
                return Err(ConfigError::Invalid(format!(
                    "{CONFIG_PATH_ENV} and {DEPRECATED_CONFIG_PATH_ENV} (deprecated) name \
                     different files: set {CONFIG_PATH_ENV} only"
                )));
            }
            (Some(path), _) | (None, Some(path)) => Some(PathBuf::from(path)),
            (None, None) => {
                let default = Path::new(DEFAULT_CONFIG_PATH);
                exists(default)?.then(|| default.to_path_buf())
            }
        };
        Ok(Self {
            file,
            deprecated_variable,
        })
    }
}

/// Whether the default config file is there. Only "not found" means it
/// isn't: any other failure (a permission, a directory in its place) is an
/// error, so an operator's file is never silently skipped.
///
/// # Errors
/// The path exists but isn't a regular file, or can't be checked.
pub fn probe_default_file(path: &Path) -> Result<bool, ConfigError> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(true),
        Ok(_) => Err(ConfigError::Invalid(format!(
            "{} exists but is not a regular file",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(ConfigError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Where the config text came from: a file the operator wrote, or nothing
/// (every setting defaulted).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    File,
    NoFile,
}

/// The metrics listener: `GET /metrics`, from memory only.
#[derive(Debug, Clone)]
pub struct MetricsConfig {
    /// Where it is served: its own address, or the gateway's in single-port
    /// mode.
    pub listen_addr: SocketAddr,
    /// Adds a `member` label to requests and spend: one series per member,
    /// so off by default. (`[metrics] per_member`, or its old spelling
    /// `per_developer`; the field keeps the old name.)
    pub per_developer: bool,
    /// Required as a bearer token when set.
    pub token: Option<Secret>,
}

/// The admin API's own listener and bearer token.
#[derive(Debug, Clone)]
pub struct AdminConfig {
    /// Where it is served: its own address, or the gateway's in single-port
    /// mode.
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
    /// Shared per-provider tokens-per-minute ceiling (milestone 5b slice 1).
    pub tokens_per_minute: Option<u64>,
}

impl fmt::Debug for UpstreamConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamConfig")
            .field("format", &self.format)
            .field("base_url", &without_userinfo(&self.base_url).as_str())
            .field("auth", &self.auth)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .field("tokens_per_minute", &self.tokens_per_minute)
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

// ---- Raw file shape (before validation) ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    server: Option<FileServer>,
    /// Deprecated: the `anthropic` provider's old table. Kept apart from the
    /// defaults, so a `[[providers]]` entry for `anthropic` can be refused
    /// when it is also set, and so the notice can tell it was written.
    upstream: Option<FileUpstream>,
    #[serde(default)]
    providers: Vec<providers::FileProvider>,
    #[serde(default)]
    aliases: std::collections::BTreeMap<String, Vec<String>>,
    /// Kept apart from the defaults, so a `[database]` without
    /// `DATABASE_URL` can be refused.
    database: Option<FileDatabase>,
    #[serde(default)]
    budget: FileBudget,
    admin: Option<FileAdmin>,
    metrics: Option<FileMetrics>,
    /// Only so an old config gets a helpful error instead of "unknown field".
    keys: Option<toml::Value>,
    #[serde(default)]
    extensions: Vec<extensions::FileExtension>,
    /// Only so a build without `--features mcp` gives a pointer to the `mcp`
    /// Cargo feature instead of "unknown field". Never read.
    #[cfg(not(feature = "mcp"))]
    mcp_servers: Option<toml::Value>,
    #[cfg(feature = "mcp")]
    #[serde(default)]
    mcp_servers: Vec<mcp_servers::FileMcpServer>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileServer {
    listen_addr: Option<SocketAddr>,
    single_port: Option<bool>,
    header_read_timeout_ms: Option<u64>,
    max_connections: Option<u64>,
    write_stall_timeout_ms: Option<u64>,
    body_deadline_ms: Option<u64>,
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
    per_member: Option<bool>,
    /// Deprecated spelling of `per_member`.
    per_developer: Option<bool>,
    allow_unauthenticated: Option<bool>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct FileBudget {
    default_server_tool_uses: Option<u64>,
}

impl Config {
    /// Reads the config file at `file` (none: every setting defaulted) and
    /// secrets from the process environment.
    pub fn load(file: Option<&Path>) -> Result<Self, ConfigError> {
        Self::load_from(file, |name| std::env::var(name).ok())
    }

    /// [`Self::load`] with the environment injected.
    pub fn load_from(
        file: Option<&Path>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let Some(path) = file else {
            return Self::parse_from(&zero_config(&env), Origin::NoFile, env);
        };
        let source = std::fs::read_to_string(path).map_err(|source| ConfigError::Io {
            path: path.to_path_buf(),
            source,
        })?;
        Self::parse(&source, env)
    }

    /// Parses and validates the text of a config file. `env` looks up
    /// environment variables, injected so tests don't touch the real
    /// process environment. A secret may instead be in the file that
    /// `<NAME>_FILE` names.
    pub fn parse(source: &str, env: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        Self::parse_from(source, Origin::File, env)
    }

    fn parse_from(
        source: &str,
        origin: Origin,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ConfigError> {
        let file: FileConfig = toml::from_str(source).map_err(|error| {
            let RedactedParseError { line, message } = RedactedParseError::new(source, &error);
            ConfigError::Parse { line, message }
        })?;
        if file.keys.is_some() {
            return Err(ConfigError::Invalid(KEYS_MOVED.to_string()));
        }
        #[cfg(not(feature = "mcp"))]
        if file.mcp_servers.is_some() {
            return Err(ConfigError::Invalid(MCP_SERVERS_DISABLED.to_string()));
        }
        let mut spellings = Spellings::default();
        // Only the table: `ANTHROPIC_API_KEY` alone and an `anthropic`
        // `[[providers]]` entry are the current way, and never warn.
        if file.upstream.is_some() {
            spellings.saw(UPSTREAM_TABLE, true);
        }
        let mut key_owners = HashMap::new();
        let (upstream, providers) =
            providers::validate(file.upstream, file.providers, &env, &mut key_owners)?;
        let aliases = aliases::validate(file.aliases, &providers)?;
        let extensions = extensions::validate(file.extensions, &mut key_owners, &env)?;
        #[cfg(feature = "mcp")]
        let mcp_servers = {
            let mut provider_slugs: std::collections::HashSet<&str> = providers
                .iter()
                .map(|provider| provider.slug.as_str())
                .collect();
            if upstream.is_some() {
                provider_slugs.insert(crate::provider::ANTHROPIC);
            }
            mcp_servers::validate(file.mcp_servers, &provider_slugs, &mut key_owners, &env)?
        };
        let single_port = file
            .server
            .as_ref()
            .is_some_and(|server| server.single_port.unwrap_or(false));
        let (listener_limits, body_deadline) = server_limits(file.server.as_ref())?;
        let listen_addr = listen_addr(file.server.and_then(|server| server.listen_addr), &env)?;
        let store = validate_store(file.database, origin, &env)?;
        if file.admin.is_some() && matches!(store, StoreConfig::Ephemeral) {
            return Err(ConfigError::Invalid(format!(
                "[admin] needs a database: set {DATABASE_URL_ENV}, or remove [admin] to run \
                 ephemeral (in memory)"
            )));
        }
        let admin = file
            .admin
            .map(|admin| validate_admin(admin, listen_addr, single_port, &env))
            .transpose()?;
        let admin_addr = admin.as_ref().map(|admin| admin.listen_addr);
        let metrics = file
            .metrics
            .map(|metrics| {
                validate_metrics(
                    metrics,
                    listen_addr,
                    admin_addr,
                    single_port,
                    &mut spellings,
                    &env,
                )
            })
            .transpose()?;
        let budget = BudgetConfig {
            default_server_tool_uses: in_range(
                "budget.default_server_tool_uses",
                file.budget
                    .default_server_tool_uses
                    .unwrap_or(crate::budget::DEFAULT_SERVER_TOOL_USES),
                SERVER_TOOL_USES,
            )?,
        };
        let deprecations = spellings.finish().map_err(refuse_both)?;

        Ok(Self {
            listen_addr,
            upstream,
            providers,
            aliases,
            extensions,
            #[cfg(feature = "mcp")]
            mcp_servers,
            store,
            budget,
            admin,
            metrics,
            single_port,
            listener_limits,
            body_deadline,
            deprecations,
        })
    }
}

/// The refusal for a document that spells one name both ways: the rename's
/// own static text, never a value from the file.
fn refuse_both(rename: Rename) -> ConfigError {
    ConfigError::Invalid(rename.both.to_owned())
}

/// The OpenAI provider zero-config adds when its key (or the key's file)
/// is set and not empty: the built-in catalog prices it. Anthropic needs
/// nothing here: its key alone configures it, with or without a file, as
/// it always has.
const ZERO_CONFIG_OPENAI: &str = r#"
[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
catalog = "openai"
"#;
const ZERO_CONFIG_OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";

/// The config used without a file: every setting defaulted, plus the
/// OpenAI provider if its key is set. A file never gains OpenAI this way:
/// it lists its providers.
fn zero_config(env: &impl Fn(&str) -> Option<String>) -> String {
    let env = without_empty(env);
    let file_var = format!("{ZERO_CONFIG_OPENAI_KEY_ENV}{FILE_SUFFIX}");
    if env(ZERO_CONFIG_OPENAI_KEY_ENV).is_some() || env(&file_var).is_some() {
        ZERO_CONFIG_OPENAI.to_string()
    } else {
        String::new()
    }
}

/// `env` with empty values treated as unset, for optional provider keys:
/// compose files and platforms often pass `KEY=` for "not set". Never for
/// `DATABASE_URL`, where an empty value must not mean "run in memory".
fn without_empty(env: &impl Fn(&str) -> Option<String>) -> impl Fn(&str) -> Option<String> + '_ {
    move |name| env(name).filter(|value| !value.trim().is_empty())
}

/// [`LISTEN_ADDR_ENV`], else `server.listen_addr`, else loopback 8080, with
/// [`PORT_ENV`] replacing the port: `PORT` never widens the bind. Values are
/// never echoed.
fn listen_addr(
    configured: Option<SocketAddr>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<SocketAddr, ConfigError> {
    let from_env = env(LISTEN_ADDR_ENV)
        .map(|raw| {
            raw.parse::<SocketAddr>().map_err(|_| {
                ConfigError::Invalid(format!(
                    "{LISTEN_ADDR_ENV} must be an IP address and port, such as 0.0.0.0:8080"
                ))
            })
        })
        .transpose()?;
    let addr = from_env.or(configured).unwrap_or(DEFAULT_LISTEN_ADDR);
    let Some(raw) = env(PORT_ENV) else {
        return Ok(addr);
    };
    let port = raw
        .parse::<u16>()
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| {
            ConfigError::Invalid(format!("{PORT_ENV} must be a port number from 1 to 65535"))
        })?;
    Ok(SocketAddr::new(addr.ip(), port))
}

/// Durable when `DATABASE_URL` (or its file) is set. Otherwise ephemeral,
/// but only when nothing suggests a database was meant: `[database]` alone
/// is most likely a forgotten URL, and a config file needs
/// [`ALLOW_EPHEMERAL_ENV`], so a deployment that lost its URL never quietly
/// starts in memory and loses its spend.
fn validate_store(
    raw: Option<FileDatabase>,
    origin: Origin,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<StoreConfig, ConfigError> {
    match (optional_secret(env, DATABASE_URL_ENV)?, raw) {
        (Some(url), raw) => Ok(StoreConfig::Durable(validate_database(
            raw.unwrap_or_default(),
            url,
        )?)),
        (None, Some(_)) => Err(ConfigError::Invalid(format!(
            "[database] is set but {DATABASE_URL_ENV} is not: set it to keep spend in \
             Postgres, or remove [database] to run ephemeral (in memory)"
        ))),
        (None, None) if origin == Origin::NoFile || ephemeral_allowed(env)? => {
            Ok(StoreConfig::Ephemeral)
        }
        (None, None) => Err(ConfigError::Invalid(format!(
            "{DATABASE_URL_ENV} is not set: set it to keep spend in Postgres, or set \
             {ALLOW_EPHEMERAL_ENV}=1 to run this config in memory (spend is lost on restart)"
        ))),
    }
}

/// Whether [`ALLOW_EPHEMERAL_ENV`] is `1`. Any other value is refused, so
/// `0` or `false` can't be mistaken for an opt-in.
fn ephemeral_allowed(env: &impl Fn(&str) -> Option<String>) -> Result<bool, ConfigError> {
    match env(ALLOW_EPHEMERAL_ENV).as_deref() {
        None => Ok(false),
        Some("1") => Ok(true),
        Some(_) => Err(ConfigError::Invalid(format!(
            "{ALLOW_EPHEMERAL_ENV} must be 1 when set"
        ))),
    }
}

/// Where a section with its own listener is served: the gateway's address
/// in single-port mode, which then refuses one of its own; else its own
/// `listen_addr`, or `default`.
fn served_at(
    section: &str,
    what: &str,
    own: Option<SocketAddr>,
    default: SocketAddr,
    gateway: SocketAddr,
    single_port: bool,
) -> Result<SocketAddr, ConfigError> {
    match (single_port, own) {
        (true, Some(_)) => Err(ConfigError::Invalid(format!(
            "{section}.listen_addr can't be set with server.single_port = true: {what} served on \
             the gateway's listener (remove one of them)"
        ))),
        (true, None) => Ok(gateway),
        (false, own) => Ok(own.unwrap_or(default)),
    }
}

fn validate_admin(
    raw: FileAdmin,
    gateway: SocketAddr,
    single_port: bool,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<AdminConfig, ConfigError> {
    let listen_addr = served_at(
        "admin",
        "the admin API is",
        raw.listen_addr,
        DEFAULT_ADMIN_LISTEN_ADDR,
        gateway,
        single_port,
    )?;
    if !single_port && overlaps(listen_addr, gateway) {
        return Err(ConfigError::Invalid(
            "admin.listen_addr must differ from server.listen_addr".to_string(),
        ));
    }
    let token = secret(env, ADMIN_TOKEN_ENV)?;
    validate_bearer_token(ADMIN_TOKEN_ENV, &token, MIN_ADMIN_TOKEN_BYTES)?;
    Ok(AdminConfig { listen_addr, token })
}

fn validate_metrics(
    raw: FileMetrics,
    gateway: SocketAddr,
    admin: Option<SocketAddr>,
    single_port: bool,
    spellings: &mut Spellings,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<MetricsConfig, ConfigError> {
    let listen_addr = served_at(
        "metrics",
        "metrics are",
        raw.listen_addr,
        DEFAULT_METRICS_LISTEN_ADDR,
        gateway,
        single_port,
    )?;
    if !single_port
        && (overlaps(listen_addr, gateway)
            || admin.is_some_and(|admin| overlaps(listen_addr, admin)))
    {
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
    if let Some(token) = &token {
        validate_bearer_token(METRICS_TOKEN_ENV, token, MIN_METRICS_TOKEN_BYTES)?;
    }
    Ok(MetricsConfig {
        listen_addr,
        per_developer: spellings
            .pick(PER_MEMBER, raw.per_member, raw.per_developer)
            .map_err(refuse_both)?
            .unwrap_or(false),
        token,
    })
}

/// Validates a bearer token carried in an `Authorization: Bearer …` header:
/// at least `min_bytes` long and printable ASCII only (no control bytes,
/// line breaks, or non-ASCII characters), matching what
/// `http::HeaderValue::to_str` accepts after `Bearer `.
fn validate_bearer_token(var: &str, token: &Secret, min_bytes: usize) -> Result<(), ConfigError> {
    let raw = token.expose();
    if raw.len() < min_bytes {
        return Err(ConfigError::Invalid(format!(
            "{var} must be at least {min_bytes} bytes"
        )));
    }
    if !raw.bytes().all(|b| matches!(b, 0x20..=0x7E)) {
        return Err(ConfigError::Invalid(format!(
            "{var} must contain only printable ASCII characters (no control bytes, line breaks, \
             or non-ASCII characters)"
        )));
    }
    Ok(())
}

/// The secret in `name` or the file `<name>_FILE` names, if either is set,
/// with the rules every Garmr secret follows (never both, trimmed, never
/// empty). For secrets read outside [`Config`], such as the ephemeral dev
/// key.
///
/// # Errors
/// Both are set, the value is empty, or the file can't be read. The
/// message never holds the value.
pub fn read_optional_secret(
    env: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<Option<Secret>, ConfigError> {
    optional_secret(env, name)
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
pub(crate) use providers::check_env_var_name;

pub(crate) fn read_env_secret(
    env: &impl Fn(&str) -> Option<String>,
    name: &str,
) -> Result<Secret, ConfigError> {
    secret(env, name)
}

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
        tokens_per_minute: None,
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

/// `server.header_read_timeout_ms`'s range: at least a second, so a slow
/// link still sends its headers; at most five minutes.
const HEADER_READ_TIMEOUT_MS: std::ops::RangeInclusive<u64> = 1_000..=300_000;
/// `server.max_connections`'s range, per listener.
const MAX_CONNECTIONS: std::ops::RangeInclusive<u64> = 1..=65_536;
/// `server.write_stall_timeout_ms`'s range: a second to five minutes.
const WRITE_STALL_TIMEOUT_MS: std::ops::RangeInclusive<u64> = 1_000..=300_000;
/// `server.body_deadline_ms`'s range: a second to an hour.
const BODY_DEADLINE_MS: std::ops::RangeInclusive<u64> = 1_000..=3_600_000;

/// The accept loop's limits and the gateway's body deadline, from
/// `[server]`, each defaulting to [`crate::accept`]'s.
fn server_limits(
    server: Option<&FileServer>,
) -> Result<(crate::accept::Limits, Duration), ConfigError> {
    let defaults = crate::accept::Limits::default();
    let millis = |duration: Duration| u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
    let header_read_timeout = in_range(
        "server.header_read_timeout_ms",
        server
            .and_then(|server| server.header_read_timeout_ms)
            .unwrap_or_else(|| millis(defaults.header_read_timeout)),
        HEADER_READ_TIMEOUT_MS,
    )?;
    let max_connections = in_range(
        "server.max_connections",
        server
            .and_then(|server| server.max_connections)
            .unwrap_or(defaults.max_connections as u64),
        MAX_CONNECTIONS,
    )?;
    let write_stall_timeout = in_range(
        "server.write_stall_timeout_ms",
        server
            .and_then(|server| server.write_stall_timeout_ms)
            .unwrap_or_else(|| millis(defaults.write_stall_timeout)),
        WRITE_STALL_TIMEOUT_MS,
    )?;
    let body_deadline = in_range(
        "server.body_deadline_ms",
        server
            .and_then(|server| server.body_deadline_ms)
            .unwrap_or_else(|| millis(crate::accept::BODY_DEADLINE)),
        BODY_DEADLINE_MS,
    )?;
    let limits = crate::accept::Limits {
        header_read_timeout: Duration::from_millis(header_read_timeout),
        // In range, so it fits any usize Garmr builds for.
        max_connections: usize::try_from(max_connections).unwrap_or(usize::MAX),
        write_stall_timeout: Duration::from_millis(write_stall_timeout),
        ..defaults
    };
    Ok((limits, Duration::from_millis(body_deadline)))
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

#[cfg(test)]
#[path = "config/mode_tests.rs"]
mod mode_tests;

#[cfg(test)]
#[path = "config/single_port_tests.rs"]
mod single_port_tests;

#[cfg(test)]
#[path = "config/database_tests.rs"]
mod database_tests;
