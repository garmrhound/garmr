use std::collections::HashMap;

use super::*;
use crate::config::{ALLOW_EPHEMERAL_ENV, ANTHROPIC_API_KEY_ENV};

const ANTHROPIC_KEY: &str = "sk-ant-secret-value-1";
const OLLAMA_KEY: &str = "ollama-secret-value-2";
const DATABASE_URL: &str =
    "postgres://garmr:db-secret-value-3@db.internal/garmr?sslmode=verify-full";
const PINNED_DEV_KEY: &str =
    "sk-garmr-00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

const TWO_PROVIDERS: &str = r#"
[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "https://api.anthropic.com"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"

[[providers]]
slug = "ollama"
format = "openai_chat"
base_url = "http://127.0.0.1:11434/v1"
api_key_env = "OLLAMA_API_KEY"
quirks = ["ollama"]
[providers.models."llama3.1:latest"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 131072
max_output_tokens = 8192
[providers.models."qwen3:8b"]
input_usd_per_mtok = "0.10"
output_usd_per_mtok = "0.20"
context_window = 32768
max_output_tokens = 4096
"#;

const FORWARDING: &str = r#"
[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
catalog = "openai"
unlisted_models = "forward"
"#;

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    move |name| map.get(name).cloned()
}

fn secrets() -> Vec<(&'static str, &'static str)> {
    vec![
        (ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY),
        ("OLLAMA_API_KEY", OLLAMA_KEY),
        (DATABASE_URL_ENV, DATABASE_URL),
    ]
}

/// `text` written to a fresh file in the temp directory.
fn file(text: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("garmr-check-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("garmr.toml");
    std::fs::write(&path, text).unwrap();
    path
}

fn no_default_file(_: &Path) -> Result<bool, ConfigError> {
    Ok(false)
}

fn route<'a>(report: &'a CheckReport, model: &str) -> &'a RouteRow {
    report
        .routes
        .iter()
        .find(|row| row.model == model)
        .unwrap_or_else(|| panic!("no route for {model}: {:?}", report.routes))
}

#[test]
fn a_two_provider_config_prints_each_model_with_its_provider_and_price_source() {
    // Arrange
    let path = file(TWO_PROVIDERS);

    // Act
    let report = check(Some(&path), env(&secrets()), no_default_file).unwrap();

    // Assert
    let anthropic_catalog = crate::pricing::Catalog::built_in().unwrap();
    let catalog = format!("catalog {}", anthropic_catalog.version());
    assert_eq!(
        route(&report, "claude-fable-5-1"),
        &RouteRow {
            endpoint: "/v1/messages",
            model: "claude-fable-5-1".to_owned(),
            provider: "anthropic".to_owned(),
            prices: catalog.clone(),
        }
    );
    for model in ["llama3.1:latest", "qwen3:8b"] {
        assert_eq!(
            route(&report, model),
            &RouteRow {
                endpoint: "/v1/chat/completions",
                model: model.to_owned(),
                provider: "ollama".to_owned(),
                prices: "config".to_owned(),
            }
        );
    }
    assert_eq!(
        report.providers,
        vec![
            ProviderRow {
                slug: "anthropic".to_owned(),
                format: "anthropic_messages",
                key: "x-api-key".to_owned(),
                prices: catalog,
            },
            ProviderRow {
                slug: "ollama".to_owned(),
                format: "openai_chat",
                key: "authorization".to_owned(),
                prices: "config".to_owned(),
            },
        ]
    );
    assert!(report.store.starts_with("durable"), "{}", report.store);
    assert_eq!(report.config_file.as_deref(), Some(path.as_path()));
}

#[test]
fn routes_are_sorted_by_endpoint_then_model_and_listed_once() {
    // Arrange
    let path = file(TWO_PROVIDERS);

    // Act
    let report = check(Some(&path), env(&secrets()), no_default_file).unwrap();

    // Assert
    let keys: Vec<_> = report
        .routes
        .iter()
        .map(|row| (row.endpoint, row.model.as_str()))
        .collect();
    let mut sorted = keys.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(keys, sorted);
}

#[test]
fn the_printed_report_never_holds_a_secret_value_or_a_base_url() {
    // Arrange
    let path = file(TWO_PROVIDERS);

    // Act
    let text = check(Some(&path), env(&secrets()), no_default_file)
        .unwrap()
        .to_string();

    // Assert
    for secret in [ANTHROPIC_KEY, OLLAMA_KEY, DATABASE_URL, "db-secret-value-3"] {
        assert!(!text.contains(secret), "printed {secret}:\n{text}");
    }
    for url in ["https://api.anthropic.com", "127.0.0.1:11434"] {
        assert!(!text.contains(url), "printed {url}:\n{text}");
    }
    assert!(text.starts_with("configuration is valid\n"), "{text}");
    assert!(text.contains("claude-fable-5-1"), "{text}");
    assert!(text.contains("llama3.1:latest"), "{text}");
}

#[test]
fn the_printed_routing_table_aligns_its_columns() {
    // Arrange
    let path = file(TWO_PROVIDERS);

    // Act
    let text = check(Some(&path), env(&secrets()), no_default_file)
        .unwrap()
        .to_string();

    // Assert
    let routes = text.split("\nroutes\n").nth(1).unwrap();
    let header = routes.lines().next().unwrap();
    assert!(header.starts_with("  ENDPOINT"), "{header}");
    let column = header.find("PROVIDER").unwrap();
    let llama = routes
        .lines()
        .find(|line| line.contains("llama3.1:latest"))
        .unwrap();
    assert_eq!(
        &llama[column..column + "ollama".len()],
        "ollama",
        "{routes}"
    );
}

#[test]
fn a_forwarding_provider_gets_a_row_for_unlisted_models() {
    // Arrange
    let path = file(FORWARDING);
    let env = env(&[
        ("OPENAI_API_KEY", "sk-openai"),
        (DATABASE_URL_ENV, DATABASE_URL),
    ]);

    // Act
    let report = check(Some(&path), env, no_default_file).unwrap();

    // Assert
    let last = report.routes.last().unwrap();
    assert_eq!(last.model, UNLISTED_MODELS);
    assert_eq!(last.provider, "openai");
    assert!(
        last.prices.starts_with("forward: unpriced"),
        "{}",
        last.prices
    );
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("no anthropic provider"))
    );
}

