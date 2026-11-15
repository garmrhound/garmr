//! Routing OpenAI Chat models no provider lists (`unlisted_models`).

use super::*;
use crate::config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV};

const LLAMA: &str = "llama3.1:latest";

/// Anthropic, a config-priced Ollama listing [`LLAMA`], and OpenAI on its
/// catalog with `openai_extra` in its table.
fn providers(openai_extra: &str) -> Providers {
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
         [[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:11434/v1\"\n\
         [providers.models.\"{LLAMA}\"]\ninput_usd_per_mtok = \"0\"\n\
         output_usd_per_mtok = \"0\"\ncontext_window = 8192\nmax_output_tokens = 1024\n\
         [[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
         base_url = \"https://api.openai.com/v1\"\ncatalog = \"openai\"\n{openai_extra}\n"
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .unwrap();
    Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap()
}

fn chat(providers: &Providers, model: &str) -> Option<String> {
    providers
        .route(WireFormat::OpenAiChat, model)
        .map(|provider| provider.slug().to_owned())
}

#[test]
fn listed_models_route_as_before_when_a_provider_forwards() {
    // Arrange
    let providers = providers("unlisted_models = \"forward\"");

    // Act + Assert
    assert_eq!(chat(&providers, LLAMA).as_deref(), Some("ollama"));
    assert_eq!(chat(&providers, "gpt-6-luna").as_deref(), Some("openai"));
    assert_eq!(
        providers.forward().map(Provider::slug),
        Some("openai"),
        "the forward provider"
    );
}

#[test]
fn an_unlisted_model_goes_to_the_forward_provider() {
    // Arrange
    let providers = providers("unlisted_models = \"forward\"");

    // Act + Assert: a Claude-looking name is just another unlisted name.
    for model in ["gpt-5.4-nano", "llama3.1", "claude-sonnet-5-5"] {
        assert_eq!(
            chat(&providers, model).as_deref(),
            Some("openai"),
            "{model}"
        );
    }
    assert_eq!(
        providers
            .route(WireFormat::AnthropicMessages, "gpt-5.4-nano")
            .map(Provider::slug),
        Some(ANTHROPIC),
        "/v1/messages never forwards"
    );
}

#[test]
fn without_a_forward_provider_an_unlisted_model_routes_nowhere() {
    // Arrange
    let providers = providers("");

    // Act + Assert
    assert!(providers.forward().is_none());
    assert_eq!(chat(&providers, "gpt-5.4-nano"), None);
}

#[test]
fn a_name_no_provider_could_list_is_never_forwarded() {
    // Arrange
    let providers = providers("unlisted_models = \"forward\"");
    let overlong = "m".repeat(model_name::MAX_MODEL_LEN + 1);

    // Act + Assert
    for model in ["", "invalid", "two words", "gpt\n", overlong.as_str()] {
        assert_eq!(chat(&providers, model), None, "{model:?}");
    }
}

#[test]
fn the_registry_refuses_forwarding_the_config_would_refuse() {
    // Arrange: hand-built, past the config's checks.
    let source = "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
                  [[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
                  base_url = \"https://api.openai.com/v1\"\ncatalog = \"openai\"\n\
                  unlisted_models = \"forward\"\n";
    let config = Config::parse(source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .unwrap();
    let openai = config.providers[0].clone();
    let twice = vec![
        openai.clone(),
        ProviderConfig {
            slug: "openai-us".to_owned(),
            catalog: None,
            default_model: Some(ModelConfig {
                input_usd_per_mtok: crate::money::Micros::ZERO,
                output_usd_per_mtok: crate::money::Micros::ZERO,
                context_window: 10,
                max_output_tokens: 10,
            }),
            ..openai.clone()
        },
    ];
    let unpriceable = vec![ProviderConfig {
        catalog: None,
        ..openai
    }];

    // Act
    let twice = Providers::from_config(config.upstream.as_ref(), &twice)
        .err()
        .unwrap();
    let unpriceable = Providers::from_config(config.upstream.as_ref(), &unpriceable)
        .err()
        .unwrap();

    // Assert
    assert_eq!(
        twice.to_string(),
        "provider openai-us: only one provider may forward unlisted models"
    );
    assert_eq!(
        unpriceable.to_string(),
        "provider openai: forwarding unlisted models needs a catalog or a default_model"
    );
}

fn routed(providers: &Providers, model: &str) -> Option<(String, bool)> {
    providers
        .route_chat(model)
        .map(|routed| (routed.provider.slug().to_owned(), routed.forwarded))
}

#[test]
fn only_a_name_no_provider_lists_is_marked_forwarded() {
    // Arrange
    let forwarding = providers("unlisted_models = \"forward\"");
    let refusing = providers("");

    // Act + Assert: a listed model is never forwarded, even on a forwarder.
    assert_eq!(
        routed(&forwarding, "gpt-6-luna"),
        Some(("openai".into(), false))
    );
    assert_eq!(routed(&forwarding, LLAMA), Some(("ollama".into(), false)));
    assert_eq!(
        routed(&forwarding, "gpt-5.4-nano"),
        Some(("openai".into(), true))
    );
    assert_eq!(
        routed(&refusing, "gpt-6-luna"),
        Some(("openai".into(), false))
    );
    assert_eq!(routed(&refusing, "gpt-5.4-nano"), None);
}

#[test]
fn a_dated_snapshot_of_a_catalog_model_routes_as_that_model() {
    // Arrange
    let forwarding = providers("unlisted_models = \"forward\"");
    let refusing = providers("");

    // Act + Assert
    for providers in [&forwarding, &refusing] {
        assert_eq!(
            routed(providers, "gpt-6-astra-2026-11-01"),
            Some(("openai".into(), false))
        );
    }
    assert_eq!(routed(&refusing, "gpt-6-astra-pro"), None, "not a date");
    assert_eq!(
        routed(&forwarding, "gpt-6-astra-pro"),
        Some(("openai".into(), true))
    );
    // A configured (self-hosted) model has no snapshots.
    assert_eq!(routed(&refusing, "llama3.1:latest-2026-11-01"), None);
}
