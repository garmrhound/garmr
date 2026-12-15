use super::*;

pub(super) const DB_URL: &str = "postgres://garmr:pw@db.internal/garmr?sslmode=verify-full";

/// Both required secrets, set directly.
pub(super) fn env_with_secrets(name: &str) -> Option<String> {
    match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        DATABASE_URL_ENV => Some(DB_URL.to_string()),
        _ => None,
    }
}

pub(super) fn config_toml(extra: &str) -> String {
    format!("[server]\nlisten_addr = \"127.0.0.1:8080\"\n{extra}")
}

pub(super) fn assert_invalid(source: &str) -> String {
    let result = Config::parse(source, env_with_secrets);
    match result {
        Err(error @ ConfigError::Invalid(_)) => error.to_string(),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

/// A file in the scratch directory for this test, removed on drop. Each
/// gets a path of its own, even when two tests running at once pick the
/// same name: one test's drop can't remove another's file.
pub(super) struct TempFile(PathBuf);

/// Numbers each [`TempFile`] made by this test process.
static TEMP_FILES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl TempFile {
    pub(super) fn with(name: &str, contents: &[u8]) -> Self {
        let n = TEMP_FILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "garmr-config-test-{}-{n}-{name}",
            std::process::id()
        ));
        std::fs::write(&path, contents).unwrap();
        Self(path)
    }

    pub(super) fn path(&self) -> String {
        self.0.to_str().unwrap().to_string()
    }
}