#[test]
fn an_invalid_config_is_an_error_that_echoes_no_value() {
    // Arrange
    let path = file("[server]\nlisten_addr = \"sk-ant-pasted-key\"\n");

    // Act
    let error = check(Some(&path), env(&secrets()), no_default_file).unwrap_err();

    // Assert
    let message = format!("{error:#}");
    assert!(message.contains("invalid configuration"), "{message}");
    assert!(!message.contains("sk-ant-pasted-key"), "{message}");
}

#[test]
fn a_missing_provider_key_is_named_but_never_shown() {
    // Arrange
    let path = file(TWO_PROVIDERS);
    let env = env(&[
        (ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY),
        (DATABASE_URL_ENV, DATABASE_URL),
    ]);

    // Act
    let error = check(Some(&path), env, no_default_file).unwrap_err();

    // Assert
    let message = format!("{error:#}");
    assert!(message.contains("OLLAMA_API_KEY"), "{message}");
    assert!(!message.contains(ANTHROPIC_KEY), "{message}");
}

#[test]
fn a_missing_file_is_an_error() {
    // Arrange
    let path = std::env::temp_dir().join(format!("garmr-check-{}.toml", uuid::Uuid::new_v4()));

    // Act
    let error = check(Some(&path), env(&secrets()), no_default_file).unwrap_err();

    // Assert
    assert!(
        format!("{error:#}").contains("cannot read config file"),
        "{error:#}"
    );
}

#[test]
fn the_report_counts_the_open_files_the_caps_could_need() {
    // Arrange: two per gateway connection, one per metrics connection on a
    // listener of its own, none extra when metrics share the gateway's.
    let ephemeral = || env(&[("GARMR_ALLOW_EPHEMERAL", "1")]);
    let defaults = file("");
    let own_metrics =
        file("[server]\nmax_connections = 100\n[metrics]\nlisten_addr = \"127.0.0.1:9090\"\n");
    let shared_metrics = file("[server]\nmax_connections = 100\nsingle_port = true\n[metrics]\n");

    // Act
    let default_report = check(Some(&defaults), ephemeral(), no_default_file).unwrap();
    let own_report = check(Some(&own_metrics), ephemeral(), no_default_file).unwrap();
    let shared_report = check(Some(&shared_metrics), ephemeral(), no_default_file).unwrap();

    // Assert
    let other = crate::accept::OTHER_OPEN_FILES;
    assert_eq!(default_report.open_files_at_caps, 2 * 512 + 1 + other);
    assert_eq!(own_report.open_files_at_caps, 3 * 100 + 2 + other);
    assert_eq!(shared_report.open_files_at_caps, 2 * 100 + 1 + other);
    assert!(
        !default_report
            .warnings
            .iter()
            .any(|warning| warning.contains("RLIMIT_NOFILE")),
        "check itself never reads the process's limit: {:?}",
        default_report.warnings
    );
}

