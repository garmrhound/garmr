//! The gateway config: `[metrics] per_developer` and the `[upstream]` table
//! are read with a notice; the starter and the shipped examples use neither.

use std::{
    net::TcpListener,
    path::Path,
    process::{Command, Output},
};

use garmr::{
    alias::{PER_MEMBER, UPSTREAM_TABLE},
    cli::{check::check, init::STARTER_CONFIG},
    config::{ALLOW_EPHEMERAL_ENV, ANTHROPIC_API_KEY_ENV, Config, ConfigError, DATABASE_URL_ENV},
};

use super::{common::coverage, empty_dir, env, logged_notices, old_name_in, temp_file};

const ANTHROPIC_KEY: &str = "sk-ant-alias-secret";
const DATABASE_URL: &str = "postgres://garmr:alias-secret@db.internal/garmr?sslmode=verify-full";

fn config_toml(extra: &str) -> String {
    format!("[server]\nlisten_addr = \"127.0.0.1:8080\"\n{extra}")
}

fn secrets() -> impl Fn(&str) -> Option<String> {
    env(&[
        (ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY),
        (DATABASE_URL_ENV, DATABASE_URL),
    ])
}

fn parse(extra: &str) -> Result<Config, ConfigError> {
    Config::parse(&config_toml(extra), secrets())
}

const ANTHROPIC_ENTRY: &str = "[[providers]]\nslug = \"anthropic\"\n\
     format = \"anthropic_messages\"\nbase_url = \"https://api.anthropic.com\"\n\
     api_key_env = \"ANTHROPIC_API_KEY\"\ncatalog = \"anthropic\"\n";

#[test]
fn per_developer_still_works_and_gives_exactly_one_notice() {
    // Act
    let config = parse("[metrics]\nper_developer = true\n").unwrap();

    // Assert
    assert!(config.metrics.unwrap().per_developer);
    let renames: Vec<_> = config.deprecations.iter().map(|d| d.rename()).collect();
    assert_eq!(renames, [PER_MEMBER]);
}

#[test]
fn per_member_works_and_gives_no_notice() {
    // Act
    let config = parse("[metrics]\nper_member = true\n").unwrap();

    // Assert
    assert!(config.metrics.unwrap().per_developer);
    assert!(config.deprecations.is_empty());
}

#[test]
fn both_metrics_keys_are_refused_naming_both_and_not_as_a_duplicate_field() {
    // Act
    let error = parse("[metrics]\nper_member = true\nper_developer = true\n").unwrap_err();

    // Assert
    let ConfigError::Invalid(message) = &error else {
        panic!("{error:?}");
    };
    assert!(message.contains("per_member"), "{message}");
    assert!(message.contains("per_developer"), "{message}");
    assert!(!message.contains("duplicate field"), "{message}");
}

#[test]
fn an_upstream_table_works_and_gives_exactly_one_notice() {
    // Act
    let config = parse("[upstream]\nbase_url = \"http://localhost:9999\"\n").unwrap();

    // Assert
    assert_eq!(
        config.upstream.unwrap().base_url.as_str(),
        "http://localhost:9999/"
    );
    let renames: Vec<_> = config.deprecations.iter().map(|d| d.rename()).collect();
    assert_eq!(renames, [UPSTREAM_TABLE]);
}

#[test]
fn an_empty_upstream_header_is_deprecated_too() {
    // Act
    let config = parse("[upstream]\n").unwrap();

    // Assert
    assert!(config.upstream.is_some());
    let renames: Vec<_> = config.deprecations.iter().map(|d| d.rename()).collect();
    assert_eq!(renames, [UPSTREAM_TABLE]);
}

#[test]
fn an_anthropic_entry_and_the_key_alone_give_no_notice() {
    // Act
    let entry = parse(ANTHROPIC_ENTRY).unwrap();
    let key_alone = parse("").unwrap();
    let no_file = Config::load_from(None, secrets()).unwrap();

    // Assert
    for config in [entry, key_alone, no_file] {
        assert!(config.upstream.is_some());
        assert!(config.deprecations.is_empty(), "{:?}", config.deprecations);
    }
}

#[test]
fn an_upstream_table_beside_an_anthropic_entry_is_refused() {
    // Act
    let error = parse(&format!("[upstream]\n{ANTHROPIC_ENTRY}")).unwrap_err();

    // Assert
    assert_eq!(
        error.to_string(),
        "invalid config: providers[0] (anthropic): the anthropic provider is also set by \
         [upstream] (deprecated); keep the [[providers]] entry"
    );
}

#[test]
fn a_typo_in_metrics_lists_the_current_names_only() {
    // Act
    let error = parse("[metrics]\nper_memberr = true\n").unwrap_err();

    // Assert
    let ConfigError::Parse { message, .. } = error else {
        panic!("{error:?}");
    };
    assert!(message.contains("`per_member`"), "{message}");
    assert!(!message.contains("per_developer"), "{message}");
}

#[test]
fn a_typo_at_the_top_level_does_not_offer_the_upstream_table() {
    // Act
    let error = parse("[sever]\n").unwrap_err();

    // Assert
    let ConfigError::Parse { message, .. } = error else {
        panic!("{error:?}");
    };
    assert!(message.contains("`providers`"), "{message}");
    assert!(!message.contains("upstream"), "{message}");
}

