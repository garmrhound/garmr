//! `unlisted_models`: whether an OpenAI Chat model no provider lists is
//! refused (the default) or forwarded to one provider.

use crate::{
    config::{
        Config,
        tests::{assert_invalid, config_toml, env_with_secrets},
    },
    provider::UnlistedModels,
};

/// OpenAI on its built-in catalog, with `extra` lines in its table.
fn openai(slug: &str, extra: &str) -> String {
    format!(
        "[[providers]]\nslug = \"{slug}\"\nformat = \"openai_chat\"\n\
         base_url = \"https://api.openai.com/v1\"\ncatalog = \"openai\"\n{extra}\n"
    )
}

const DEFAULT_MODEL: &str = "default_model = { input_usd_per_mtok = \"0\", \
                             output_usd_per_mtok = \"0\", context_window = 8192, \
                             max_output_tokens = 1024 }";

#[test]
fn unlisted_models_are_refused_by_default() {
    // Arrange
    let source = config_toml(&openai("openai", ""));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(config.providers[0].unlisted_models, UnlistedModels::Refuse);
}

#[test]
fn one_openai_chat_provider_may_forward_unlisted_models() {
    // Arrange
    let source = config_toml(&openai("openai", "unlisted_models = \"forward\""));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(config.providers[0].unlisted_models, UnlistedModels::Forward);
}

#[test]
fn refuse_may_be_written_out() {
    // Arrange
    let source = config_toml(&openai("openai", "unlisted_models = \"refuse\""));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(config.providers[0].unlisted_models, UnlistedModels::Refuse);
}

#[test]
fn a_second_provider_forwarding_unlisted_models_is_refused() {
    // Arrange
    let source = config_toml(&format!(
        "{}{}",
        openai("openai", "unlisted_models = \"forward\""),
        "[[providers]]\nslug = \"vllm\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:8000/v1\"\nunlisted_models = \"forward\"\n"
    ));
    let source = format!("{source}{DEFAULT_MODEL}\n");

    // Act
    let message = assert_invalid(&source);

    // Assert
    assert_eq!(
        message,
        "invalid config: providers[1] (vllm): unlisted_models = \"forward\" is already set on \
         providers[0] (openai); only one provider may take unlisted models"
    );
}

#[test]
fn the_anthropic_entry_takes_no_unlisted_models_setting() {
    for value in ["forward", "refuse"] {
        // Arrange
        let source = config_toml(&format!(
            "[[providers]]\nslug = \"anthropic\"\nformat = \"anthropic_messages\"\n\
             base_url = \"https://proxy.internal/anthropic\"\nunlisted_models = \"{value}\"\n"
        ));

        // Act
        let message = assert_invalid(&source);

        // Assert
        assert_eq!(
            message,
            "invalid config: providers[0] (anthropic): unlisted_models is for openai_chat \
             providers; an unpriced Claude model follows the org's on_unpriced_model"
        );
    }
}

#[test]
fn a_config_priced_provider_forwarding_unlisted_models_needs_a_default_model() {
    // Arrange: without one, Garmr couldn't cap an unlisted model's output.
    let source = config_toml(
        "[[providers]]\nslug = \"vllm\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:8000/v1\"\nunlisted_models = \"forward\"\n\
         [providers.models.\"qwen3\"]\ninput_usd_per_mtok = \"0\"\noutput_usd_per_mtok = \"0\"\n\
         context_window = 8192\nmax_output_tokens = 1024\n",
    );

    // Act
    let message = assert_invalid(&source);

    // Assert
    assert_eq!(
        message,
        "invalid config: providers[0] (vllm): unlisted_models = \"forward\" on a provider priced \
         in its config needs a default_model, to price and cap the models it forwards"
    );
}

#[test]
fn a_config_priced_provider_with_a_default_model_may_forward() {
    // Arrange
    let source = config_toml(&format!(
        "[[providers]]\nslug = \"vllm\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:8000/v1\"\nunlisted_models = \"forward\"\n{DEFAULT_MODEL}\n"
    ));

    // Act
    let config = Config::parse(&source, env_with_secrets).unwrap();

    // Assert
    assert_eq!(config.providers[0].unlisted_models, UnlistedModels::Forward);
}

#[test]
fn an_unknown_unlisted_models_value_is_refused() {
    // Arrange
    let source = config_toml(&openai("openai", "unlisted_models = \"fallback\""));

    // Act
    let result = Config::parse(&source, env_with_secrets);

    // Assert
    assert!(result.is_err());
}
