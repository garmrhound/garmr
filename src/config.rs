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

use crate::toml_error::RedactedParseError;

pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
pub const DATABASE_URL_ENV: &str = "DATABASE_URL";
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
/// Settlements waiting to be written; past it, the newest are dropped
/// (and logged): a strict hold stays at its estimate.
const SETTLE_QUEUE_ENTRIES: std::ops::RangeInclusive<usize> = 64..=1_000_000;
const DEFAULT_SETTLE_QUEUE_ENTRIES: usize = 4096;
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
    MissingEnv(&'static str),
    #[error("cannot read the file named by {var}_FILE ({})", path.display())]
    SecretFile {
        var: &'static str,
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
    pub upstream: UpstreamConfig,
    pub database: DatabaseConfig,
    pub budget: BudgetConfig,
}

/// How budgets are checked. Limits and policies live in the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetConfig {
    /// Web searches or fetches assumed in an estimate for a tool offered
    /// without `max_uses`.
    pub default_server_tool_uses: u64,
}

#[derive(Debug, Clone)]
pub struct UpstreamConfig {
    pub base_url: Url,
    pub api_key: Secret,
    pub connect_timeout: Duration,
    /// Longest silence from upstream, not a total deadline: a stream that keeps
    /// sending may run as long as it needs.
    pub read_timeout: Duration,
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
    #[serde(default)]
    upstream: FileUpstream,
    #[serde(default)]
    database: FileDatabase,
    #[serde(default)]
    budget: FileBudget,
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
        let api_key = secret(&env, ANTHROPIC_API_KEY_ENV)?;
        let database_url = secret(&env, DATABASE_URL_ENV)?;

        Ok(Self {
            listen_addr: file.server.listen_addr,
            upstream: validate_upstream(file.upstream, api_key)?,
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
        })
    }
}

/// The secret in `name`, or in the file `<name>_FILE` names; never both.
/// Trimmed, because secret mounts often end in a newline.
fn secret(
    env: &impl Fn(&str) -> Option<String>,
    name: &'static str,
) -> Result<Secret, ConfigError> {
    let file_var = format!("{name}{FILE_SUFFIX}");
    let value = match (env(name), env(&file_var)) {
        (Some(_), Some(_)) => {
            return Err(ConfigError::Invalid(format!(
                "set {name} or {file_var}, not both"
            )));
        }
        (Some(value), None) => value,
        (None, Some(path)) => read_secret_file(name, Path::new(&path))?,
        (None, None) => return Err(ConfigError::MissingEnv(name)),
    };
    let value = value.trim();
    if value.is_empty() {
        return Err(ConfigError::MissingEnv(name));
    }
    Ok(Secret(value.to_string()))
}