#[test]
fn check_lists_each_notice_under_warnings_and_no_other_old_name() {
    // Arrange
    let path = temp_file("[upstream]\n\n[metrics]\nper_developer = true\n");

    // Act
    let report = check(Some(&path), secrets(), |_: &Path| Ok(false)).unwrap();

    // Assert
    let text = report.to_string();
    let warnings = text
        .split("\nwarnings\n")
        .nth(1)
        .expect("a warnings section");
    assert_eq!(
        warnings
            .lines()
            .filter(|line| line.contains("is deprecated"))
            .count(),
        2,
        "{warnings}"
    );
    assert_eq!(old_name_in(&text), None, "{text}");
}

#[test]
fn check_of_a_file_with_current_names_prints_no_notice_and_no_old_name() {
    // Arrange
    let path = temp_file(&format!(
        "{ANTHROPIC_ENTRY}\n[metrics]\nper_member = true\n"
    ));

    // Act
    let report = check(Some(&path), secrets(), |_: &Path| Ok(false)).unwrap();

    // Assert
    let text = report.to_string();
    assert!(!text.contains("deprecated"), "{text}");
    assert_eq!(old_name_in(&text), None, "{text}");
}

#[test]
fn the_starter_config_uses_no_old_name_and_parses_without_a_notice() {
    // Act
    let config = Config::parse(STARTER_CONFIG, secrets()).unwrap();

    // Assert
    assert_eq!(old_name_in(STARTER_CONFIG), None);
    assert!(config.deprecations.is_empty());
}

#[test]
fn init_prints_and_writes_no_old_name() {
    // Arrange
    let dir = empty_dir();

    // Act
    let output = Command::new(env!("CARGO_BIN_EXE_garmr"))
        .arg("init")
        .current_dir(&dir)
        .env_clear()
        .envs(coverage::llvm_profile_file())
        .output()
        .unwrap();

    // Assert
    assert!(output.status.success());
    let shown = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(old_name_in(&shown), None, "{shown}");
    assert_eq!(
        old_name_in(&std::fs::read_to_string(dir.join("garmr.toml")).unwrap()),
        None
    );
}

/// Starts the real binary on `config`, in memory, on a port that is taken, so
/// it stops at the bind with its start-up log written. `secrets` is the whole
/// environment besides the config path and the listen address.
fn start_with(config: &str, secrets: &[(&str, &str)]) -> Output {
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = taken.local_addr().unwrap().to_string();
    let path = temp_file(config);
    Command::new(env!("CARGO_BIN_EXE_garmr"))
        .env_clear()
        .envs(coverage::llvm_profile_file())
        .env("GARMR_CONFIG", &path)
        .env(ALLOW_EPHEMERAL_ENV, "1")
        .env("GARMR_LISTEN_ADDR", address)
        .envs(secrets.iter().copied())
        .output()
        .unwrap()
}

/// [`start_with`] holding the Anthropic key alone.
fn start_on_a_taken_port(config: &str) -> Output {
    start_with(config, &[(ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY)])
}

#[test]
fn the_binary_logs_each_config_notice_once_at_startup() {
    // Act
    let output = start_on_a_taken_port(
        "[upstream]\n\n[metrics]\nper_developer = true\nlisten_addr = \"127.0.0.1:0\"\n",
    );

    // Assert
    assert_eq!(
        logged_notices(&output.stdout),
        ["[upstream]", "[metrics] per_developer"]
    );
}

#[test]
fn the_binary_logs_no_notice_for_a_config_with_current_names() {
    // Act
    let output = start_on_a_taken_port(&format!(
        "{ANTHROPIC_ENTRY}\n[metrics]\nper_member = true\nlisten_addr = \"127.0.0.1:0\"\n"
    ));

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("config file loaded"), "{stdout}");
    assert!(logged_notices(&output.stdout).is_empty(), "{stdout}");
    assert!(!stdout.contains("is deprecated"), "{stdout}");
}

#[test]
fn help_describes_member_budgets_and_uses_no_old_name() {
    // Act
    let output = Command::new(env!("CARGO_BIN_EXE_garmr"))
        .arg("help")
        .env_clear()
        .envs(coverage::llvm_profile_file())
        .output()
        .unwrap();

    // Assert
    assert!(output.status.success());
    let shown = String::from_utf8_lossy(&output.stdout);
    assert!(shown.contains("per-member and per-team budgets"), "{shown}");
    assert_eq!(old_name_in(&shown), None, "{shown}");
}

#[test]
fn the_warning_for_a_missing_anthropic_provider_names_the_providers_entry_not_upstream() {
    // Arrange: an OpenAI provider alone, so /v1/messages has nowhere to go
    let config = "[[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
         base_url = \"https://api.openai.com/v1\"\napi_key_env = \"OPENAI_API_KEY\"\n\
         catalog = \"openai\"\n";

    // Act
    let output = start_with(config, &[("OPENAI_API_KEY", "sk-openai-alias-secret")]);

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("no anthropic provider is configured"),
        "{stdout}"
    );
    assert!(
        stdout.contains("`anthropic` [[providers]] entry"),
        "{stdout}"
    );
    assert_eq!(old_name_in(&stdout), None, "{stdout}");
}
