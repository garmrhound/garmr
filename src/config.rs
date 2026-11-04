//! Gateway configuration: a TOML file for settings, environment variables for secrets.

use std::{
    collections::HashSet,
    fmt,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use serde::Deserialize;
use url::Url;

pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";
const DEFAULT_UPSTREAM_BASE_URL: &str = "https://api.anthropic.com";
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 10;
/// Longest silence allowed from upstream. Long, because a non-streaming
/// response from a large model sends nothing until it is fully generated.
const DEFAULT_READ_TIMEOUT_SECS: u64 = 600;
const SHA256_HEX_LEN: usize = 64;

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
    #[error("invalid config file")]
    Parse(#[from] toml::de::Error),
    #[error("environment variable {0} is missing or empty")]
    MissingEnv(&'static str),
    #[error("invalid config: {0}")]
    Invalid(String),
}

/// A secret string whose `Debug` output is redacted, so it never lands in logs.
/// Deliberately has no `PartialEq`, `Display` or `Serialize`.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[cfg(test)]
    pub(crate) fn for_tests(value: &str) -> Self {
        Self(value.to_string())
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
    pub keys: Vec<KeyEntry>,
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

/// A gateway-issued key. Only its SHA-256 hash is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEntry {
    pub id: String,
    pub key_sha256: [u8; 32],
    pub developer: String,
    pub team: String,
    pub org: String,
}

// ---- Raw file shape (before validation) ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    server: FileServer,
    #[serde(default)]
    upstream: FileUpstream,
    #[serde(default)]
    keys: Vec<FileKey>,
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
struct FileKey {
    id: String,
    key_sha256: String,
    developer: String,
    team: String,
    org: String,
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
    /// injected so tests don't touch the real process environment.
    pub fn parse(source: &str, env: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let file: FileConfig = toml::from_str(source)?;
        let api_key = env(ANTHROPIC_API_KEY_ENV)
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .ok_or(ConfigError::MissingEnv(ANTHROPIC_API_KEY_ENV))?;

        Ok(Self {
            listen_addr: file.server.listen_addr,
            upstream: validate_upstream(file.upstream, Secret(api_key))?,
            keys: validate_keys(file.keys)?,
        })
    }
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

fn validate_keys(raw_keys: Vec<FileKey>) -> Result<Vec<KeyEntry>, ConfigError> {
    let keys = raw_keys
        .into_iter()
        .map(validate_key)
        .collect::<Result<Vec<_>, _>>()?;

    let mut seen_ids = HashSet::new();
    let mut seen_hashes = HashSet::new();
    for key in &keys {
        if !seen_ids.insert(key.id.as_str()) {
            return Err(ConfigError::Invalid(format!(
                "duplicate key id {:?}",
                key.id
            )));
        }
        if !seen_hashes.insert(key.key_sha256) {
            return Err(ConfigError::Invalid(format!(
                "key {:?} reuses another key's hash",
                key.id
            )));
        }
    }
    Ok(keys)
}

fn validate_key(raw: FileKey) -> Result<KeyEntry, ConfigError> {
    for (field, value) in [
        ("id", &raw.id),
        ("developer", &raw.developer),
        ("team", &raw.team),
        ("org", &raw.org),
    ] {
        // Labels become budget buckets, so "alice" and "alice " must not both exist.
        let malformed = value.trim().is_empty()
            || value.trim() != value.as_str()
            || value.chars().any(char::is_control);
        if malformed {
            return Err(ConfigError::Invalid(format!(
                "key {:?}: {field} must not be blank, have surrounding whitespace or contain control characters",
                raw.id
            )));
        }
    }

    let invalid_hash = || {
        ConfigError::Invalid(format!(
            "key {:?}: key_sha256 must be {SHA256_HEX_LEN} hex characters",
            raw.id
        ))
    };
    if raw.key_sha256.len() != SHA256_HEX_LEN {
        return Err(invalid_hash());
    }
    let mut key_sha256 = [0u8; 32];
    hex::decode_to_slice(&raw.key_sha256, &mut key_sha256).map_err(|_| invalid_hash())?;

    Ok(KeyEntry {
        id: raw.id,
        key_sha256,
        developer: raw.developer,
        team: raw.team,
        org: raw.org,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE_HASH: &str = "ad77f83d5d5b9a3b738cfc75982ec0460450b94aa1bac0f16451a1142c89c4c8";
    const BOB_HASH: &str = "9c854c32c3e1e4018e592ff35ce24355578613133dd3cf727cedd43fe7f89564";

    fn env_with_key(name: &str) -> Option<String> {
        (name == ANTHROPIC_API_KEY_ENV).then(|| "sk-ant-test".to_string())
    }

    fn key_toml(id: &str, hash: &str, developer: &str) -> String {
        format!(
            r#"
[[keys]]
id = "{id}"
key_sha256 = "{hash}"
developer = "{developer}"
team = "payments"
org = "acme"
"#
        )
    }

    fn config_toml(extra: &str) -> String {
        format!("[server]\nlisten_addr = \"127.0.0.1:8080\"\n{extra}")
    }

    #[test]
    fn parses_valid_config_with_defaults() {
        let source = config_toml(&key_toml("alice-laptop", ALICE_HASH, "alice"));

        let config = Config::parse(&source, env_with_key).unwrap();

        assert_eq!(config.listen_addr, "127.0.0.1:8080".parse().unwrap());
        assert_eq!(
            config.upstream.base_url.as_str(),
            "https://api.anthropic.com/"
        );
        assert_eq!(config.upstream.api_key.expose(), "sk-ant-test");
        assert_eq!(config.upstream.read_timeout, Duration::from_secs(600));
        assert_eq!(config.keys.len(), 1);
        assert_eq!(config.keys[0].developer, "alice");
        assert_eq!(hex::encode(config.keys[0].key_sha256), ALICE_HASH);
    }

    #[test]
    fn upstream_settings_override_defaults() {
        let source = config_toml(
            "[upstream]\nbase_url = \"http://localhost:9999\"\n\
             connect_timeout_secs = 2\nread_timeout_secs = 5\n",
        );

        let config = Config::parse(&source, env_with_key).unwrap();

        assert_eq!(config.upstream.base_url.as_str(), "http://localhost:9999/");
        assert_eq!(config.upstream.connect_timeout, Duration::from_secs(2));
        assert_eq!(config.upstream.read_timeout, Duration::from_secs(5));
    }

    #[test]
    fn missing_api_key_env_is_rejected() {
        let result = Config::parse(&config_toml(""), |_| None);

        assert!(matches!(
            result,
            Err(ConfigError::MissingEnv(ANTHROPIC_API_KEY_ENV))
        ));
    }

    #[test]
    fn empty_api_key_env_is_rejected() {
        let result = Config::parse(&config_toml(""), |_| Some(String::new()));

        assert!(matches!(result, Err(ConfigError::MissingEnv(_))));
    }

    #[test]
    fn malformed_key_hash_is_rejected() {
        let source = config_toml(&key_toml("alice", "not-a-hash", "alice"));

        assert!(matches!(
            Config::parse(&source, env_with_key),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn duplicate_key_hash_is_rejected() {
        let keys = key_toml("a", ALICE_HASH, "alice") + &key_toml("b", ALICE_HASH, "bob");

        assert!(matches!(
            Config::parse(&config_toml(&keys), env_with_key),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn duplicate_key_id_is_rejected() {
        let keys = key_toml("same", ALICE_HASH, "alice") + &key_toml("same", BOB_HASH, "bob");

        assert!(matches!(
            Config::parse(&config_toml(&keys), env_with_key),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn blank_developer_is_rejected() {
        let source = config_toml(&key_toml("alice", ALICE_HASH, "  "));

        assert!(matches!(
            Config::parse(&source, env_with_key),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn non_http_base_url_is_rejected() {
        let source = config_toml("[upstream]\nbase_url = \"ftp://example.com\"\n");

        assert!(matches!(
            Config::parse(&source, env_with_key),
            Err(ConfigError::Invalid(_))
        ));
    }

    #[test]
    fn unknown_field_is_rejected_to_catch_typos() {
        let source = config_toml("[upstream]\nbase_ur = \"http://x\"\n");

        assert!(matches!(
            Config::parse(&source, env_with_key),
            Err(ConfigError::Parse(_))
        ));
    }

    fn assert_invalid(source: &str) {
        let result = Config::parse(source, env_with_key);
        assert!(
            matches!(result, Err(ConfigError::Invalid(_))),
            "expected Invalid, got {result:?}"
        );
    }

    #[test]
    fn api_key_from_env_is_trimmed() {
        // Secret-manager mounts often add a trailing newline.
        let config = Config::parse(&config_toml(""), |_| Some("sk-ant-test\n".into())).unwrap();

        assert_eq!(config.upstream.api_key.expose(), "sk-ant-test");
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
    fn identity_label_with_surrounding_whitespace_is_rejected() {
        // "alice " and "alice" would otherwise become separate budget buckets.
        assert_invalid(&config_toml(&key_toml("alice", ALICE_HASH, "alice ")));
    }

    #[test]
    fn identity_label_with_control_characters_is_rejected() {
        // Labels are written to logs and later to budget storage.
        assert_invalid(&config_toml(&key_toml("alice", ALICE_HASH, "ali\\u0007ce")));
    }

    #[test]
    fn base_url_error_does_not_echo_credentials() {
        let source = config_toml("[upstream]\nbase_url = \"ftp://user:hunter2@example.com\"\n");

        let error = Config::parse(&source, env_with_key).unwrap_err();

        assert!(!error.to_string().contains("hunter2"), "leaked: {error}");
    }

    #[test]
    fn secret_debug_output_is_redacted() {
        let secret = Secret("sk-ant-real".to_string());

        assert_eq!(format!("{secret:?}"), "Secret(***)");
    }
}