/// The Anthropic key in `upstream`.
fn anthropic_key(upstream: &UpstreamConfig) -> &str {
    match &upstream.auth {
        UpstreamAuth::XApiKey(key) => key.expose(),
        other => panic!("expected x-api-key auth, got {other:?}"),
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn temp_files_named_alike_get_their_own_paths() {
    // Arrange
    let first = TempFile::with("same-name", b"first");

    // Act: another test's file of the same name comes and goes.
    drop(TempFile::with("same-name", b"second"));

    // Assert
    assert_eq!(std::fs::read(first.path()).unwrap(), b"first");
}

#[test]
fn parses_valid_config_with_defaults() {
    let config = Config::parse(&config_toml(""), env_with_secrets).unwrap();

    assert_eq!(config.listen_addr, "127.0.0.1:8080".parse().unwrap());
    assert_eq!(
        config.upstream.as_ref().unwrap().base_url.as_str(),
        "https://api.anthropic.com/"
    );
    assert_eq!(
        anthropic_key(config.upstream.as_ref().unwrap()),
        "sk-ant-test"
    );
    assert_eq!(
        config.upstream.as_ref().unwrap().format,
        WireFormat::AnthropicMessages
    );
    assert_eq!(
        config.upstream.as_ref().unwrap().read_timeout,
        Duration::from_secs(600)
    );
    assert!(config.providers.is_empty());
    let database = config.database().unwrap();
    assert_eq!(database.url.expose(), DB_URL);
    assert_eq!(database.max_connections, 16);
    assert_eq!(database.connect_timeout, Duration::from_secs(5));
    assert_eq!(database.refresh_interval, Duration::from_secs(30));
    assert!(database.migrate_on_start);
    assert_eq!(database.reserve_timeout, Duration::from_millis(250));
    assert_eq!(database.spend_resync_interval, Duration::from_secs(1));
    assert_eq!(database.settle_queue_entries, 16_384);
    assert_eq!(database.outage_buffer_entries, 50_000);
    assert_eq!(database.seed_file, None);
    assert!(!database.two_zone_strict);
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
         spend_resync_interval_ms = 1500\n\
         two_zone_strict = true\n\
         decision_retention_days = 30\n\
         seed_file = \"config/seed.toml\"\n",
    );

    let config = Config::parse(&source, env_with_secrets).unwrap();
    let database = config.database().unwrap();

    assert_eq!(database.max_connections, 4);
    assert_eq!(database.connect_timeout, Duration::from_secs(2));
    assert_eq!(database.refresh_interval, Duration::from_secs(7));
    assert!(!database.migrate_on_start);
    assert_eq!(database.spend_resync_interval, Duration::from_millis(1500));
    assert!(database.two_zone_strict);
    assert_eq!(database.decision_retention_days, 30);
    assert_eq!(database.seed_file, Some(PathBuf::from("config/seed.toml")));
}

#[test]
fn decision_storage_is_off_by_default_and_on_when_a_retention_is_set() {
    // Arrange
    let default = config_toml("[database]\n");
    let off = config_toml("[database]\ndecision_retention_days = 0\n");

    // Act
    let default = Config::parse(&default, env_with_secrets).unwrap();
    let off = Config::parse(&off, env_with_secrets).unwrap();

    // Assert
    assert_eq!(default.database().unwrap().decision_retention_days, 0);
    assert_eq!(off.database().unwrap().decision_retention_days, 0);
    assert_eq!(default.decision_storage(), Some(DecisionStorage::Off));
}

#[test]
fn decisions_are_stored_only_with_admin_and_a_retention_above_zero() {
    // Arrange
    let seven = config_toml("[database]\ndecision_retention_days = 7\n");
    let zero = config_toml("[database]\ndecision_retention_days = 0\n");
    let seven = Config::parse(&seven, env_with_secrets).unwrap();
    let zero = Config::parse(&zero, env_with_secrets).unwrap();
    let (seven, zero) = (seven.database().unwrap(), zero.database().unwrap());

    // Act
    let on = DecisionStorage::of(seven, true);
    let no_admin = DecisionStorage::of(seven, false);
    let off = DecisionStorage::of(zero, true);

    // Assert
    assert_eq!(on, DecisionStorage::On { days: 7 });
    assert!(on.is_on());
    assert_eq!(no_admin, DecisionStorage::NoAdmin);
    assert!(!no_admin.is_on());
    assert_eq!(off, DecisionStorage::Off);
    assert!(!off.is_on());
}

#[test]
fn a_short_resync_interval_needs_two_zone_strict_off() {
    // Arrange: the shortest interval alone, and the shortest two-zone
    // strict takes (its heartbeat statement must fit in one interval, and
    // the resync's statements may take 1 s).
    let alone = config_toml("[database]\nspend_resync_interval_ms = 100\n");
    let two_zone =
        config_toml("[database]\ntwo_zone_strict = true\nspend_resync_interval_ms = 1000\n");

    // Act
    let alone = Config::parse(&alone, env_with_secrets).unwrap();
    let two_zone = Config::parse(&two_zone, env_with_secrets).unwrap();

    // Assert
    assert_eq!(
        alone.database().unwrap().spend_resync_interval,
        Duration::from_millis(100)
    );
    assert_eq!(
        two_zone.database().unwrap().spend_resync_interval,
        Duration::from_secs(1)
    );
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
            "spend_resync_interval_ms = 99",
            "database.spend_resync_interval_ms must be from 100 to 60000",
        ),
        (
            "spend_resync_interval_ms = 60001",
            "database.spend_resync_interval_ms must be from 100 to 60000",
        ),
        (
            "two_zone_strict = true\nspend_resync_interval_ms = 999",
            "database.spend_resync_interval_ms must be at least 1000 with two_zone_strict",
        ),
        (
            "outage_buffer_entries = 1",
            "database.outage_buffer_entries must be from 2 to 200000",
        ),
        (
            "decision_retention_days = 91",
            "database.decision_retention_days must be from 0 to 90",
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
         member = \"alice\"\nteam = \"payments\"\norg = \"acme\"\n",
    );

    let message = assert_invalid(&source);

    assert!(message.contains("seed_file"), "{message}");
    assert!(message.contains("config/seed.example.toml"), "{message}");
    assert!(message.contains("org, team and member"), "{message}");
    assert!(!message.contains("developer"), "{message}");
}

