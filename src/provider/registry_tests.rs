//! The registry: routing by format and name, prices per provider, and
//! the refusals the config makes first.

use super::*;
use crate::{
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV, Secret},
    provider::{StreamUsage, UpstreamAuth},
    proxy::test_support::upstream_config,
};

const LLAMA: &str = "llama3.1:latest";

/// Anthropic plus a local Ollama serving [`LLAMA`], from config text.
fn config() -> Config {
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
         [[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:11434/v1\"\nquirks = [\"ollama\"]\n\
         [providers.models.\"{LLAMA}\"]\ninput_usd_per_mtok = \"0\"\n\
         output_usd_per_mtok = \"0.5\"\ncontext_window = 131072\nmax_output_tokens = 8192\n"
    );
    Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .unwrap()
}

fn providers() -> Providers {
    let config = config();
    Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap()
}

fn slug(provider: Option<&Provider>) -> Option<&str> {
    provider.map(Provider::slug)
}

#[test]
fn every_anthropic_messages_request_routes_to_anthropic() {
    // Arrange
    let providers = providers();

    // Act + Assert
    for model in ["claude-sonnet-5-5", "claude-unknown", LLAMA, ""] {
        assert_eq!(
            slug(providers.route(WireFormat::AnthropicMessages, model)),
            Some(ANTHROPIC),
            "{model}"
        );
    }
}

#[test]
fn openai_chat_routes_by_exact_model_name_only() {
    // Arrange
    let providers = providers();

    // Act + Assert
    assert_eq!(
        slug(providers.route(WireFormat::OpenAiChat, LLAMA)),
        Some("ollama")
    );
    // The `ollama` quirk resolves names as Ollama does (see
    // `ollama_tests.rs`); anything else must match exactly.
    assert_eq!(
        slug(providers.route(WireFormat::OpenAiChat, "LLAMA3.1")),
        Some("ollama")
    );
    for model in [
        "llama3.1:latest ",
        "llama3.1:8b",
        "LLAMA3.1:latest:x",
        "claude-sonnet-5-5",
    ] {
        assert!(
            providers.route(WireFormat::OpenAiChat, model).is_none(),
            "{model}"
        );
    }
}

#[test]
fn providers_are_found_by_slug_with_their_settings() {
    // Arrange
    let providers = providers();

    // Act
    let anthropic = providers.get(ANTHROPIC).unwrap();
    let ollama = providers.get("ollama").unwrap();

    // Assert
    assert!(providers.get("openai").is_none());
    assert_eq!(
        providers.iter().map(Provider::slug).collect::<Vec<_>>(),
        [ANTHROPIC, "ollama"]
    );
    assert_eq!(anthropic.format(), WireFormat::AnthropicMessages);
    assert_eq!(anthropic.catalog(), Some(ANTHROPIC));
    assert_eq!(anthropic.quirks().stream_usage, StreamUsage::AlwaysSent);
    assert!(anthropic.model(LLAMA).is_none());
    assert_eq!(ollama.format(), WireFormat::OpenAiChat);
    assert_eq!(ollama.catalog(), None);
    assert!(ollama.quirks().ollama_names);
    assert_eq!(ollama.quirks().stream_usage, StreamUsage::Inject);
    assert_eq!(ollama.model(LLAMA).unwrap().max_output_tokens, 8192);
    assert_eq!(
        ollama.upstream().endpoint().as_str(),
        "http://127.0.0.1:11434/v1/chat/completions"
    );
    assert!(!ollama.is_cleartext_remote());
}

/// [`config`]'s Ollama, plus OpenAI on its catalog (as `openai-eu`) and
/// a vLLM with no prices.
fn with_openai() -> Config {
    let source = "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
         [[providers]]\nslug = \"openai-eu\"\nformat = \"openai_chat\"\n\
         base_url = \"https://eu.api.openai.com/v1\"\napi_key_env = \"OPENAI_API_KEY\"\n\
         catalog = \"openai\"\n\
         [[providers]]\nslug = \"vllm\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:8000/v1\"\n";
    let mut config = Config::parse(source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        "OPENAI_API_KEY" => Some("sk-openai-test".to_string()),
        _ => None,
    })
    .unwrap();
    config.providers.extend(self::config().providers);
    config
}

#[test]
fn catalog_models_route_to_the_provider_using_the_catalog() {
    // Arrange
    let config = with_openai();

    // Act
    let providers = Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap();

    // Assert
    for model in [
        "gpt-6-astra",
        "gpt-6-luna",
        "gpt-6-sol",
        "gpt-6.1-sol",
        "gpt-6.1-terra",
    ] {
        assert_eq!(
            slug(providers.route(WireFormat::OpenAiChat, model)),
            Some("openai-eu"),
            "{model}"
        );
    }
    assert_eq!(
        slug(providers.route(WireFormat::OpenAiChat, LLAMA)),
        Some("ollama")
    );
    assert!(
        providers
            .route(WireFormat::OpenAiChat, "gpt-5.6-sol")
            .is_none()
    );
}

