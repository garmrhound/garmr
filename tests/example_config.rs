//! The example config shipped in the repo must stay valid.

use garmr::config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV};

#[test]
fn example_config_parses() {
    // Arrange
    let source = std::fs::read_to_string("config/gateway.example.toml").unwrap();

    // Act
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-example".to_string()),
        DATABASE_URL_ENV => Some("postgres://garmr@localhost/garmr".to_string()),
        _ => None,
    })
    .unwrap();

    // Assert
    assert_eq!(config.listen_addr.to_string(), "127.0.0.1:8080");
    assert!(config.database.migrate_on_start);
}
