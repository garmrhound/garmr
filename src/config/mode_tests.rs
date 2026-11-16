//! The store mode, the listen address and where the config file comes from.

use super::*;
use crate::config::tests::{DB_URL, TempFile, config_toml, env_with_secrets};

const ADMIN_TOKEN: &str = "0123456789abcdef0123456789abcdef";
const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";

/// The Anthropic key only: no database.
fn env_without_database(name: &str) -> Option<String> {
    (name != DATABASE_URL_ENV)
        .then(|| env_with_secrets(name))
        .flatten()
}

/// The Anthropic key and the ephemeral opt-in: no database.
fn env_allowing_ephemeral(name: &str) -> Option<String> {
    if name == ALLOW_EPHEMERAL_ENV {
        return Some("1".to_string());
    }
    env_without_database(name)
}

/// `base`, with `extra` set on top.
fn with(
    base: fn(&str) -> Option<String>,
    extra: &'static [(&'static str, &'static str)],
) -> impl Fn(&str) -> Option<String> {
    move |name| {
        extra
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_string())
            .or_else(|| base(name))
    }
}

fn invalid_message(result: Result<Config, ConfigError>) -> String {
    match result {
        Err(error @ ConfigError::Invalid(_)) => error.to_string(),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

// ---- The store mode ----

#[test]
fn without_a_file_or_database_url_garmr_runs_ephemeral() {
    let config = Config::load_from(None, env_without_database).unwrap();

    assert!(matches!(config.store, StoreConfig::Ephemeral));
    assert!(config.database().is_none());
}

#[test]
fn a_file_without_a_database_needs_the_ephemeral_opt_in() {
    // An existing deployment whose DATABASE_URL went missing must not
    // quietly start in memory and lose its spend.
    let message = invalid_message(Config::parse(&config_toml(""), env_without_database));

    assert!(message.contains(DATABASE_URL_ENV), "{message}");
    assert!(message.contains(ALLOW_EPHEMERAL_ENV), "{message}");
}

#[test]
fn a_file_with_the_opt_in_runs_ephemeral() {
    let config = Config::parse(&config_toml(""), env_allowing_ephemeral).unwrap();

    assert!(matches!(config.store, StoreConfig::Ephemeral));
}

#[test]
fn the_ephemeral_opt_in_accepts_only_1() {
    for bad in ["0", "true", "yes", ""] {
        let env = move |name: &str| {
            if name == ALLOW_EPHEMERAL_ENV {
                Some(bad.to_string())
            } else {
                env_without_database(name)
            }
        };

        let message = invalid_message(Config::parse(&config_toml(""), env));

        assert!(message.contains(ALLOW_EPHEMERAL_ENV), "{bad:?}: {message}");
    }
}

#[test]
fn database_url_runs_durable() {
    let config = Config::parse(&config_toml(""), env_with_secrets).unwrap();

    let database = config.database().expect("durable");
    assert_eq!(database.url.expose(), DB_URL);
}

#[test]
fn database_url_from_its_file_runs_durable() {
    let url = TempFile::with(
        "mode-db-url",
        b"postgres://from-file/garmr?sslmode=verify-full\n",
    );
    let path = url.path();
    let env = move |name: &str| match name {
        "DATABASE_URL_FILE" => Some(path.clone()),
        _ => env_without_database(name),
    };

    let config = Config::parse(&config_toml(""), env).unwrap();

    assert!(config.database().is_some());
}

#[test]
fn an_empty_database_url_is_an_error_not_ephemeral() {
    let env = with(env_allowing_ephemeral, &[(DATABASE_URL_ENV, "  ")]);

    let result = Config::parse(&config_toml(""), env);

    assert!(
        matches!(&result, Err(ConfigError::MissingEnv(name)) if name == DATABASE_URL_ENV),
        "{result:?}"
    );
}

#[test]
fn database_section_without_database_url_is_refused() {
    // Most likely a forgotten URL, even with the opt-in.
    let source = config_toml("[database]\nmax_connections = 8\n");

    let message = invalid_message(Config::parse(&source, env_allowing_ephemeral));

    assert!(message.contains("DATABASE_URL"), "{message}");
    assert!(message.contains("[database]"), "{message}");
}

#[test]
fn admin_without_a_database_is_refused() {
    let env = with(env_allowing_ephemeral, &[(ADMIN_TOKEN_ENV, ADMIN_TOKEN)]);

    let message = invalid_message(Config::parse(&config_toml("[admin]\n"), env));

    assert!(message.contains("[admin]"), "{message}");
    assert!(message.contains("DATABASE_URL"), "{message}");
}

// ---- The listen address ----

#[test]
fn without_a_file_garmr_listens_on_loopback_8080() {
    let config = Config::load_from(None, env_without_database).unwrap();

    assert_eq!(config.listen_addr, "127.0.0.1:8080".parse().unwrap());
}

#[test]
fn port_alone_stays_on_loopback() {
    // PORT is a common shell variable: it must never widen the bind.
    let env = with(env_without_database, &[(PORT_ENV, "9000")]);

    let config = Config::load_from(None, env).unwrap();

    assert_eq!(config.listen_addr, "127.0.0.1:9000".parse().unwrap());
}

#[test]
fn port_replaces_only_the_configured_port() {
    let env = with(env_with_secrets, &[(PORT_ENV, "9000")]);
    let source = "[server]\nlisten_addr = \"0.0.0.0:8080\"\n";

    let config = Config::parse(source, env).unwrap();

    assert_eq!(config.listen_addr, "0.0.0.0:9000".parse().unwrap());
}

#[test]
fn port_keeps_an_ipv6_address() {
    let env = with(env_with_secrets, &[(PORT_ENV, "9000")]);
    let source = "[server]\nlisten_addr = \"[::1]:8080\"\n";

    let config = Config::parse(source, env).unwrap();

    assert_eq!(config.listen_addr, "[::1]:9000".parse().unwrap());
}

#[test]
fn listen_addr_variable_replaces_the_configured_address() {
    // How the image binds every interface with no config file.
    let env = with(env_with_secrets, &[(LISTEN_ADDR_ENV, "0.0.0.0:8080")]);

    let config = Config::parse(&config_toml(""), env).unwrap();

    assert_eq!(config.listen_addr, "0.0.0.0:8080".parse().unwrap());
}

#[test]
fn port_replaces_the_port_of_the_listen_addr_variable() {
    // The image sets GARMR_LISTEN_ADDR; Cloud Run then sets PORT.
    let env = with(
        env_without_database,
        &[(LISTEN_ADDR_ENV, "0.0.0.0:8080"), (PORT_ENV, "9000")],
    );

    let config = Config::load_from(None, env).unwrap();

    assert_eq!(config.listen_addr, "0.0.0.0:9000".parse().unwrap());
}

#[test]
fn listen_addr_variable_that_is_not_an_address_is_refused() {
    for bad in ["", "8080", "localhost:8080", "0.0.0.0"] {
        let env = move |name: &str| {
            if name == LISTEN_ADDR_ENV {
                Some(bad.to_string())
            } else {
                env_without_database(name)
            }
        };

        let message = invalid_message(Config::load_from(None, env));

        assert!(
            message.contains("GARMR_LISTEN_ADDR must be"),
            "{bad:?}: {message}"
        );
    }
}

#[test]
fn port_that_is_not_a_port_number_is_refused() {
    for bad in ["", "abc", "0", "70000", "-1", "80 "] {
        let env = move |name: &str| {
            if name == PORT_ENV {
                Some(bad.to_string())
            } else {
                env_without_database(name)
            }
        };

        let message = invalid_message(Config::load_from(None, env));

        assert!(message.contains("PORT must be"), "{bad:?}: {message}");
    }
}

#[test]
fn port_is_checked_against_the_other_listeners() {
    // [admin] defaults to 127.0.0.1:8081.
    let env = with(
        env_with_secrets,
        &[(PORT_ENV, "8081"), (ADMIN_TOKEN_ENV, ADMIN_TOKEN)],
    );

    let message = invalid_message(Config::parse(&config_toml("[admin]\n"), env));

    assert!(
        message.contains("admin.listen_addr must differ"),
        "{message}"
    );
}

// ---- Where the config file comes from ----

fn vars(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |name| {
        pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_string())
    }
}

fn absent(_: &Path) -> Result<bool, ConfigError> {
    Ok(false)
}

#[test]
fn garmr_config_names_the_file() {
    let location =
        ConfigLocation::from_env(vars(&[(CONFIG_PATH_ENV, "/etc/garmr.toml")]), absent).unwrap();

    assert_eq!(location.file, Some(PathBuf::from("/etc/garmr.toml")));
    assert!(!location.deprecated_variable);
}

#[test]
fn gateway_config_still_works_but_is_deprecated() {
    let location = ConfigLocation::from_env(
        vars(&[(DEPRECATED_CONFIG_PATH_ENV, "/etc/old.toml")]),
        absent,
    )
    .unwrap();

    assert_eq!(location.file, Some(PathBuf::from("/etc/old.toml")));
    assert!(location.deprecated_variable);
}

#[test]
fn both_config_variables_naming_the_same_file_are_accepted() {
    let location = ConfigLocation::from_env(
        vars(&[
            (CONFIG_PATH_ENV, "/etc/garmr.toml"),
            (DEPRECATED_CONFIG_PATH_ENV, "/etc/garmr.toml"),
        ]),
        absent,
    )
    .unwrap();

    assert_eq!(location.file, Some(PathBuf::from("/etc/garmr.toml")));
    assert!(location.deprecated_variable);
}

#[test]
fn both_config_variables_naming_different_files_are_refused() {
    let error = ConfigLocation::from_env(
        vars(&[
            (CONFIG_PATH_ENV, "/etc/garmr.toml"),
            (DEPRECATED_CONFIG_PATH_ENV, "/etc/old.toml"),
        ]),
        absent,
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(message.contains(CONFIG_PATH_ENV), "{message}");
    assert!(message.contains(DEPRECATED_CONFIG_PATH_ENV), "{message}");
}

#[test]
fn without_a_variable_the_default_file_is_used_when_present() {
    let location =
        ConfigLocation::from_env(vars(&[]), |path| Ok(path == Path::new(DEFAULT_CONFIG_PATH)))
            .unwrap();

    assert_eq!(location.file, Some(PathBuf::from(DEFAULT_CONFIG_PATH)));
}

#[test]
fn without_a_variable_or_default_file_there_is_no_file() {
    let location = ConfigLocation::from_env(vars(&[]), absent).unwrap();

    assert_eq!(location.file, None);
}

#[test]
fn a_default_file_that_cannot_be_checked_is_an_error() {
    let error = ConfigLocation::from_env(vars(&[]), |_| {
        Err(ConfigError::Invalid("probe failed".to_string()))
    })
    .unwrap_err();

    assert_eq!(error.to_string(), "invalid config: probe failed");
}

#[test]
fn an_empty_config_variable_is_refused() {
    let error = ConfigLocation::from_env(vars(&[(CONFIG_PATH_ENV, "")]), absent).unwrap_err();

    assert!(error.to_string().contains(CONFIG_PATH_ENV), "{error}");
}

#[test]
fn the_default_file_probe_finds_a_regular_file() {
    let file = TempFile::with("probe-file", b"");

    let found = probe_default_file(Path::new(&file.path())).unwrap();

    assert!(found);
}

#[test]
fn the_default_file_probe_treats_only_not_found_as_absent() {
    let missing = probe_default_file(Path::new("/nonexistent/garmr/gateway.toml")).unwrap();
    let directory = probe_default_file(&std::env::temp_dir());

    assert!(!missing);
    assert!(
        matches!(directory, Err(ConfigError::Invalid(_))),
        "{directory:?}"
    );
}

#[test]
fn loading_a_named_file_that_is_missing_is_an_error() {
    let result = Config::load_from(
        Some(Path::new("/nonexistent/garmr/garmr.toml")),
        env_without_database,
    );

    assert!(matches!(result, Err(ConfigError::Io { .. })), "{result:?}");
}

// ---- Which providers exist ----

/// The database only: no provider key.
fn env_with_database_only(name: &str) -> Option<String> {
    (name == DATABASE_URL_ENV).then(|| DB_URL.to_string())
}

#[test]
fn without_the_anthropic_key_or_an_anthropic_section_there_is_no_anthropic_provider() {
    let config = Config::parse(&config_toml(""), env_with_database_only).unwrap();

    assert!(config.upstream.is_none());
    assert!(config.providers.is_empty());
}

#[test]
fn an_upstream_section_still_needs_the_anthropic_key() {
    let source = config_toml("[upstream]\nbase_url = \"https://api.anthropic.com\"\n");

    let result = Config::parse(&source, env_with_database_only);

    assert!(
        matches!(&result, Err(ConfigError::MissingEnv(name)) if name == ANTHROPIC_API_KEY_ENV),
        "{result:?}"
    );
}

#[test]
fn the_anthropic_key_alone_configures_anthropic_even_with_a_file() {
    // As before milestone 4b: configs written then rely on it.
    let config = Config::parse(&config_toml(""), env_with_secrets).unwrap();

    let upstream = config.upstream.expect("anthropic");
    assert_eq!(upstream.base_url.as_str(), "https://api.anthropic.com/");
}

#[test]
fn the_anthropic_key_may_come_from_its_file_variable_alone() {
    let key = TempFile::with("mode-anthropic-key", b"sk-ant-from-file\n");
    let path = key.path();
    let env = move |name: &str| match name {
        "ANTHROPIC_API_KEY_FILE" => Some(path.clone()),
        _ => env_with_database_only(name),
    };

    let config = Config::parse(&config_toml(""), env).unwrap();

    assert!(config.upstream.is_some());
}

#[test]
fn an_empty_provider_key_counts_as_unset() {
    // Compose files and platforms often pass `KEY=` for "not set".
    let env = |name: &str| match name {
        ANTHROPIC_API_KEY_ENV | OPENAI_KEY_ENV => Some(String::new()),
        _ => None,
    };

    let config = Config::load_from(None, env).unwrap();

    assert!(config.upstream.is_none());
    assert!(config.providers.is_empty());
}

#[test]
fn an_empty_key_is_still_an_error_when_upstream_needs_it() {
    let env = with(env_with_database_only, &[(ANTHROPIC_API_KEY_ENV, "")]);
    let source = config_toml("[upstream]\n");

    let result = Config::parse(&source, env);

    assert!(
        matches!(&result, Err(ConfigError::MissingEnv(name)) if name == ANTHROPIC_API_KEY_ENV),
        "{result:?}"
    );
}

#[test]
fn without_a_file_an_openai_key_adds_the_openai_provider() {
    let env = |name: &str| (name == OPENAI_KEY_ENV).then(|| "sk-openai-test".to_string());

    let config = Config::load_from(None, env).unwrap();

    assert!(config.upstream.is_none());
    let [openai] = config.providers.as_slice() else {
        panic!("expected one provider, got {:?}", config.providers);
    };
    assert_eq!(openai.slug, "openai");
    assert_eq!(openai.catalog.as_deref(), Some("openai"));
    assert_eq!(openai.upstream.format, WireFormat::OpenAiChat);
    assert_eq!(
        openai.upstream.base_url.as_str(),
        "https://api.openai.com/v1"
    );
}

#[test]
fn without_a_file_both_keys_add_both_providers() {
    let env = |name: &str| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        OPENAI_KEY_ENV => Some("sk-openai-test".to_string()),
        _ => None,
    };

    let config = Config::load_from(None, env).unwrap();

    assert!(config.upstream.is_some());
    assert_eq!(config.providers.len(), 1);
}

#[test]
fn without_a_file_the_openai_key_may_come_from_its_file_variable() {
    let key = TempFile::with("zero-config-openai-key", b"sk-openai-from-file\n");
    let path = key.path();
    let env = move |name: &str| (name == "OPENAI_API_KEY_FILE").then(|| path.clone());

    let config = Config::load_from(None, env).unwrap();

    assert_eq!(config.providers.len(), 1);
}

#[test]
fn a_config_file_never_gains_openai_from_the_environment() {
    // Only zero-config adds OpenAI from its key: a file lists its
    // providers (Anthropic's key alone still configures Anthropic, above).
    let env = with(
        env_with_database_only,
        &[(OPENAI_KEY_ENV, "sk-openai-test")],
    );

    let config = Config::parse(&config_toml(""), env).unwrap();

    assert!(config.providers.is_empty());
}

#[test]
fn without_a_file_or_any_key_there_are_no_providers() {
    let config = Config::load_from(None, |_| None).unwrap();

    assert!(config.upstream.is_none());
    assert!(config.providers.is_empty());
    assert!(matches!(config.store, StoreConfig::Ephemeral));
}
