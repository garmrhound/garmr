//! `server.single_port`: the admin API and metrics on the gateway's
//! listener.

use super::*;
use crate::config::tests::{DB_URL, env_with_secrets};

const ADMIN_TOKEN: &str = "0123456789abcdef0123456789abcdef";
const METRICS_TOKEN: &str = "metrics-0123456789abcdef-0123456789";

/// The required secrets plus the admin and metrics tokens.
fn env_with_tokens(name: &str) -> Option<String> {
    match name {
        ADMIN_TOKEN_ENV => Some(ADMIN_TOKEN.to_string()),
        METRICS_TOKEN_ENV => Some(METRICS_TOKEN.to_string()),
        other => env_with_secrets(other),
    }
}

/// The required secrets and the admin token, no metrics token.
fn env_without_metrics_token(name: &str) -> Option<String> {
    (name != METRICS_TOKEN_ENV)
        .then(|| env_with_tokens(name))
        .flatten()
}

fn single_port(listen_addr: &str, extra: &str) -> String {
    format!("[server]\nlisten_addr = \"{listen_addr}\"\nsingle_port = true\n{extra}")
}

fn invalid_message(result: Result<Config, ConfigError>) -> String {
    match result {
        Err(error @ ConfigError::Invalid(_)) => error.to_string(),
        other => panic!("expected Invalid, got {other:?}"),
    }
}

#[test]
fn single_port_is_off_by_default() {
    // Arrange
    let source = "[server]\nlisten_addr = \"127.0.0.1:8080\"\n[admin]\n[metrics]\n";

    // Act
    let config = Config::parse(source, env_with_tokens).unwrap();

    // Assert
    assert!(!config.single_port);
    assert_eq!(
        config.admin.unwrap().listen_addr,
        DEFAULT_ADMIN_LISTEN_ADDR,
        "the admin API keeps its own listener"
    );
    assert_eq!(
        config.metrics.unwrap().listen_addr,
        DEFAULT_METRICS_LISTEN_ADDR
    );
}

#[test]
fn single_port_serves_the_admin_api_and_metrics_at_the_gateway_address() {
    // Arrange
    let source = single_port("127.0.0.1:8080", "[admin]\n[metrics]\n");

    // Act
    let config = Config::parse(&source, env_with_tokens).unwrap();

    // Assert
    assert!(config.single_port);
    let gateway: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    assert_eq!(config.listen_addr, gateway);
    assert_eq!(config.admin.unwrap().listen_addr, gateway);
    assert_eq!(config.metrics.unwrap().listen_addr, gateway);
}

#[test]
fn single_port_follows_the_gateway_address_from_the_environment() {
    // Arrange: no listen_addr in the file; GARMR_LISTEN_ADDR and PORT set it.
    let source = "[server]\nsingle_port = true\n[admin]\n[metrics]\n";
    let env = |name: &str| match name {
        LISTEN_ADDR_ENV => Some("0.0.0.0:8080".to_string()),
        PORT_ENV => Some("9000".to_string()),
        other => env_with_tokens(other),
    };

    // Act
    let config = Config::parse(source, env).unwrap();

    // Assert
    let gateway: SocketAddr = "0.0.0.0:9000".parse().unwrap();
    assert_eq!(config.listen_addr, gateway);
    assert_eq!(config.admin.unwrap().listen_addr, gateway);
    assert_eq!(config.metrics.unwrap().listen_addr, gateway);
}

#[test]
fn a_server_section_needs_no_listen_addr() {
    // Act
    let config = Config::parse("[server]\nsingle_port = false\n", env_with_secrets).unwrap();

    // Assert
    assert!(!config.single_port);
    assert_eq!(config.listen_addr, DEFAULT_LISTEN_ADDR);
}

#[test]
fn single_port_refuses_a_separate_admin_address() {
    // Arrange
    let source = single_port(
        "127.0.0.1:8080",
        "[admin]\nlisten_addr = \"127.0.0.1:8081\"\n",
    );

    // Act
    let message = invalid_message(Config::parse(&source, env_with_tokens));

    // Assert
    assert_eq!(
        message,
        "invalid config: admin.listen_addr can't be set with server.single_port = true: the \
         admin API is served on the gateway's listener (remove one of them)"
    );
}

#[test]
fn single_port_refuses_a_separate_metrics_address() {
    // Arrange: even the gateway's own address is a separate setting.
    for addr in ["127.0.0.1:9464", "127.0.0.1:8080"] {
        let source = single_port(
            "127.0.0.1:8080",
            &format!("[metrics]\nlisten_addr = \"{addr}\"\n"),
        );

        // Act
        let message = invalid_message(Config::parse(&source, env_with_tokens));

        // Assert
        assert_eq!(
            message,
            "invalid config: metrics.listen_addr can't be set with server.single_port = true: \
             metrics are served on the gateway's listener (remove one of them)",
            "{addr}"
        );
    }
}

#[test]
fn single_port_metrics_beyond_loopback_need_a_token_or_an_explicit_choice() {
    // Arrange
    let open = single_port("0.0.0.0:8080", "[metrics]\n");
    let allowed = single_port("0.0.0.0:8080", "[metrics]\nallow_unauthenticated = true\n");

    // Act
    let refused = invalid_message(Config::parse(&open, env_without_metrics_token));
    let tokened = Config::parse(&open, env_with_tokens).unwrap();
    let allowed = Config::parse(&allowed, env_without_metrics_token).unwrap();

    // Assert
    assert!(refused.contains("beyond loopback"), "{refused}");
    assert!(tokened.metrics.unwrap().token.is_some());
    assert!(allowed.metrics.unwrap().token.is_none());
}

#[test]
fn single_port_admin_still_needs_its_token_and_a_database() {
    // Arrange
    let source = single_port("127.0.0.1:8080", "[admin]\n");
    let no_token = |name: &str| {
        (name != ADMIN_TOKEN_ENV)
            .then(|| env_with_tokens(name))
            .flatten()
    };
    let no_database = |name: &str| match name {
        DATABASE_URL_ENV => None,
        ALLOW_EPHEMERAL_ENV => Some("1".to_string()),
        other => env_with_tokens(other),
    };

    // Act
    let without_token = Config::parse(&source, no_token).unwrap_err().to_string();
    let without_database = invalid_message(Config::parse(&source, no_database));

    // Assert
    assert!(without_token.contains(ADMIN_TOKEN_ENV), "{without_token}");
    assert!(
        without_database.contains("[admin] needs a database"),
        "{without_database}"
    );
    assert!(!without_token.contains(DB_URL));
}

#[test]
fn single_port_must_be_a_boolean() {
    // Act
    let result = Config::parse("[server]\nsingle_port = \"yes\"\n", env_with_secrets);

    // Assert
    assert!(
        matches!(result, Err(ConfigError::Parse { .. })),
        "{result:?}"
    );
}