#[test]
fn a_durable_report_counts_the_stores_connections_with_and_without_admin() {
    // Arrange: the same listener caps, a pool of 10, then [admin] on its own
    // listener, which adds that listener and the admin API's pool.
    let token = "t".repeat(32);
    let durable_env = || {
        env(&[
            (DATABASE_URL_ENV, DATABASE_URL),
            (crate::config::ADMIN_TOKEN_ENV, token.as_str()),
        ])
    };
    let no_admin = file("[server]\nmax_connections = 100\n[database]\nmax_connections = 10\n");
    let with_admin = file(
        "[server]\nmax_connections = 100\n[database]\nmax_connections = 10\n\
         [admin]\nlisten_addr = \"127.0.0.1:8081\"\n",
    );

    // Act
    let no_admin_report = check(Some(&no_admin), durable_env(), no_default_file).unwrap();
    let admin_report = check(Some(&with_admin), durable_env(), no_default_file).unwrap();

    // Assert
    let other = crate::accept::OTHER_OPEN_FILES;
    let listeners_no_admin = 2 * 100 + 1;
    let listeners_admin = 3 * 100 + 2;
    assert_eq!(
        no_admin_report.open_files_at_caps,
        listeners_no_admin + u64::from(crate::store::connections_at_most(10, false)) + other
    );
    assert_eq!(
        admin_report.open_files_at_caps,
        listeners_admin + u64::from(crate::store::connections_at_most(10, true)) + other
    );
    assert!(
        crate::store::connections_at_most(10, true) > crate::store::connections_at_most(10, false),
        "[admin] adds the admin API's pool"
    );
    assert!(
        crate::store::connections_at_most(10, false) > 10,
        "the store's own pools count beside the gateway's"
    );
}

#[test]
fn no_file_and_no_keys_is_valid_ephemeral_with_no_routes() {
    // Act
    let report = check(None, env(&[]), no_default_file).unwrap();

    // Assert
    assert_eq!(report.config_file, None);
    assert!(report.store.starts_with("ephemeral"), "{}", report.store);
    assert!(
        report.keys.contains("generated at startup"),
        "{}",
        report.keys
    );
    assert!(report.providers.is_empty() && report.routes.is_empty());
    assert!(report.warnings.iter().any(|w| w.contains("no provider")));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("lost on restart"))
    );
    let text = report.to_string();
    assert!(text.contains("none (every setting defaulted)"), "{text}");
}

#[test]
fn a_pinned_dev_key_is_reported_by_name_only() {
    // Act
    let report = check(
        None,
        env(&[
            ("GARMR_DEV_KEY", PINNED_DEV_KEY),
            ("GARMR_DEV_DAILY_USD", "2.50"),
        ]),
        no_default_file,
    )
    .unwrap();

    // Assert
    let text = report.to_string();
    assert!(
        text.contains("the dev key from GARMR_DEV_KEY, daily cap $2.50"),
        "{text}"
    );
    assert!(!text.contains(PINNED_DEV_KEY), "{text}");
}

#[test]
fn a_malformed_dev_key_is_refused_without_echoing_it() {
    // Act
    let error = check(
        None,
        env(&[("GARMR_DEV_KEY", "hand-made-key")]),
        no_default_file,
    )
    .unwrap_err();

    // Assert
    let message = format!("{error:#}");
    assert!(message.contains("invalid ephemeral settings"), "{message}");
    assert!(!message.contains("hand-made-key"), "{message}");
}

#[test]
fn ephemeral_settings_are_refused_in_durable_mode() {
    // Act
    let error = check(
        None,
        env(&[
            (DATABASE_URL_ENV, DATABASE_URL),
            ("GARMR_DEV_DAILY_USD", "1"),
        ]),
        no_default_file,
    )
    .unwrap_err();

    // Assert
    assert!(
        format!("{error:#}").contains("GARMR_DEV_DAILY_USD"),
        "{error:#}"
    );
}

// `sslmode` spelled out, so the verdict doesn't depend on `PGSSLMODE` in the
// process's environment.
const UNVERIFIED_DATABASE_URL: &str =
    "postgres://garmr:db-secret-value-4@db.internal/garmr?sslmode=prefer";
const DATABASE_OPT_OUT: &str = "[database]\nallow_insecure_tls = true\n";

fn tls_warnings(report: &CheckReport) -> Vec<&str> {
    report
        .warnings
        .iter()
        .map(String::as_str)
        .filter(|warning| warning.contains("verified TLS"))
        .collect()
}

#[test]
fn a_remote_database_without_verified_tls_is_an_error_that_echoes_no_part_of_the_url() {
    // Arrange
    let path = file("");
    let env = env(&[(DATABASE_URL_ENV, UNVERIFIED_DATABASE_URL)]);

    // Act
    let error = check(Some(&path), env, no_default_file).unwrap_err();

    // Assert
    let message = format!("{error:#}");
    assert!(message.contains("invalid configuration"), "{message}");
    assert!(message.contains("verified TLS"), "{message}");
    assert!(message.contains("allow_insecure_tls"), "{message}");
    for part in ["db-secret-value-4", "db.internal"] {
        assert!(!message.contains(part), "{message}");
    }
}

