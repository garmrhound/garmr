//! The `ollama` quirk: a name Ollama resolves to a listed model routes,
//! prices and caps as that model (Ollama 0.40.16 serves `llama3.1`,
//! `LLAMA3.1:latest`, `Llama3.1`, `library/llama3.1:latest` and
//! `registry.ollama.ai/library/llama3.1:latest` as `llama3.1:latest`).

use time::macros::date;

use super::*;
use crate::config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV};

const LISTED: &str = "llama3.1:latest";
const ALIASES: [&str; 7] = [
    "llama3.1",
    "LLAMA3.1:latest",
    "Llama3.1",
    "library/llama3.1:latest",
    "registry.ollama.ai/library/llama3.1:latest",
    "https://registry.ollama.ai/library/llama3.1",
    "ftp://registry.ollama.ai/library/llama3.1",
];

/// One `ollama` provider (with `quirks`), forwarding unlisted models to a
/// free `default_model` (64 out) and listing [`LISTED`] at $5 / $15
/// (8,192 out), then `extra` providers.
fn providers(quirks: &str, extra: &str) -> Providers {
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
         [[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:11434/v1\"\n{quirks}\nunlisted_models = \"forward\"\n\
         default_model = {{ input_usd_per_mtok = \"0\", output_usd_per_mtok = \"0\", \
         context_window = 131072, max_output_tokens = 64 }}\n\
         [providers.models.\"{LISTED}\"]\ninput_usd_per_mtok = \"5\"\n\
         output_usd_per_mtok = \"15\"\ncontext_window = 131072\nmax_output_tokens = 8192\n\
         {extra}"
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .unwrap();
    Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap()
}

const OLLAMA: &str = "quirks = [\"ollama\"]";

#[test]
fn every_alias_of_a_listed_ollama_model_routes_prices_and_caps_as_that_model() {
    // Arrange
    let providers = providers(OLLAMA, "");
    let day = date!(2026 - 11 - 15);

    for alias in ALIASES {
        // Act
        let routed = providers.route_chat(alias).expect("routed");

        // Assert: listed, not forwarded, and the same model everywhere.
        assert_eq!(routed.provider.slug(), "ollama", "{alias}");
        assert!(!routed.forwarded, "{alias}");
        assert_eq!(
            routed.provider.max_output(Some(alias)),
            Some(8_192),
            "{alias}"
        );
        assert_eq!(
            routed
                .provider
                .model(alias)
                .map(|model| model.max_output_tokens),
            Some(8_192),
            "{alias}"
        );
        let prices = routed.provider.prices().expect("prices");
        assert_eq!(
            prices
                .chat()
                .and_then(|chat| chat.model(alias, day))
                .map(|m| m.name()),
            Some(LISTED),
            "{alias}"
        );
    }
}

#[test]
fn a_genuinely_different_name_is_still_forwarded_at_the_default() {
    // Arrange
    let providers = providers(OLLAMA, "");

    for other in ["llama3.1:8b", "llama3.2", "acme/llama3.1", "mistral"] {
        // Act
        let routed = providers.route_chat(other).expect("routed");

        // Assert
        assert!(routed.forwarded, "{other}");
        assert_eq!(routed.provider.max_output(Some(other)), Some(64), "{other}");
    }
}

#[test]
fn without_the_quirk_names_match_exactly() {
    // Arrange: vLLM answers 404 to a case or prefix variant.
    let providers = providers("", "");

    // Act
    let alias = providers.route_chat("Llama3.1").expect("routed");
    let listed = providers.route_chat(LISTED).expect("routed");

    // Assert
    assert!(alias.forwarded);
    assert_eq!(alias.provider.max_output(Some("Llama3.1")), Some(64));
    assert!(!listed.forwarded);
}

#[test]
fn an_exact_name_on_another_provider_wins_over_an_ollama_alias() {
    // Arrange: vLLM lists the name `llama3.1` exactly.
    let vllm = "[[providers]]\nslug = \"vllm\"\nformat = \"openai_chat\"\n\
                base_url = \"http://127.0.0.1:8000/v1\"\n\
                [providers.models.\"llama3.1\"]\ninput_usd_per_mtok = \"0\"\n\
                output_usd_per_mtok = \"0\"\ncontext_window = 8192\nmax_output_tokens = 512\n";
    let providers = providers(OLLAMA, vllm);

    // Act + Assert
    let exact = providers.route_chat("llama3.1").expect("routed");
    assert_eq!(exact.provider.slug(), "vllm");
    let alias = providers.route_chat("Llama3.1").expect("routed");
    assert_eq!(alias.provider.slug(), "ollama");
    assert!(!alias.forwarded);
}

#[test]
fn two_ollama_providers_listing_the_same_model_under_aliases_are_refused() {
    // Arrange
    let config = |extra: &str| {
        let source = format!(
            "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
             [[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n\
             base_url = \"http://127.0.0.1:11434/v1\"\nquirks = [\"ollama\"]\n\
             [providers.models.\"{LISTED}\"]\ninput_usd_per_mtok = \"0\"\n\
             output_usd_per_mtok = \"0\"\ncontext_window = 8192\nmax_output_tokens = 512\n\
             [[providers]]\nslug = \"ollama-b\"\nformat = \"openai_chat\"\n\
             base_url = \"http://127.0.0.1:11435/v1\"\n{extra}\n\
             [providers.models.\"Llama3.1\"]\ninput_usd_per_mtok = \"0\"\n\
             output_usd_per_mtok = \"0\"\ncontext_window = 8192\nmax_output_tokens = 512\n"
        );
        Config::parse(&source, |name| match name {
            ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
            DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
            _ => None,
        })
        .unwrap()
    };
    let both = config(OLLAMA);
    let one = config("");

    // Act
    let refused = Providers::from_config(both.upstream.as_ref(), &both.providers);
    let allowed = Providers::from_config(one.upstream.as_ref(), &one.providers);

    // Assert: with both quirked, `Llama3.1` would name either.
    assert!(
        matches!(refused, Err(ProvidersError::Invalid { problem, .. })
            if problem == "a model belongs to another provider"),
    );
    assert!(allowed.is_ok());
}

#[test]
fn a_forwarding_default_cheaper_than_a_listed_model_is_reported() {
    // Arrange
    let cheap_default = providers(OLLAMA, "");
    let not_forwarding = {
        let config = Config::parse(
            "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
             [[providers]]\nslug = \"vllm\"\nformat = \"openai_chat\"\n\
             base_url = \"http://127.0.0.1:8000/v1\"\n\
             default_model = { input_usd_per_mtok = \"0\", output_usd_per_mtok = \"0\", \
             context_window = 8192, max_output_tokens = 64 }\n\
             [providers.models.\"qwen3\"]\ninput_usd_per_mtok = \"1\"\n\
             output_usd_per_mtok = \"1\"\ncontext_window = 8192\nmax_output_tokens = 64\n",
            |name| match name {
                ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
                DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
                _ => None,
            },
        )
        .unwrap();
        Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap()
    };

    // Act + Assert
    let ollama = cheap_default.get("ollama").unwrap();
    assert!(ollama.default_undercuts_listed());
    assert!(
        !cheap_default
            .anthropic()
            .unwrap()
            .default_undercuts_listed()
    );
    assert!(
        !not_forwarding
            .get("vllm")
            .unwrap()
            .default_undercuts_listed(),
        "only a forwarding provider sends misspellings to its default"
    );
}

#[test]
fn a_forwarding_default_as_dear_as_every_listed_model_is_not_reported() {
    // Arrange: the default costs what the listed model does, or more on
    // one side.
    let even = providers(OLLAMA, "")
        .get("ollama")
        .map(|provider| (provider.models.clone(), provider.default_model))
        .unwrap();
    let (models, default) = even;
    let dearer = ModelConfig {
        input_usd_per_mtok: models[LISTED].input_usd_per_mtok,
        output_usd_per_mtok: models[LISTED].output_usd_per_mtok,
        ..default.unwrap()
    };

    // Act + Assert
    assert!(!undercuts(&models, Some(&dearer)));
    assert!(undercuts(&models, default.as_ref()));
    assert!(!undercuts(&models, None));
}