#[test]
fn every_provider_with_prices_has_a_catalog_under_its_own_slug() {
    // Arrange
    let config = with_openai();
    let providers = Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap();

    // Act
    let catalogs = providers.catalogs();

    // Assert
    let anthropic = catalogs.get(ANTHROPIC).unwrap();
    let openai = catalogs.get("openai-eu").unwrap();
    let ollama = catalogs.get("ollama").unwrap();
    assert_eq!(anthropic.format(), WireFormat::AnthropicMessages);
    assert_eq!(openai.provider(), "openai-eu");
    assert_eq!(openai.version(), "2026-11-07");
    assert_eq!(
        ollama.chat().unwrap().source(),
        crate::pricing::PriceSource::Configured
    );
    assert!(ollama.lists(LLAMA, time::macros::date!(2026 - 11 - 07)));
    assert!(catalogs.get("vllm").is_none(), "no prices, no catalog");
    assert!(providers.get("vllm").unwrap().prices().is_none());
}

#[test]
fn a_catalog_model_also_listed_by_another_provider_is_refused() {
    // Arrange: the config would refuse this first.
    let config = with_openai();
    let openai = config.providers[0].clone();
    let twice = vec![
        openai.clone(),
        ProviderConfig {
            slug: "openai-us".to_owned(),
            ..openai.clone()
        },
    ];
    let wrong_format = vec![ProviderConfig {
        catalog: Some(ANTHROPIC.to_owned()),
        ..openai
    }];

    // Act
    let twice = Providers::from_config(config.upstream.as_ref(), &twice)
        .err()
        .unwrap();
    let wrong_format = Providers::from_config(config.upstream.as_ref(), &wrong_format)
        .err()
        .unwrap();

    // Assert
    assert_eq!(
        twice.to_string(),
        "provider openai-us: a model belongs to another provider"
    );
    assert_eq!(
        wrong_format.to_string(),
        "provider openai-eu: its catalog is for another wire format"
    );
}

#[test]
fn a_single_provider_registry_holds_only_anthropic() {
    // Arrange
    let upstream = Upstream::new(&upstream_config("http://10.0.0.5:8080")).unwrap();

    // Act
    let providers = Providers::anthropic_only(upstream).unwrap();

    // Assert
    assert_eq!(providers.iter().count(), 1);
    assert_eq!(providers.anthropic().unwrap().slug(), ANTHROPIC);
    assert!(providers.anthropic().unwrap().is_cleartext_remote());
    assert!(providers.route(WireFormat::OpenAiChat, LLAMA).is_none());
}

#[test]
fn a_providers_bad_key_fails_naming_the_provider_not_the_key() {
    // Arrange
    let mut config = config();
    config.providers[0].upstream.auth = UpstreamAuth::Bearer(Secret::new("sk-bad\nkey"));

    // Act
    let error = Providers::from_config(config.upstream.as_ref(), &config.providers)
        .err()
        .unwrap();

    // Assert
    let shown = format!("{:#}", anyhow::Error::from(error));
    assert_eq!(
        shown,
        "provider ollama: the API key contains characters that are not allowed in an HTTP \
         header"
    );
}

#[test]
fn providers_that_clash_are_refused_even_without_the_config_checks() {
    // Arrange
    let config = config();
    let ollama = config.providers[0].clone();
    let renamed = |slug: &str| ProviderConfig {
        slug: slug.to_owned(),
        ..ollama.clone()
    };
    let messages = ProviderConfig {
        slug: "claude-proxy".to_owned(),
        upstream: upstream_config("https://proxy.internal"),
        models: BTreeMap::new(),
        ..ollama.clone()
    };
    let cases = [
        (
            vec![ollama.clone(), ollama.clone()],
            "the slug is already used",
        ),
        (vec![renamed(ANTHROPIC)], "the slug is already used"),
        (
            vec![ollama.clone(), renamed("vllm")],
            "a model belongs to another provider",
        ),
        (vec![messages], "only anthropic uses anthropic_messages"),
        (
            vec![renamed("Ollama")],
            "the slug is not a valid provider name",
        ),
    ];

    for (others, problem) in cases {
        // Act
        let error = Providers::from_config(config.upstream.as_ref(), &others)
            .err()
            .unwrap();

        // Assert
        assert!(
            matches!(&error, ProvidersError::Invalid { problem: found, .. } if *found == problem),
            "{error}"
        );
    }
}

#[test]
fn an_anthropic_upstream_in_another_format_is_refused_by_both_constructors() {
    // Arrange: only a hand-built config can do this.
    let openai_shaped = UpstreamConfig {
        format: WireFormat::OpenAiChat,
        ..upstream_config("https://api.anthropic.com")
    };
    let upstream = Upstream::new(&openai_shaped).unwrap();

    // Act
    let from_config = Providers::from_config(Some(&openai_shaped), &[])
        .err()
        .unwrap();
    let only = Providers::anthropic_only(upstream).err().unwrap();

    // Assert
    for error in [from_config, only] {
        assert_eq!(
            error.to_string(),
            "provider anthropic: the anthropic provider's format must be anthropic_messages"
        );
    }
}

#[test]
fn without_anthropic_no_messages_request_routes() {
    // Act
    let providers = Providers::from_config(None, &[]).unwrap();

    // Assert
    assert!(providers.anthropic().is_none());
    assert!(
        providers
            .route(WireFormat::AnthropicMessages, "claude-sonnet-4-5")
            .is_none()
    );
    assert_eq!(providers.iter().count(), 0);
}