#[test]
fn a_database_url_that_cannot_be_read_is_an_error_even_with_the_opt_out() {
    for extra in ["", DATABASE_OPT_OUT] {
        // Arrange: a typo for `verify-full` on a remote host.
        let path = file(extra);
        let url = "postgres://garmr:db-secret-value-5@db.internal/garmr?sslmode=verify_full";
        let env = env(&[(DATABASE_URL_ENV, url)]);

        // Act
        let error = check(Some(&path), env, no_default_file).unwrap_err();

        // Assert
        let message = format!("{error:#}");
        assert!(message.contains("invalid configuration"), "{message}");
        assert!(
            message.contains("not a valid Postgres connection URL"),
            "{message}"
        );
        for part in ["db-secret-value-5", "db.internal", "verify_full"] {
            assert!(!message.contains(part), "{message}");
        }
    }
}

#[test]
fn the_opt_out_lets_the_check_pass_and_warns_that_the_database_link_is_unprotected() {
    // Arrange
    let path = file(DATABASE_OPT_OUT);
    let env = env(&[(DATABASE_URL_ENV, UNVERIFIED_DATABASE_URL)]);

    // Act
    let report = check(Some(&path), env, no_default_file).unwrap();

    // Assert
    let warnings = tls_warnings(&report);
    assert_eq!(warnings.len(), 1, "{:?}", report.warnings);
    assert!(warnings[0].contains("allow_insecure_tls"), "{warnings:?}");
    let text = report.to_string();
    for part in ["db-secret-value-4", "db.internal"] {
        assert!(!text.contains(part), "{text}");
    }
}

#[test]
fn a_verified_or_local_database_gets_no_tls_warning_even_with_the_opt_out() {
    for (extra, url) in [
        ("", DATABASE_URL),
        (DATABASE_OPT_OUT, DATABASE_URL),
        (DATABASE_OPT_OUT, "postgres://garmr@127.0.0.1/garmr"),
    ] {
        // Arrange
        let path = file(extra);

        // Act
        let report = check(
            Some(&path),
            env(&[(DATABASE_URL_ENV, url)]),
            no_default_file,
        )
        .unwrap();

        // Assert
        assert!(tls_warnings(&report).is_empty(), "{:?}", report.warnings);
    }
}

#[test]
fn a_seed_file_in_memory_is_validated_and_counted() {
    // Arrange
    let seed = std::fs::read_to_string("config/seed.example.toml").unwrap();
    let seed_path = file(&seed);
    let seed_var = seed_path.to_str().unwrap();

    // Act
    let report = check(
        None,
        env(&[("GARMR_SEED_FILE", seed_var), (ALLOW_EPHEMERAL_ENV, "1")]),
        no_default_file,
    )
    .unwrap();

    // Assert
    assert!(
        report.keys.contains("loaded into memory"),
        "{}",
        report.keys
    );
    assert!(report.keys.contains("1 orgs"), "{}", report.keys);
}

/// A seed file that spells a member and a policy with the old names.
const OLD_NAMES_SEED: &str = "[[orgs]]\nslug = \"acme\"\nname = \"Acme\"\n\
     [[teams]]\norg = \"acme\"\nslug = \"payments\"\nname = \"Payments\"\n\
     [[developers]]\norg = \"acme\"\nslug = \"alice\"\ndisplay_name = \"Alice\"\n\
     [[memberships]]\norg = \"acme\"\nteam = \"payments\"\nmember = \"alice\"\n\
     [[policies]]\norg = \"acme\"\non_unknown_model = \"charge_reservation\"\n";

fn deprecation_warnings(report: &CheckReport) -> Vec<&str> {
    report
        .warnings
        .iter()
        .map(String::as_str)
        .filter(|warning| warning.contains("is deprecated"))
        .collect()
}

#[test]
fn a_seed_file_in_memory_lists_its_notices_under_warnings() {
    // Arrange
    let seed_path = file(OLD_NAMES_SEED);
    let seed_var = seed_path.to_str().unwrap();

    // Act
    let report = check(
        None,
        env(&[("GARMR_SEED_FILE", seed_var), (ALLOW_EPHEMERAL_ENV, "1")]),
        no_default_file,
    )
    .unwrap();

    // Assert
    assert_eq!(
        deprecation_warnings(&report),
        [
            "[[developers]] is deprecated: use [[members]] (the old name is read until Garmr 1.0)",
            "on_unknown_model is deprecated: use on_unpriced_model (the old name is read until \
             Garmr 1.0)",
            "the value charge_reservation is deprecated: use hold_estimate (the old name is read \
             until Garmr 1.0)",
        ]
    );
}

#[test]
fn a_durable_seed_file_lists_its_notices_under_warnings() {
    // Arrange
    let seed_path = file(OLD_NAMES_SEED);
    let config = file(&format!(
        "{TWO_PROVIDERS}\n[database]\nseed_file = {:?}\n",
        seed_path.to_str().unwrap()
    ));

    // Act
    let report = check(Some(&config), env(&secrets()), no_default_file).unwrap();

    // Assert
    assert!(report.store.starts_with("durable"), "{}", report.store);
    assert_eq!(
        deprecation_warnings(&report).len(),
        3,
        "{:?}",
        report.warnings
    );
}

