//! The example config shipped in the repo must stay valid.

use garmr::config::{ANTHROPIC_API_KEY_ENV, Config};

#[test]
fn example_config_parses() {
    let source = std::fs::read_to_string("config/gateway.example.toml").unwrap();

    let config = Config::parse(&source, |name| {
        (name == ANTHROPIC_API_KEY_ENV).then(|| "sk-ant-example".to_string())
    })
    .unwrap();

    assert_eq!(config.listen_addr.to_string(), "127.0.0.1:8080");
    assert!(
        !config.keys.is_empty(),
        "the example shows at least one key"
    );
}
