//! The example config shipped in the repo must stay valid.

use garmr::{
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    provider::{UpstreamAuth, WireFormat},
};

const EXAMPLE: &str = "config/gateway.example.toml";
/// First line of the commented-out `[[providers]]` example.
const PROVIDERS_EXAMPLE: &str = "# [[providers]]";

fn env(name: &str) -> Option<String> {
    match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-example".to_string()),
        DATABASE_URL_ENV => Some("postgres://garmr@localhost/garmr".to_string()),
        "OLLAMA_API_KEY" => Some("ollama-example".to_string()),
        _ => None,
    }
}

/// `source` with the `[[providers]]` example uncommented: the run of `# `
/// lines starting at [`PROVIDERS_EXAMPLE`].
fn with_providers_example(source: &str) -> String {
    let mut in_example = false;
    source
        .lines()
        .map(|line| {
            in_example = line == PROVIDERS_EXAMPLE || (in_example && line.starts_with("# "));
            if in_example {
                line.trim_start_matches("# ")
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn example_config_parses() {
    // Arrange
    let source = std::fs::read_to_string(EXAMPLE).unwrap();

    // Act
    let config = Config::parse(&source, env).unwrap();

    // Assert
    assert_eq!(config.listen_addr.to_string(), "127.0.0.1:8080");
    assert!(config.database().expect("durable").migrate_on_start);
    assert!(config.providers.is_empty());
}

#[test]
fn the_example_providers_entry_parses_once_uncommented() {
    // Arrange
    let source = std::fs::read_to_string(EXAMPLE).unwrap();
    let uncommented = with_providers_example(&source);
    assert!(
        uncommented.contains("\n[[providers]]\n"),
        "the example has no {PROVIDERS_EXAMPLE} block"
    );

    // Act
    let config = Config::parse(&uncommented, env).unwrap();

    // Assert
    let [ollama] = config.providers.as_slice() else {
        panic!("{:?}", config.providers);
    };
    assert_eq!(ollama.slug, "ollama");
    assert_eq!(ollama.upstream.format, WireFormat::OpenAiChat);
    assert!(
        matches!(&ollama.upstream.auth, UpstreamAuth::Bearer(key) if key.expose() == "ollama-example")
    );
    assert!(ollama.quirks.ollama_names);
    assert!(ollama.models.contains_key("llama3.1:latest"));
}