#[test]
fn config_notices_come_before_seed_notices() {
    // Arrange
    let seed_path = file(OLD_NAMES_SEED);
    let config = file(&format!(
        "{TWO_PROVIDERS}\n[metrics]\nper_developer = true\n\n[database]\nseed_file = {:?}\n",
        seed_path.to_str().unwrap()
    ));

    // Act
    let report = check(Some(&config), env(&secrets()), no_default_file).unwrap();

    // Assert
    let notices = deprecation_warnings(&report);
    assert_eq!(notices.len(), 4, "{notices:?}");
    assert!(
        notices[0].starts_with("[metrics] per_developer"),
        "{notices:?}"
    );
    assert!(notices[1].starts_with("[[developers]]"), "{notices:?}");
}

#[test]
fn a_seed_file_with_current_names_gives_no_notice() {
    // Arrange
    let seed = std::fs::read_to_string("config/seed.example.toml").unwrap();
    let seed_path = file(&seed);
    let seed_var = seed_path.to_str().unwrap();

    // Act
    let report = check(
        None,
        env(&[("GARMR_SEED_FILE", seed_var), (ALLOW_EPHEMERAL_ENV, "1")]),
        no_default_file,
    )
    .unwrap();

    // Assert
    assert_eq!(deprecation_warnings(&report), Vec::<&str>::new());
}

#[test]
fn a_broken_seed_file_is_an_error() {
    // Arrange
    let seed_path = file("[[orgs]]\nslug = 7\n");
    let seed_var = seed_path.to_str().unwrap();

    // Act
    let error = check(
        None,
        env(&[("GARMR_SEED_FILE", seed_var), (ALLOW_EPHEMERAL_ENV, "1")]),
        no_default_file,
    )
    .unwrap_err();

    // Assert
    assert!(
        format!("{error:#}").contains("invalid seed file"),
        "{error:#}"
    );
}

#[test]
fn without_a_flag_the_file_comes_from_the_environment_and_the_old_name_warns() {
    // Arrange
    let path = file(TWO_PROVIDERS);
    let mut pairs = secrets();
    pairs.push(("GATEWAY_CONFIG", path.to_str().unwrap()));

    // Act
    let report = check(None, env(&pairs), no_default_file).unwrap();

    // Assert
    assert_eq!(report.config_file.as_deref(), Some(path.as_path()));
    assert!(
        report
            .warnings
            .iter()
            .any(|w| w.contains("GATEWAY_CONFIG is deprecated")),
        "{:?}",
        report.warnings
    );
}

#[test]
fn each_deprecated_config_name_is_listed_once_under_warnings() {
    // Arrange: both old names the config still reads.
    let path = file("[upstream]\n\n[metrics]\nper_developer = true\n");

    // Act
    let report = check(Some(&path), env(&secrets()), no_default_file).unwrap();

    // Assert
    let notices: Vec<_> = report
        .warnings
        .iter()
        .filter(|warning| warning.contains("is deprecated"))
        .collect();
    assert_eq!(
        notices,
        [
            "[upstream] is deprecated: use a [[providers]] entry with slug = \"anthropic\" (the \
             old name is read until Garmr 1.0)",
            "[metrics] per_developer is deprecated: use [metrics] per_member (the old name is \
             read until Garmr 1.0)",
        ]
    );
    let text = report.to_string();
    assert!(text.contains("\nwarnings\n"), "{text}");
    assert!(text.contains("  - [upstream] is deprecated"), "{text}");
}

#[test]
fn a_config_with_only_current_names_prints_no_notice_and_no_old_name() {
    // Arrange
    let path = file(&format!("{TWO_PROVIDERS}\n[metrics]\nper_member = true\n"));

    // Act
    let report = check(Some(&path), env(&secrets()), no_default_file).unwrap();

    // Assert
    let text = report.to_string();
    assert!(report.warnings.is_empty(), "{:?}", report.warnings);
    for old in ["developer", "upstream", "deprecated", "on_unknown_model"] {
        assert!(!text.contains(old), "{old}: {text}");
    }
}

#[test]
fn the_key_alone_and_an_anthropic_entry_warn_of_nothing_deprecated() {
    // Arrange
    let entry = file(TWO_PROVIDERS);

    // Act
    let entry = check(Some(&entry), env(&secrets()), no_default_file).unwrap();
    let key_alone = check(None, env(&secrets()), no_default_file).unwrap();

    // Assert
    for report in [entry, key_alone] {
        assert!(
            report.warnings.iter().all(|w| !w.contains("deprecated")),
            "{:?}",
            report.warnings
        );
    }
}