fn read_secret_file(var: &'static str, path: &Path) -> Result<String, ConfigError> {
    let failed = |source| ConfigError::SecretFile {
        var,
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

fn validate_upstream(raw: FileUpstream, api_key: Secret) -> Result<UpstreamConfig, ConfigError> {
    // Error messages never echo the URL: it may contain user:password.
    let raw_url = raw.base_url.as_deref().unwrap_or(DEFAULT_UPSTREAM_BASE_URL);
    let base_url = Url::parse(raw_url)
        .map_err(|e| ConfigError::Invalid(format!("upstream.base_url is not a valid URL ({e})")))?;
    if !matches!(base_url.scheme(), "http" | "https") {
        return Err(ConfigError::Invalid(
            "upstream.base_url must use http or https".to_string(),
        ));
    }

    let connect_secs = raw
        .connect_timeout_secs
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS);
    let read_secs = raw.read_timeout_secs.unwrap_or(DEFAULT_READ_TIMEOUT_SECS);
    if connect_secs == 0 || read_secs == 0 {
        return Err(ConfigError::Invalid(
            "upstream timeouts must be greater than 0".to_string(),
        ));
    }
    if connect_secs > read_secs {
        return Err(ConfigError::Invalid(
            "upstream.connect_timeout_secs must not exceed read_timeout_secs".to_string(),
        ));
    }

    Ok(UpstreamConfig {
        base_url,
        api_key,
        connect_timeout: Duration::from_secs(connect_secs),
        read_timeout: Duration::from_secs(read_secs),
    })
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
mod tests {
    use super::*;

    const DB_URL: &str = "postgres://garmr:pw@db.internal/garmr";

    /// Both required secrets, set directly.
    fn env_with_secrets(name: &str) -> Option<String> {
        match name {
            ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
            DATABASE_URL_ENV => Some(DB_URL.to_string()),
            _ => None,
        }
    }

    fn config_toml(extra: &str) -> String {
        format!("[server]\nlisten_addr = \"127.0.0.1:8080\"\n{extra}")
    }

    fn assert_invalid(source: &str) -> String {
        let result = Config::parse(source, env_with_secrets);
        match result {
            Err(error @ ConfigError::Invalid(_)) => error.to_string(),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    /// A file in the scratch directory for this test, removed on drop.
    struct TempFile(PathBuf);

    impl TempFile {
        fn with(name: &str, contents: &[u8]) -> Self {
            let path = std::env::temp_dir()
                .join(format!("garmr-config-test-{}-{name}", std::process::id()));
            std::fs::write(&path, contents).unwrap();
            Self(path)
        }

        fn path(&self) -> String {
            self.0.to_str().unwrap().to_string()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn parses_valid_config_with_defaults() {
        let config = Config::parse(&config_toml(""), env_with_secrets).unwrap();

        assert_eq!(config.listen_addr, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(
            config.upstream.base_url.as_str(),
            "https://api.anthropic.com/"
        );
        assert_eq!(config.upstream.api_key.expose(), "sk-ant-test");
        assert_eq!(config.upstream.read_timeout, Duration::from_secs(600));
        let database = &config.database;
        assert_eq!(database.url.expose(), DB_URL);
        assert_eq!(database.max_connections, 16);
        assert_eq!(database.connect_timeout, Duration::from_secs(5));
        assert_eq!(database.refresh_interval, Duration::from_secs(30));
        assert!(database.migrate_on_start);
        assert_eq!(database.reserve_timeout, Duration::from_millis(250));
        assert_eq!(database.settle_queue_entries, 4096);
        assert_eq!(database.outage_buffer_entries, 50_000);
        assert_eq!(database.seed_file, None);
        assert_eq!(config.budget.default_server_tool_uses, 10);
    }

    #[test]
    fn the_default_server_tool_uses_can_be_set_within_range() {
        let set = config_toml("[budget]\ndefault_server_tool_uses = 25\n");

        let config = Config::parse(&set, env_with_secrets).unwrap();
        let message = assert_invalid(&config_toml("[budget]\ndefault_server_tool_uses = 1001\n"));

        assert_eq!(config.budget.default_server_tool_uses, 25);
        assert_eq!(
            message,
            "invalid config: budget.default_server_tool_uses must be from 0 to 1000"
        );
    }

    #[test]
    fn database_settings_override_defaults() {
        let source = config_toml(
            "[database]\nmax_connections = 4\nconnect_timeout_secs = 2\n\
             refresh_interval_secs = 7\nmigrate_on_start = false\n\
             seed_file = \"config/seed.toml\"\n",
        );

        let database = Config::parse(&source, env_with_secrets).unwrap().database;

        assert_eq!(database.max_connections, 4);
        assert_eq!(database.connect_timeout, Duration::from_secs(2));
        assert_eq!(database.refresh_interval, Duration::from_secs(7));
        assert!(!database.migrate_on_start);
        assert_eq!(database.seed_file, Some(PathBuf::from("config/seed.toml")));
    }

    #[test]
    fn database_settings_out_of_range_are_rejected() {
        let cases = [
            (
                "max_connections = 3",
                "database.max_connections must be from 4 to 1000",
            ),
            (
                "max_connections = 1001",
                "database.max_connections must be from 4 to 1000",
            ),
            (
                "connect_timeout_secs = 0",
                "database.connect_timeout_secs must be from 1 to 300",
            ),
            (
                "refresh_interval_secs = 0",
                "database.refresh_interval_secs must be from 1 to 300",
            ),
            (
                "refresh_interval_secs = 301",
                "database.refresh_interval_secs must be from 1 to 300",
            ),
            (
                "reserve_timeout_ms = 5",
                "database.reserve_timeout_ms must be from 10 to 10000",
            ),
            (
                "outage_buffer_entries = 1",
                "database.outage_buffer_entries must be from 2 to 200000",
            ),
            ("seed_file = \"\"", "database.seed_file must not be empty"),
        ];

        for (setting, expected) in cases {
            let message = assert_invalid(&config_toml(&format!("[database]\n{setting}\n")));

            assert_eq!(message, format!("invalid config: {expected}"), "{setting}");
        }
    }

    #[test]
    fn keys_in_the_config_file_get_a_pointer_to_the_seed_file() {
        let source = config_toml(
            "[[keys]]\nid = \"alice-laptop\"\nkey_sha256 = \"00\"\n\
             developer = \"alice\"\nteam = \"payments\"\norg = \"acme\"\n",
        );

        let message = assert_invalid(&source);

        assert!(message.contains("seed_file"), "{message}");
        assert!(message.contains("config/seed.example.toml"), "{message}");
    }

    #[test]
    fn upstream_settings_override_defaults() {
        let source = config_toml(
            "[upstream]\nbase_url = \"http://localhost:9999\"\n\
             connect_timeout_secs = 2\nread_timeout_secs = 5\n",
        );

        let config = Config::parse(&source, env_with_secrets).unwrap();

        assert_eq!(config.upstream.base_url.as_str(), "http://localhost:9999/");
        assert_eq!(config.upstream.connect_timeout, Duration::from_secs(2));
        assert_eq!(config.upstream.read_timeout, Duration::from_secs(5));
    }

    #[test]
    fn each_missing_secret_is_named() {
        for missing in [ANTHROPIC_API_KEY_ENV, DATABASE_URL_ENV] {
            let env = |name: &str| (name != missing).then(|| env_with_secrets(name)).flatten();

            let result = Config::parse(&config_toml(""), env);

            assert!(
                matches!(result, Err(ConfigError::MissingEnv(name)) if name == missing),
                "{missing}: {result:?}"
            );
        }
    }

    #[test]
    fn empty_secret_env_is_rejected() {
        let env = |name: &str| (!name.ends_with(FILE_SUFFIX)).then(|| "  \n".to_string());

        let result = Config::parse(&config_toml(""), env);

        assert!(matches!(result, Err(ConfigError::MissingEnv(_))));
    }

    #[test]
    fn secret_from_env_is_trimmed() {
        // Secret-manager mounts often add a trailing newline.
        let env = |name: &str| env_with_secrets(name).map(|value| format!("{value}\n"));

        let config = Config::parse(&config_toml(""), env).unwrap();

        assert_eq!(config.upstream.api_key.expose(), "sk-ant-test");
        assert_eq!(config.database.url.expose(), DB_URL);
    }

    #[test]
    fn secrets_can_come_from_files() {
        // Arrange
        let api_key = TempFile::with("api-key", b"sk-ant-from-file\n");
        let database_url = TempFile::with("db-url", b"postgres://from-file/garmr\n");
        let env = |name: &str| match name {
            "ANTHROPIC_API_KEY_FILE" => Some(api_key.path()),
            "DATABASE_URL_FILE" => Some(database_url.path()),
            _ => None,
        };

        // Act
        let config = Config::parse(&config_toml(""), env).unwrap();

        // Assert
        assert_eq!(config.upstream.api_key.expose(), "sk-ant-from-file");
        assert_eq!(config.database.url.expose(), "postgres://from-file/garmr");
    }

    #[test]
    fn a_secret_set_both_ways_is_rejected() {
        let file = TempFile::with("both", b"sk-ant-file");
        let env = |name: &str| match name {
            "ANTHROPIC_API_KEY_FILE" => Some(file.path()),
            other => env_with_secrets(other),
        };

        let error = Config::parse(&config_toml(""), env).unwrap_err();

        assert_eq!(
            error.to_string(),
            "invalid config: set ANTHROPIC_API_KEY or ANTHROPIC_API_KEY_FILE, not both"
        );
    }

    #[test]
    fn an_unreadable_secret_file_names_the_variable_not_the_contents() {
        let env = |name: &str| match name {
            "DATABASE_URL_FILE" => Some("/nonexistent/garmr/db-url".to_string()),
            DATABASE_URL_ENV => None,
            other => env_with_secrets(other),
        };

        let error = Config::parse(&config_toml(""), env).unwrap_err();

        assert!(
            matches!(
                error,
                ConfigError::SecretFile {
                    var: DATABASE_URL_ENV,
                    ..
                }
            ),
            "{error:?}"
        );
        assert_eq!(
            error.to_string(),
            "cannot read the file named by DATABASE_URL_FILE (/nonexistent/garmr/db-url)"
        );
    }

    #[test]
    fn an_oversized_secret_file_is_rejected() {
        let big = TempFile::with("big", &vec![b'a'; 64 * 1024 + 1]);
        let env = |name: &str| match name {
            "ANTHROPIC_API_KEY_FILE" => Some(big.path()),
            ANTHROPIC_API_KEY_ENV => None,
            other => env_with_secrets(other),
        };

        let error = Config::parse(&config_toml(""), env).unwrap_err();

        assert!(matches!(error, ConfigError::Invalid(_)), "{error:?}");
    }

    #[test]
    fn a_secret_file_must_be_a_regular_file() {
        let env = |name: &str| match name {
            "DATABASE_URL_FILE" => Some(std::env::temp_dir().to_str().unwrap().to_string()),
            DATABASE_URL_ENV => None,
            other => env_with_secrets(other),
        };

        let error = Config::parse(&config_toml(""), env).unwrap_err();

        assert_eq!(
            error.to_string(),
            "invalid config: DATABASE_URL_FILE must name a regular file"
        );
    }

    #[test]
    fn non_http_base_url_is_rejected() {
        assert_invalid(&config_toml(
            "[upstream]\nbase_url = \"ftp://example.com\"\n",
        ));
    }

    #[test]
    fn unknown_field_is_rejected_to_catch_typos() {
        let source = config_toml("[upstream]\nbase_ur = \"http://x\"\n");

        let error = Config::parse(&source, env_with_secrets).unwrap_err();

        assert!(
            matches!(error, ConfigError::Parse { line: 4, .. }),
            "{error:?}"
        );
    }

    #[test]
    fn a_parse_error_names_the_line_but_not_the_text() {
        // Arrange: a secret pasted where a number belongs.
        let source = config_toml("[database]\nmax_connections = \"sk-ant-pasted\"\n");

        // Act
        let error = Config::parse(&source, env_with_secrets).unwrap_err();

        // Assert
        let shown = format!("{error} {error:?}");
        let shown = format!("{shown} {:#}", anyhow::Error::from(error));
        assert!(!shown.contains("sk-ant-pasted"), "{shown}");
        assert!(shown.contains("at line 4"), "{shown}");
    }

    #[test]
    fn zero_read_timeout_is_rejected() {
        assert_invalid(&config_toml("[upstream]\nread_timeout_secs = 0\n"));
    }

    #[test]
    fn zero_connect_timeout_is_rejected() {
        assert_invalid(&config_toml("[upstream]\nconnect_timeout_secs = 0\n"));
    }

    #[test]
    fn connect_timeout_longer_than_read_timeout_is_rejected() {
        assert_invalid(&config_toml(
            "[upstream]\nconnect_timeout_secs = 30\nread_timeout_secs = 5\n",
        ));
    }

    #[test]
    fn base_url_error_does_not_echo_credentials() {
        let source = config_toml("[upstream]\nbase_url = \"ftp://user:hunter2@example.com\"\n");

        let error = Config::parse(&source, env_with_secrets).unwrap_err();

        assert!(!error.to_string().contains("hunter2"), "leaked: {error}");
    }

    #[test]
    fn secrets_are_redacted_from_debug_output() {
        let config = Config::parse(&config_toml(""), env_with_secrets).unwrap();

        let debug = format!("{config:?}");

        assert!(!debug.contains("sk-ant-test"), "{debug}");
        assert!(!debug.contains(":pw@"), "{debug}");
        assert!(debug.contains("Secret(***)"), "{debug}");
    }
}
