//! `[aliases]`: the config's own checks. The registry's (a target's model
//! listed by its provider, no alias reusing a listed name) are in
//! `provider/alias_tests.rs`.

use crate::config::{
    AliasConfig, AliasTarget, Config, MAX_ALIAS_TARGETS,
    tests::{config_toml, env_with_secrets},
};

/// OpenAI on its catalog and a local Ollama listing `llama3.1:latest`,
/// then `aliases`.
fn source(aliases: &str) -> String {
    config_toml(&format!(
        "[[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
         base_url = \"https://api.openai.com/v1\"\ncatalog = \"openai\"\napi_key_env = \"OPENAI_KEY\"\n\
         [[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:11434/v1\"\nquirks = [\"ollama\"]\n\
         [providers.models.\"llama3.1:latest\"]\ninput_usd_per_mtok = \"0\"\n\
         output_usd_per_mtok = \"0\"\ncontext_window = 131072\nmax_output_tokens = 8192\n\
         {aliases}"
    ))
}

fn env(name: &str) -> Option<String> {
    match name {
        "OPENAI_KEY" => Some("sk-test".to_owned()),
        _ => env_with_secrets(name),
    }
}

fn parse(aliases: &str) -> Config {
    Config::parse(&source(aliases), env).unwrap()
}

fn refused(aliases: &str) -> String {
    match Config::parse(&source(aliases), env) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("expected the config to be refused"),
    }
}

fn target(provider: &str, model: &str) -> AliasTarget {
    AliasTarget {
        provider: provider.to_owned(),
        model: model.to_owned(),
    }
}

#[test]
fn a_config_without_aliases_has_none() {
    // Arrange, Act
    let config = parse("");

    // Assert
    assert!(config.aliases.is_empty());
}

#[test]
fn an_alias_keeps_its_targets_in_order_and_splits_each_at_the_first_colon() {
    // Arrange
    let aliases = "[aliases]\nchat = [\"ollama:llama3.1:latest\", \"openai:gpt-6-luna\"]\n";

    // Act
    let config = parse(aliases);

    // Assert
    assert_eq!(
        config.aliases,
        vec![AliasConfig {
            name: "chat".to_owned(),
            targets: vec![
                target("ollama", "llama3.1:latest"),
                target("openai", "gpt-6-luna"),
            ],
        }]
    );
    assert!(!config.aliases[0].is_pinned());
}

#[test]
fn an_alias_with_one_target_is_pinned() {
    // Arrange
    let aliases = "[aliases]\n\"openai/fast\" = [\"openai:gpt-6-luna\"]\n";

    // Act
    let config = parse(aliases);

    // Assert
    assert_eq!(config.aliases[0].name, "openai/fast");
    assert!(config.aliases[0].is_pinned());
}

#[test]
fn aliases_come_sorted_by_name() {
    // Arrange
    let aliases = "[aliases]\nzeta = [\"openai:gpt-6-luna\"]\nalpha = [\"openai:gpt-6-sol\"]\n";

    // Act
    let names: Vec<_> = parse(aliases)
        .aliases
        .into_iter()
        .map(|alias| alias.name)
        .collect();

    // Assert
    assert_eq!(names, ["alpha", "zeta"]);
}

#[test]
fn an_alias_name_that_is_not_a_model_name_is_refused_without_echoing_it() {
    // Arrange
    let aliases = "[aliases]\n\"bad name!\" = [\"openai:gpt-6-luna\"]\n";

    // Act
    let message = refused(aliases);

    // Assert
    assert!(
        message.contains("an alias name must be a model name"),
        "{message}"
    );
    assert!(!message.contains("bad name"), "{message}");
}

#[test]
fn an_alias_with_no_targets_is_refused() {
    let message = refused("[aliases]\nchat = []\n");
    assert!(
        message.contains("[aliases] chat: needs at least one target"),
        "{message}"
    );
}

#[test]
fn an_alias_with_too_many_targets_is_refused() {
    // Arrange
    let targets = [
        "gpt-6-luna",
        "gpt-6-sol",
        "gpt-6-astra",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
    ]
    .map(|model| format!("\"openai:{model}\""))
    .join(", ");
    assert_eq!(targets.matches("openai:").count(), MAX_ALIAS_TARGETS + 1);

    // Act
    let message = refused(&format!("[aliases]\nchat = [{targets}]\n"));

    // Assert
    assert!(
        message.contains(&format!("has more than {MAX_ALIAS_TARGETS} targets")),
        "{message}"
    );
}

#[test]
fn a_target_without_a_provider_is_refused() {
    let message = refused("[aliases]\nchat = [\"gpt-6-luna\"]\n");
    assert!(
        message.contains("each target is \"<provider slug>:<model>\""),
        "{message}"
    );
}

#[test]
fn a_target_naming_an_unconfigured_provider_is_refused() {
    let message = refused("[aliases]\nchat = [\"vertex:gpt-6-luna\"]\n");
    assert!(
        message.contains("a target names no configured provider"),
        "{message}"
    );
}

#[test]
fn a_target_at_anthropic_is_refused_until_milestone_8() {
    let message = refused("[aliases]\nclaude = [\"anthropic:claude-haiku-5-5\"]\n");
    assert!(message.contains("until milestone 8"), "{message}");
}

#[test]
fn a_target_whose_model_is_not_a_model_name_is_refused() {
    for target in ["openai:", "openai:has space"] {
        let message = refused(&format!("[aliases]\nchat = [\"{target}\"]\n"));
        assert!(
            message.contains("a target's model is not a model name"),
            "{message}"
        );
    }
}

#[test]
fn a_target_listed_twice_is_refused() {
    let message = refused("[aliases]\nchat = [\"openai:gpt-6-luna\", \"openai:gpt-6-luna\"]\n");
    assert!(message.contains("a target is listed twice"), "{message}");
}

#[test]
fn an_aliases_table_with_a_non_list_value_is_a_parse_error() {
    // Arrange
    let source = source("[aliases]\nchat = \"openai:gpt-6-luna\"\n");

    // Act
    let result = Config::parse(&source, env);

    // Assert
    assert!(
        matches!(result, Err(crate::config::ConfigError::Parse { .. })),
        "{result:?}"
    );
}