#[test]
fn the_report_states_the_listener_limits_from_server() {
    // Arrange
    let defaults = file("");
    let custom = file(
        "[server]\nheader_read_timeout_ms = 5000\nmax_connections = 100\nbody_deadline_ms = 30000\n",
    );

    // Act
    let ephemeral = || env(&[("GARMR_ALLOW_EPHEMERAL", "1")]);
    let default_report = check(Some(&defaults), ephemeral(), no_default_file).unwrap();
    let custom_report = check(Some(&custom), ephemeral(), no_default_file).unwrap();

    // Assert
    assert_eq!(
        default_report.limits,
        "HTTP/1.1 only; headers within 10 s; at most 512 connections per listener; \
         a response unread for 30 s closes its connection; \
         request bodies within 60 s on the gateway's routes"
    );
    assert!(
        custom_report.limits.contains("headers within 5 s"),
        "{}",
        custom_report.limits
    );
    assert!(
        custom_report.limits.contains("at most 100 connections"),
        "{}",
        custom_report.limits
    );
    assert!(
        custom_report.limits.contains("bodies within 30 s"),
        "{}",
        custom_report.limits
    );
    let printed = custom_report.to_string();
    assert!(printed.contains("limits       HTTP/1.1 only"), "{printed}");
}

#[test]
fn the_store_line_says_whether_two_zone_strict_is_on_and_on_warns_about_older_gateways() {
    // Arrange
    let on = file("[database]\ntwo_zone_strict = true\n");
    let off = file("");
    let env_of = || env(&[(DATABASE_URL_ENV, DATABASE_URL)]);

    // Act
    let report_on = check(Some(&on), env_of(), no_default_file).unwrap();
    let report_off = check(Some(&off), env_of(), no_default_file).unwrap();

    // Assert
    assert!(
        report_on.store.contains("two_zone_strict on"),
        "{}",
        report_on.store
    );
    let warned = |report: &CheckReport| {
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("two_zone_strict"))
    };
    assert!(warned(&report_on), "{:?}", report_on.warnings);
    assert!(
        report_off.store.contains("two_zone_strict off"),
        "{}",
        report_off.store
    );
    assert!(!warned(&report_off), "{:?}", report_off.warnings);
}

#[test]
fn the_store_line_says_whether_decision_storage_is_on() {
    // Arrange: the default, a retention with [admin], and one without it.
    let token = "t".repeat(32);
    let default = file("");
    let on = file(
        "[admin]\nlisten_addr = \"127.0.0.1:8081\"\n[database]\ndecision_retention_days = 7\n",
    );
    let no_admin = file("[database]\ndecision_retention_days = 7\n");
    let env_of = || {
        env(&[
            (DATABASE_URL_ENV, DATABASE_URL),
            (crate::config::ADMIN_TOKEN_ENV, token.as_str()),
        ])
    };

    // Act
    let default = check(Some(&default), env_of(), no_default_file).unwrap();
    let on = check(Some(&on), env_of(), no_default_file).unwrap();
    let no_admin = check(Some(&no_admin), env_of(), no_default_file).unwrap();

    // Assert
    assert!(
        default
            .store
            .contains("decision storage off (decision_retention_days = 0, the default)"),
        "{}",
        default.store
    );
    assert!(
        on.store
            .contains("decision storage on: each request's decisions kept 7 days"),
        "{}",
        on.store
    );
    assert!(
        no_admin.store.contains(
            "decision storage off: decision_retention_days is set but there is no [admin]"
        ),
        "{}",
        no_admin.store
    );
}

#[test]
fn an_alias_whose_target_its_provider_does_not_list_fails_the_check() {
    // Arrange: `ollama` lists `llama3.1:latest`, not `gpt-6-luna`.
    let path = file(&format!(
        "{TWO_PROVIDERS}\n[aliases]\nchat = [\"ollama:gpt-6-luna\"]\n"
    ));

    // Act
    let error = check(Some(&path), env(&secrets()), no_default_file).unwrap_err();

    // Assert
    assert_eq!(
        format!("{error:#}"),
        "cannot set up the providers: [aliases] chat: a target's model is not one its provider \
         lists"
    );
}

#[test]
fn a_valid_alias_passes_the_check() {
    // Arrange
    let path = file(&format!(
        "{TWO_PROVIDERS}\n[aliases]\nlocal = [\"ollama:llama3.1:latest\", \"ollama:qwen3:8b\"]\n"
    ));

    // Act
    let report = check(Some(&path), env(&secrets()), no_default_file);

    // Assert: the alias has a row naming its targets in order.
    let report = report.expect("valid");
    let row = report
        .routes
        .iter()
        .find(|row| row.model == "local")
        .expect("the alias's row");
    assert_eq!(row.endpoint, "/v1/chat/completions");
    assert_eq!(row.provider, "ollama");
    assert_eq!(
        row.prices,
        "alias: ollama:llama3.1:latest, then ollama:qwen3:8b"
    );
}