#[test]
fn an_extension_in_a_slot_5c_does_not_open_is_refused_naming_its_milestone() {
    let source = config_toml(
        "[[extensions]]\nname = \"pii\"\nslot = \"guardrail\"\n\
         url = \"https://10.0.0.7:9000/secret-path\"\ntimeout_ms = 50\n\
         capabilities = [\"read_prompt\"]\n",
    );

    let message = assert_invalid(&source);

    assert!(message.contains("extensions[0] (pii)"), "{message}");
    assert!(message.contains("milestone 10"), "{message}");
    assert!(!message.contains("secret-path"), "{message}");
}

#[test]
fn an_empty_extensions_list_configures_no_callouts() {
    let source = format!("extensions = []\n{}", config_toml(""));

    let config = Config::parse(&source, env_with_secrets).unwrap();

    assert!(config.extensions.is_empty());
}

#[test]
fn upstream_settings_override_defaults() {
    let source = config_toml(
        "[upstream]\nbase_url = \"http://localhost:9999\"\n\
         connect_timeout_secs = 2\nread_timeout_secs = 5\n",
    );

    let config = Config::parse(&source, env_with_secrets).unwrap();

    assert_eq!(
        config.upstream.as_ref().unwrap().base_url.as_str(),
        "http://localhost:9999/"
    );
    assert_eq!(
        config.upstream.as_ref().unwrap().connect_timeout,
        Duration::from_secs(2)
    );
    assert_eq!(
        config.upstream.as_ref().unwrap().read_timeout,
        Duration::from_secs(5)
    );
}

#[test]
fn empty_secret_env_is_rejected() {
    // An empty optional provider key is unset (`mode_tests`); an empty
    // DATABASE_URL never is.
    let env = |name: &str| {
        matches!(name, ANTHROPIC_API_KEY_ENV | DATABASE_URL_ENV).then(|| "  \n".to_string())
    };

    let result = Config::parse(&config_toml(""), env);

    assert!(
        matches!(&result, Err(ConfigError::MissingEnv(name)) if name == DATABASE_URL_ENV),
        "{result:?}"
    );
}

#[test]
fn secret_from_env_is_trimmed() {
    // Secret-manager mounts often add a trailing newline.
    let env = |name: &str| env_with_secrets(name).map(|value| format!("{value}\n"));

    let config = Config::parse(&config_toml(""), env).unwrap();

    assert_eq!(
        anthropic_key(config.upstream.as_ref().unwrap()),
        "sk-ant-test"
    );
    assert_eq!(config.database().unwrap().url.expose(), DB_URL);
}