#[cfg(feature = "mcp")]
#[test]
fn check_lists_declared_mcp_servers_without_printing_base_urls_or_secrets() {
    // Arrange
    const MCP_SECRET: &str = "mcp-super-secret-value-42";
    let path = file(&format!(
        "{TWO_PROVIDERS}\n\
         [[mcp_servers]]\n\
         slug = \"search\"\n\
         base_url = \"https://mcp-search.internal/v1\"\n\
         credential_env = \"SEARCH_MCP_TOKEN\"\n\
         trusted = true\n\n\
         [[mcp_servers]]\n\
         slug = \"files\"\n\
         base_url = \"http://mcp-files.internal:8080/mcp\"\n\
         allow_cleartext = true\n"
    ));
    let mut vars = secrets();
    vars.push(("SEARCH_MCP_TOKEN", MCP_SECRET));

    // Act
    let report = check(Some(&path), env(&vars), no_default_file).unwrap();
    let text = report.to_string();

    // Assert: output lists slug, trusted flag, and credential presence.
    assert_eq!(
        report.mcp_servers,
        vec![
            McpServerRow {
                slug: "search".to_owned(),
                trusted: true,
                credential: "configured",
            },
            McpServerRow {
                slug: "files".to_owned(),
                trusted: false,
                credential: "none",
            },
        ]
    );
    assert!(text.contains("mcp servers"), "{text}");
    assert!(text.contains("search"), "{text}");
    assert!(text.contains("files"), "{text}");
    assert!(text.contains("true"), "{text}");
    assert!(text.contains("false"), "{text}");
    assert!(text.contains("configured"), "{text}");
    // Assert: output NEVER contains any base URL or secret value.
    for forbidden in [
        MCP_SECRET,
        "https://mcp-search.internal/v1",
        "mcp-search.internal",
        "http://mcp-files.internal:8080/mcp",
        "mcp-files.internal",
    ] {
        assert!(!text.contains(forbidden), "printed {forbidden}:\n{text}");
    }
    // Assert: cleartext remote MCP server emits a warning without echoing its URL.
    assert!(
        report
            .warnings
            .iter()
            .any(|warning| warning.contains("files") && warning.contains("plain http")),
        "{:?}",
        report.warnings
    );
}

#[cfg(feature = "mcp")]
fn mcp_seed(server: &str, resource_uri: &str) -> String {
    format!(
        "[[orgs]]\n\
         slug = \"acme\"\n\
         name = \"Acme\"\n\n\
         [[mcp_grants]]\n\
         org = \"acme\"\n\
         scope = \"org\"\n\
         server = \"{server}\"\n\
         kind = \"resource\"\n\
         name = \"{resource_uri}\"\n"
    )
}

#[cfg(feature = "mcp")]
#[test]
fn a_durable_seed_mcp_grant_for_an_undeclared_server_is_refused_without_echoing_secrets_or_uris() {
    // Arrange
    const MCP_SECRET: &str = "mcp-durable-secret-99";
    const RESOURCE_URI: &str = "https://docs.internal/private/roadmap-secret";
    let seed_path = file(&mcp_seed("ghost-mcp", RESOURCE_URI));
    let config_path = file(&format!(
        "{TWO_PROVIDERS}\n\
         [database]\n\
         seed_file = {:?}\n\n\
         [[mcp_servers]]\n\
         slug = \"search\"\n\
         base_url = \"https://mcp-search.internal/v1\"\n\
         credential_env = \"SEARCH_MCP_TOKEN\"\n",
        seed_path.to_str().unwrap()
    ));
    let mut vars = secrets();
    vars.push(("SEARCH_MCP_TOKEN", MCP_SECRET));

    // Act
    let error = check(Some(&config_path), env(&vars), no_default_file).unwrap_err();

    // Assert
    let message = format!("{error:#}");
    assert!(message.contains("ghost-mcp"), "{message}");
    assert!(message.contains("[[mcp_servers]]"), "{message}");
    for forbidden in [
        MCP_SECRET,
        "mcp-search.internal",
        RESOURCE_URI,
        "roadmap-secret",
        DATABASE_URL,
    ] {
        assert!(
            !message.contains(forbidden),
            "echoed {forbidden}: {message}"
        );
    }
}

#[cfg(feature = "mcp")]
#[test]
fn an_ephemeral_seed_mcp_grant_for_an_undeclared_server_is_refused_without_echoing_secrets_or_uris()
{
    // Arrange
    const MCP_SECRET: &str = "mcp-ephemeral-secret-88";
    const RESOURCE_URI: &str = "https://docs.internal/private/ephemeral-uri";
    let seed_path = file(&mcp_seed("missing-srv", RESOURCE_URI));
    let config_path = file(
        "[[mcp_servers]]\n\
         slug = \"search\"\n\
         base_url = \"https://mcp-search.internal/v1\"\n\
         credential_env = \"SEARCH_MCP_TOKEN\"\n",
    );
    let vars = [
        ("GARMR_SEED_FILE", seed_path.to_str().unwrap()),
        (ALLOW_EPHEMERAL_ENV, "1"),
        ("SEARCH_MCP_TOKEN", MCP_SECRET),
    ];

    // Act
    let error = check(Some(&config_path), env(&vars), no_default_file).unwrap_err();

    // Assert
    let message = format!("{error:#}");
    assert!(message.contains("missing-srv"), "{message}");
    assert!(message.contains("[[mcp_servers]]"), "{message}");
    for forbidden in [
        MCP_SECRET,
        "mcp-search.internal",
        RESOURCE_URI,
        "ephemeral-uri",
    ] {
        assert!(
            !message.contains(forbidden),
            "echoed {forbidden}: {message}"
        );
    }
}