#[test]
fn secrets_can_come_from_files() {
    // Arrange
    let api_key = TempFile::with("api-key", b"sk-ant-from-file\n");
    let database_url = TempFile::with(
        "db-url",
        b"postgres://from-file/garmr?sslmode=verify-full\n",
    );
    let env = |name: &str| match name {
        "ANTHROPIC_API_KEY_FILE" => Some(api_key.path()),
        "DATABASE_URL_FILE" => Some(database_url.path()),
        _ => None,
    };

    // Act
    let config = Config::parse(&config_toml(""), env).unwrap();

    // Assert
    assert_eq!(
        anthropic_key(config.upstream.as_ref().unwrap()),
        "sk-ant-from-file"
    );
    assert_eq!(
        config.database().unwrap().url.expose(),
        "postgres://from-file/garmr?sslmode=verify-full"
    );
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
            &error,
            ConfigError::SecretFile { var, .. } if var == DATABASE_URL_ENV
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

/// The required secrets plus an admin token.
fn env_with_admin_token(name: &str) -> Option<String> {
    match name {
        ADMIN_TOKEN_ENV => Some("t".repeat(MIN_ADMIN_TOKEN_BYTES)),
        other => env_with_secrets(other),
    }
}

#[test]
fn the_admin_api_is_off_without_an_admin_section() {
    // Act
    let config = Config::parse(&config_toml(""), env_with_secrets).unwrap();

    // Assert
    assert!(config.admin.is_none());
}

#[test]
fn an_empty_admin_section_listens_on_loopback_with_the_token() {
    // Act
    let config = Config::parse(&config_toml("[admin]\n"), env_with_admin_token).unwrap();

    // Assert
    let admin = config.admin.unwrap();
    assert_eq!(admin.listen_addr, "127.0.0.1:8081".parse().unwrap());
    assert_eq!(admin.token.expose().len(), MIN_ADMIN_TOKEN_BYTES);
}

#[test]
fn the_admin_api_needs_a_token() {
    // Act
    let error = Config::parse(&config_toml("[admin]\n"), env_with_secrets).unwrap_err();

    // Assert
    assert!(
        matches!(&error, ConfigError::MissingEnv(name) if name == ADMIN_TOKEN_ENV),
        "{error}"
    );
}

#[test]
fn a_short_admin_token_is_refused_without_echoing_it() {
    // Arrange
    let env = |name: &str| match name {
        ADMIN_TOKEN_ENV => Some("short-secret-token".to_string()),
        other => env_with_secrets(other),
    };

    // Act
    let error = Config::parse(&config_toml("[admin]\n"), env).unwrap_err();

    // Assert
    assert_eq!(
        error.to_string(),
        "invalid config: GARMR_ADMIN_TOKEN must be at least 32 bytes"
    );
}

#[test]
fn admin_token_with_control_bytes_is_refused_without_echoing_it() {
    for bad in [
        format!("admin-secret-nul\x00{}", "a".repeat(20)),
        format!("admin-secret-esc\x1b{}", "a".repeat(20)),
        format!("admin-secret-del\x7f{}", "a".repeat(20)),
        format!("admin-secret-tab\t{}", "a".repeat(20)),
    ] {
        // Arrange
        let env = |name: &str| match name {
            ADMIN_TOKEN_ENV => Some(bad.clone()),
            other => env_with_secrets(other),
        };

        // Act
        let error = Config::parse(&config_toml("[admin]\n"), env).unwrap_err();

        // Assert
        let text = error.to_string();
        assert_eq!(
            text,
            "invalid config: GARMR_ADMIN_TOKEN must contain only printable ASCII characters \
             (no control bytes, line breaks, or non-ASCII characters)"
        );
        assert!(!text.contains("admin-secret-"), "{text}");
    }
}

#[test]
fn admin_token_with_interior_line_break_is_refused_without_echoing_it() {
    // Arrange: direct env values and multi-line *_FILE mounts
    let lf = format!("admin-line-one-secret\n{}", "a".repeat(20));
    let crlf = format!("admin-line-one-secret\r\n{}", "a".repeat(20));
    for bad in [&lf, &crlf] {
        let env = |name: &str| match name {
            ADMIN_TOKEN_ENV => Some((*bad).clone()),
            other => env_with_secrets(other),
        };

        // Act
        let error = Config::parse(&config_toml("[admin]\n"), env).unwrap_err();

        // Assert
        let text = error.to_string();
        assert_eq!(
            text,
            "invalid config: GARMR_ADMIN_TOKEN must contain only printable ASCII characters \
             (no control bytes, line breaks, or non-ASCII characters)"
        );
        assert!(!text.contains("admin-line-one-secret"), "{text}");
    }

    for contents in [
        b"admin-file-line-one-secret\nsecond-line-secret\n".as_slice(),
        b"admin-file-line-one-secret\r\nsecond-line-secret\r\n".as_slice(),
    ] {
        let file = TempFile::with("admin-multiline", contents);
        let env = |name: &str| match name {
            "GARMR_ADMIN_TOKEN_FILE" => Some(file.path()),
            other => env_with_secrets(other),
        };

        // Act
        let error = Config::parse(&config_toml("[admin]\n"), env).unwrap_err();

        // Assert
        let text = error.to_string();
        assert_eq!(
            text,
            "invalid config: GARMR_ADMIN_TOKEN must contain only printable ASCII characters \
             (no control bytes, line breaks, or non-ASCII characters)"
        );
        assert!(!text.contains("admin-file-line-one-secret"), "{text}");
        assert!(!text.contains("second-line-secret"), "{text}");
    }
}

#[test]
fn admin_token_with_non_ascii_utf8_is_refused_without_echoing_it() {
    // Arrange: 20 x "é" is 40 UTF-8 bytes (>= 32), so only the ASCII check catches it.
    let token = "é".repeat(20);
    assert_eq!(token.len(), 40);
    let env = |name: &str| match name {
        ADMIN_TOKEN_ENV => Some(token.clone()),
        other => env_with_secrets(other),
    };

    // Act
    let error = Config::parse(&config_toml("[admin]\n"), env).unwrap_err();

    // Assert
    let text = error.to_string();
    assert_eq!(
        text,
        "invalid config: GARMR_ADMIN_TOKEN must contain only printable ASCII characters \
         (no control bytes, line breaks, or non-ASCII characters)"
    );
    assert!(!text.contains('é'), "{text}");
}

#[test]
fn admin_token_with_printable_ascii_is_accepted() {
    // Arrange
    let token = "adm_!#$%&*+-./0123456789:;=?@AZ~";
    assert!(token.len() >= MIN_ADMIN_TOKEN_BYTES);
    let file = TempFile::with("admin-valid", format!("{token}\n").as_bytes());
    let env = |name: &str| match name {
        "GARMR_ADMIN_TOKEN_FILE" => Some(file.path()),
        other => env_with_secrets(other),
    };

    // Act
    let config = Config::parse(&config_toml("[admin]\n"), env).unwrap();

    // Assert
    assert_eq!(config.admin.unwrap().token.expose(), token);
}

#[test]
fn the_admin_api_cannot_share_the_gateway_address() {
    let cases = [
        "listen_addr = \"127.0.0.1:8080\"",
        "listen_addr = \"0.0.0.0:8080\"",
    ];
    for case in cases {
        // Act
        let source = config_toml(&format!("[admin]\n{case}\n"));
        let error = Config::parse(&source, env_with_admin_token).unwrap_err();

        // Assert
        assert_eq!(
            error.to_string(),
            "invalid config: admin.listen_addr must differ from server.listen_addr",
            "{case}"
        );
    }
}

#[test]
fn the_admin_token_is_redacted_from_debug_output() {
    // Act
    let config = Config::parse(&config_toml("[admin]\n"), env_with_admin_token).unwrap();

    // Assert
    let debug = format!("{config:?}");
    assert!(
        !debug.contains(&"t".repeat(MIN_ADMIN_TOKEN_BYTES)),
        "{debug}"
    );
}

#[test]
fn metrics_are_off_without_a_metrics_section() {
    // Act
    let config = Config::parse(&config_toml(""), env_with_secrets).unwrap();

    // Assert
    assert!(config.metrics.is_none());
}

#[test]
fn an_empty_metrics_section_listens_on_loopback_with_no_token_or_member_labels() {
    // Act
    let config = Config::parse(&config_toml("[metrics]\n"), env_with_secrets).unwrap();

    // Assert
    let metrics = config.metrics.unwrap();
    assert_eq!(metrics.listen_addr, "127.0.0.1:9464".parse().unwrap());
    assert!(!metrics.per_developer);
    assert!(metrics.token.is_none());
    assert!(config.deprecations.is_empty());
}

#[test]
fn the_metrics_token_and_member_labels_are_read_when_set() {
    // Arrange
    let token = "m".repeat(MIN_METRICS_TOKEN_BYTES);
    let env = |name: &str| match name {
        METRICS_TOKEN_ENV => Some(token.clone()),
        other => env_with_secrets(other),
    };
    let source = config_toml("[metrics]\nlisten_addr = \"127.0.0.1:9100\"\nper_member = true\n");

    // Act
    let config = Config::parse(&source, env).unwrap();

    // Assert
    let metrics = config.metrics.unwrap();
    assert_eq!(metrics.listen_addr, "127.0.0.1:9100".parse().unwrap());
    assert!(metrics.per_developer);
    assert_eq!(metrics.token.unwrap().expose(), token);
    assert!(config.deprecations.is_empty());
}

#[test]
fn per_developer_still_works_with_one_deprecation_notice() {
    for (setting, expected) in [("true", true), ("false", false)] {
        // Arrange
        let source = config_toml(&format!("[metrics]\nper_developer = {setting}\n"));

        // Act
        let config = Config::parse(&source, env_with_secrets).unwrap();

        // Assert
        assert_eq!(config.metrics.unwrap().per_developer, expected);
        let [notice] = config.deprecations.as_slice() else {
            panic!("{:?}", config.deprecations);
        };
        assert_eq!(notice.rename(), crate::alias::PER_MEMBER);
    }
}

#[test]
fn per_member_and_per_developer_together_are_refused_naming_both() {
    // Arrange
    let source = config_toml("[metrics]\nper_member = true\nper_developer = false\n");

    // Act
    let message = assert_invalid(&source);

    // Assert
    assert_eq!(
        message,
        "invalid config: [metrics] sets both per_member and per_developer (deprecated): keep \
         per_member"
    );
    assert!(!message.contains("duplicate"), "{message}");
}

#[test]
fn a_misspelt_metrics_key_is_listed_without_the_deprecated_one() {
    // Arrange
    let source = config_toml("[metrics]\nper_memberr = true\n");

    // Act
    let error = Config::parse(&source, env_with_secrets).unwrap_err();

    // Assert
    let ConfigError::Parse { message, .. } = error else {
        panic!("{error:?}");
    };
    assert_eq!(
        message,
        "unknown field …, expected one of `listen_addr`, `per_member`, `allow_unauthenticated`"
    );
}

#[test]
fn a_short_metrics_token_is_refused_without_echoing_it() {
    // Arrange
    let env = |name: &str| match name {
        METRICS_TOKEN_ENV => Some("short-metrics-secret".to_string()),
        other => env_with_secrets(other),
    };

    // Act
    let error = Config::parse(&config_toml("[metrics]\n"), env).unwrap_err();

    // Assert
    let text = error.to_string();
    assert!(text.contains(METRICS_TOKEN_ENV), "{text}");
    assert!(!text.contains("short-metrics-secret"), "{text}");
}

#[test]
fn metrics_token_with_control_bytes_is_refused_without_echoing_it() {
    for bad in [
        format!("metrics-secret-nul\x00{}", "m".repeat(20)),
        format!("metrics-secret-esc\x1b{}", "m".repeat(20)),
        format!("metrics-secret-del\x7f{}", "m".repeat(20)),
        format!("metrics-secret-tab\t{}", "m".repeat(20)),
    ] {
        // Arrange
        let env = |name: &str| match name {
            METRICS_TOKEN_ENV => Some(bad.clone()),
            other => env_with_secrets(other),
        };

        // Act
        let error = Config::parse(&config_toml("[metrics]\n"), env).unwrap_err();

        // Assert
        let text = error.to_string();
        assert_eq!(
            text,
            "invalid config: GARMR_METRICS_TOKEN must contain only printable ASCII characters \
             (no control bytes, line breaks, or non-ASCII characters)"
        );
        assert!(!text.contains("metrics-secret-"), "{text}");
    }
}

#[test]
fn metrics_token_with_interior_line_break_is_refused_without_echoing_it() {
    // Arrange: direct env values and multi-line *_FILE mounts
    let lf = format!("metrics-line-one-secret\n{}", "m".repeat(20));
    let crlf = format!("metrics-line-one-secret\r\n{}", "m".repeat(20));
    for bad in [&lf, &crlf] {
        let env = |name: &str| match name {
            METRICS_TOKEN_ENV => Some((*bad).clone()),
            other => env_with_secrets(other),
        };

        // Act
        let error = Config::parse(&config_toml("[metrics]\n"), env).unwrap_err();

        // Assert
        let text = error.to_string();
        assert_eq!(
            text,
            "invalid config: GARMR_METRICS_TOKEN must contain only printable ASCII characters \
             (no control bytes, line breaks, or non-ASCII characters)"
        );
        assert!(!text.contains("metrics-line-one-secret"), "{text}");
    }

    for contents in [
        b"metrics-file-line-one-secret\nsecond-line-secret\n".as_slice(),
        b"metrics-file-line-one-secret\r\nsecond-line-secret\r\n".as_slice(),
    ] {
        let file = TempFile::with("metrics-multiline", contents);
        let env = |name: &str| match name {
            "GARMR_METRICS_TOKEN_FILE" => Some(file.path()),
            other => env_with_secrets(other),
        };

        // Act
        let error = Config::parse(&config_toml("[metrics]\n"), env).unwrap_err();

        // Assert
        let text = error.to_string();
        assert_eq!(
            text,
            "invalid config: GARMR_METRICS_TOKEN must contain only printable ASCII characters \
             (no control bytes, line breaks, or non-ASCII characters)"
        );
        assert!(!text.contains("metrics-file-line-one-secret"), "{text}");
        assert!(!text.contains("second-line-secret"), "{text}");
    }
}

#[test]
fn metrics_token_with_non_ascii_utf8_is_refused_without_echoing_it() {
    // Arrange: 20 x "é" is 40 UTF-8 bytes (>= 32), so only the ASCII check catches it.
    let token = "é".repeat(20);
    assert_eq!(token.len(), 40);
    let env = |name: &str| match name {
        METRICS_TOKEN_ENV => Some(token.clone()),
        other => env_with_secrets(other),
    };

    // Act
    let error = Config::parse(&config_toml("[metrics]\n"), env).unwrap_err();

    // Assert
    let text = error.to_string();
    assert_eq!(
        text,
        "invalid config: GARMR_METRICS_TOKEN must contain only printable ASCII characters \
         (no control bytes, line breaks, or non-ASCII characters)"
    );
    assert!(!text.contains('é'), "{text}");
}

#[test]
fn metrics_token_with_printable_ascii_is_accepted() {
    // Arrange
    let token = "met_!#$%&*+-./0123456789:;=?@AZ~";
    assert!(token.len() >= MIN_METRICS_TOKEN_BYTES);
    let file = TempFile::with("metrics-valid", format!("{token}\n").as_bytes());
    let env = |name: &str| match name {
        "GARMR_METRICS_TOKEN_FILE" => Some(file.path()),
        other => env_with_secrets(other),
    };

    // Act
    let config = Config::parse(&config_toml("[metrics]\n"), env).unwrap();

    // Assert
    assert_eq!(config.metrics.unwrap().token.unwrap().expose(), token);
}

#[test]
fn the_metrics_listener_cannot_share_the_gateway_or_admin_address() {
    for source in [
        config_toml("[metrics]\nlisten_addr = \"127.0.0.1:8080\"\n"),
        config_toml("[metrics]\nlisten_addr = \"0.0.0.0:8080\"\n"),
        config_toml("[admin]\n[metrics]\nlisten_addr = \"127.0.0.1:8081\"\n"),
    ] {
        // Act
        let error = Config::parse(&source, env_with_admin_token).unwrap_err();

        // Assert
        assert!(
            error
                .to_string()
                .contains("metrics.listen_addr must differ"),
            "{source}: {error}"
        );
    }
}

#[test]
fn an_unknown_metrics_setting_is_refused() {
    // Act
    let result = Config::parse(&config_toml("[metrics]\nport = 9464\n"), env_with_secrets);

    // Assert
    assert!(
        matches!(result, Err(ConfigError::Parse { .. })),
        "{result:?}"
    );
}

#[test]
fn metrics_beyond_loopback_need_a_token_or_an_explicit_choice() {
    // Arrange
    let open = config_toml("[metrics]\nlisten_addr = \"0.0.0.0:9464\"\n");
    let chosen =
        config_toml("[metrics]\nlisten_addr = \"0.0.0.0:9464\"\nallow_unauthenticated = true\n");
    let token = "m".repeat(MIN_METRICS_TOKEN_BYTES);
    let with_token = |name: &str| match name {
        METRICS_TOKEN_ENV => Some(token.clone()),
        other => env_with_secrets(other),
    };

    // Act
    let refused = Config::parse(&open, env_with_secrets);
    let allowed = Config::parse(&chosen, env_with_secrets);
    let tokened = Config::parse(&open, with_token);

    // Assert
    let error = refused.unwrap_err().to_string();
    assert!(error.contains("beyond loopback"), "{error}");
    assert!(allowed.unwrap().metrics.unwrap().token.is_none());
    assert!(tokened.unwrap().metrics.unwrap().token.is_some());
}

#[cfg(not(feature = "mcp"))]
#[test]
fn mcp_servers_are_refused_without_the_mcp_feature_and_never_echo_secrets_or_urls() {
    // Arrange
    let source = config_toml(
        "[[mcp_servers]]\n\
         slug = \"search\"\n\
         base_url = \"https://secret-user:secret-pass@mcp.internal/search\"\n\
         credential_env = \"SEARCH_MCP_TOKEN\"\n",
    );

    // Act
    let error = assert_invalid(&source);

    // Assert
    assert!(error.contains("mcp"), "{error}");
    assert!(!error.contains("mcp.internal"), "{error}");
    assert!(!error.contains("secret-user"), "{error}");
    assert!(!error.contains("secret-pass"), "{error}");
    assert!(!error.contains("SEARCH_MCP_TOKEN"), "{error}");
}

#[test]
fn the_listener_limits_default_to_the_accept_loops() {
    // Arrange
    let source = config_toml("");

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(config.listener_limits, crate::accept::Limits::default());
    assert_eq!(config.body_deadline, crate::accept::BODY_DEADLINE);
}

#[test]
fn the_listener_limits_can_be_set_in_server() {
    // Arrange
    let source = config_toml(
        "header_read_timeout_ms = 5000\nmax_connections = 64\nwrite_stall_timeout_ms = 2000\n\
         body_deadline_ms = 120000\n",
    );

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(
        config.listener_limits.header_read_timeout,
        Duration::from_secs(5)
    );
    assert_eq!(config.listener_limits.max_connections, 64);
    assert_eq!(
        config.listener_limits.write_stall_timeout,
        Duration::from_secs(2)
    );
    assert_eq!(config.body_deadline, Duration::from_secs(120));
}

#[test]
fn listener_limits_out_of_range_are_refused() {
    // Arrange, Act
    let cases = [
        "header_read_timeout_ms = 999\n",
        "header_read_timeout_ms = 300001\n",
        "max_connections = 0\n",
        "max_connections = 65537\n",
        "write_stall_timeout_ms = 999\n",
        "write_stall_timeout_ms = 300001\n",
        "body_deadline_ms = 999\n",
        "body_deadline_ms = 3600001\n",
    ]
    .map(|line| assert_invalid(&config_toml(line)));

    // Assert
    assert_eq!(
        cases,
        [
            "invalid config: server.header_read_timeout_ms must be from 1000 to 300000",
            "invalid config: server.header_read_timeout_ms must be from 1000 to 300000",
            "invalid config: server.max_connections must be from 1 to 65536",
            "invalid config: server.max_connections must be from 1 to 65536",
            "invalid config: server.write_stall_timeout_ms must be from 1000 to 300000",
            "invalid config: server.write_stall_timeout_ms must be from 1000 to 300000",
            "invalid config: server.body_deadline_ms must be from 1000 to 3600000",
            "invalid config: server.body_deadline_ms must be from 1000 to 3600000",
        ]
        .map(String::from)
    );
}