#[cfg(feature = "mcp")]
#[test]
fn a_seed_mcp_grant_for_a_declared_server_passes_check_in_durable_and_ephemeral_modes() {
    // Arrange
    const MCP_SECRET: &str = "mcp-declared-secret-77";
    let seed_path = file(&mcp_seed("search", "https://docs.internal/public/guide"));
    let durable_config = file(&format!(
        "{TWO_PROVIDERS}\n\
         [database]\n\
         seed_file = {:?}\n\n\
         [[mcp_servers]]\n\
         slug = \"search\"\n\
         base_url = \"https://mcp-search.internal/v1\"\n\
         credential_env = \"SEARCH_MCP_TOKEN\"\n",
        seed_path.to_str().unwrap()
    ));
    let ephemeral_config = file(
        "[[mcp_servers]]\n\
         slug = \"search\"\n\
         base_url = \"https://mcp-search.internal/v1\"\n\
         credential_env = \"SEARCH_MCP_TOKEN\"\n",
    );
    let mut durable_vars = secrets();
    durable_vars.push(("SEARCH_MCP_TOKEN", MCP_SECRET));
    let ephemeral_vars = [
        ("GARMR_SEED_FILE", seed_path.to_str().unwrap()),
        (ALLOW_EPHEMERAL_ENV, "1"),
        ("SEARCH_MCP_TOKEN", MCP_SECRET),
    ];

    // Act
    let durable = check(Some(&durable_config), env(&durable_vars), no_default_file).unwrap();
    let ephemeral = check(
        Some(&ephemeral_config),
        env(&ephemeral_vars),
        no_default_file,
    )
    .unwrap();

    // Assert
    assert_eq!(durable.mcp_servers.len(), 1);
    assert_eq!(durable.mcp_servers[0].slug, "search");
    assert_eq!(ephemeral.mcp_servers.len(), 1);
    assert_eq!(ephemeral.mcp_servers[0].slug, "search");
}

#[cfg(feature = "mcp")]
#[test]
fn check_warns_only_for_cleartext_remote_mcp_servers_without_echoing_urls_or_secrets() {
    // Arrange
    const SECURE_SECRET: &str = "mcp-cleartext-secure-55";
    const PLAIN_SECRET: &str = "mcp-cleartext-plain-56";
    let path = file(
        "[[mcp_servers]]\n\
         slug = \"secure\"\n\
         base_url = \"https://mcp-secure.internal/v1\"\n\
         credential_env = \"SECURE_MCP_TOKEN\"\n\n\
         [[mcp_servers]]\n\
         slug = \"loopback\"\n\
         base_url = \"http://127.0.0.1:9001/mcp\"\n\n\
         [[mcp_servers]]\n\
         slug = \"remote-plain\"\n\
         base_url = \"http://mcp-plain.internal:8080/mcp\"\n\
         credential_env = \"PLAIN_MCP_TOKEN\"\n\
         allow_cleartext = true\n",
    );
    let vars = [
        (ALLOW_EPHEMERAL_ENV, "1"),
        ("SECURE_MCP_TOKEN", SECURE_SECRET),
        ("PLAIN_MCP_TOKEN", PLAIN_SECRET),
    ];

    // Act
    let report = check(Some(&path), env(&vars), no_default_file).unwrap();
    let text = report.to_string();

    // Assert: only `remote-plain` emits a plain-http warning.
    let cleartext_warnings: Vec<&str> = report
        .warnings
        .iter()
        .map(String::as_str)
        .filter(|warning| warning.contains("plain http"))
        .collect();
    assert_eq!(cleartext_warnings.len(), 1, "{:?}", report.warnings);
    assert!(
        cleartext_warnings[0].contains("remote-plain"),
        "{cleartext_warnings:?}"
    );
    assert!(
        !cleartext_warnings[0].contains("secure") && !cleartext_warnings[0].contains("loopback"),
        "{cleartext_warnings:?}"
    );
    for forbidden in [
        SECURE_SECRET,
        PLAIN_SECRET,
        "mcp-secure.internal",
        "127.0.0.1:9001",
        "mcp-plain.internal",
    ] {
        assert!(!text.contains(forbidden), "printed {forbidden}:\n{text}");
    }
}
