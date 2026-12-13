//! `[aliases]` in the registry: targets resolved in order, and the checks
//! that need the catalogs (a target's model listed by its provider, an
//! alias never reusing a listed name).

use super::*;
use crate::config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV};

/// OpenAI on its catalog, a local Ollama listing `llama3.1:latest` and
/// forwarding unlisted models (when `forward`), then `aliases`.
fn config(forward: bool, aliases: &str) -> Config {
    let forward = if forward {
        "unlisted_models = \"forward\"\ndefault_model = { input_usd_per_mtok = \"0\", \
         output_usd_per_mtok = \"0\", context_window = 8192, max_output_tokens = 1024 }\n"
    } else {
        ""
    };
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
         [[providers]]\nslug = \"openai\"\nformat = \"openai_chat\"\n\
         base_url = \"https://api.openai.com/v1\"\ncatalog = \"openai\"\n\
         api_key_env = \"OPENAI_KEY\"\n\
         [[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n\
         base_url = \"http://127.0.0.1:11434/v1\"\nquirks = [\"ollama\"]\n{forward}\
         [providers.models.\"llama3.1:latest\"]\ninput_usd_per_mtok = \"0\"\n\
         output_usd_per_mtok = \"0\"\ncontext_window = 131072\nmax_output_tokens = 8192\n\
         {aliases}"
    );
    Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_owned()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_owned()),
        "OPENAI_KEY" => Some("sk-test".to_owned()),
        _ => None,
    })
    .unwrap()
}

fn load(forward: bool, aliases: &str) -> Result<Providers, ProvidersError> {
    let config = config(forward, aliases);
    Providers::from_config(config.upstream.as_ref(), &config.providers)?
        .with_aliases(&config.aliases)
}

fn refusal(forward: bool, aliases: &str) -> String {
    match load(forward, aliases) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("expected the aliases to be refused"),
    }
}

fn targets(providers: &Providers, name: &str) -> Option<Vec<(String, String)>> {
    providers.alias(name).map(|candidates| {
        candidates
            .into_iter()
            .map(|c| (c.provider.slug().to_owned(), c.model.to_owned()))
            .collect()
    })
}

fn pair(slug: &str, model: &str) -> (String, String) {
    (slug.to_owned(), model.to_owned())
}

#[test]
fn an_alias_resolves_to_its_targets_in_order() {
    // Arrange
    let providers = load(
        false,
        "[aliases]\nchat = [\"ollama:llama3.1:latest\", \"openai:gpt-6-luna\"]\n",
    )
    .unwrap();

    // Act
    let chat = targets(&providers, "chat");

    // Assert
    assert_eq!(
        chat,
        Some(vec![
            pair("ollama", "llama3.1:latest"),
            pair("openai", "gpt-6-luna"),
        ])
    );
    assert_eq!(providers.alias_names().collect::<Vec<_>>(), ["chat"]);
}

#[test]
fn a_name_that_is_no_alias_resolves_to_nothing() {
    // Arrange
    let providers = load(false, "[aliases]\nchat = [\"openai:gpt-6-luna\"]\n").unwrap();

    // Act, Assert
    assert!(providers.alias("gpt-6-luna").is_none());
    assert!(providers.alias("Chat").is_none());
}

#[test]
fn a_target_may_name_a_dated_snapshot_or_a_name_ollama_resolves() {
    // Arrange, Act
    let providers = load(
        false,
        "[aliases]\nchat = [\"ollama:llama3.1\", \"openai:gpt-6-luna-2026-11-01\"]\n",
    )
    .unwrap();

    // Assert: the model is sent as the operator wrote it.
    assert_eq!(
        targets(&providers, "chat"),
        Some(vec![
            pair("ollama", "llama3.1"),
            pair("openai", "gpt-6-luna-2026-11-01"),
        ])
    );
}

#[test]
fn a_target_whose_provider_does_not_list_its_model_is_refused() {
    // A model another provider lists, and one nobody lists.
    for target in [
        "openai:llama3.1:latest",
        "ollama:gpt-6-luna",
        "openai:gpt-9",
    ] {
        let message = refusal(false, &format!("[aliases]\nchat = [\"{target}\"]\n"));
        assert_eq!(
            message, "[aliases] chat: a target's model is not one its provider lists",
            "{target}"
        );
    }
}

#[test]
fn a_target_the_provider_would_only_forward_is_refused() {
    // Arrange: Ollama forwards unlisted models, so `mistral` would reach it,
    // unpriced.
    let message = refusal(true, "[aliases]\nchat = [\"ollama:mistral\"]\n");

    // Assert
    assert_eq!(
        message,
        "[aliases] chat: a target's model is not one its provider lists"
    );
}

#[test]
fn an_alias_that_reuses_a_listed_name_is_refused() {
    // A catalog model, its dated snapshot, and a name Ollama resolves.
    for name in ["gpt-6-sol", "gpt-6-sol-2026-11-01", "llama3.1"] {
        let message = refusal(
            false,
            &format!("[aliases]\n\"{name}\" = [\"openai:gpt-6-luna\"]\n"),
        );
        assert_eq!(
            message,
            format!("[aliases] {name}: an alias can't reuse a name a provider lists"),
        );
    }
}

#[test]
fn an_alias_takes_a_name_that_would_otherwise_be_forwarded() {
    // Arrange: with Ollama forwarding, `chat` alone would go there unpriced.
    let providers = load(true, "[aliases]\nchat = [\"openai:gpt-6-luna\"]\n").unwrap();

    // Act, Assert
    assert!(providers.route_chat("chat").is_some_and(|r| r.forwarded));
    assert_eq!(
        targets(&providers, "chat"),
        Some(vec![pair("openai", "gpt-6-luna")])
    );
}

#[test]
fn providers_without_aliases_have_none() {
    // Arrange
    let providers = load(false, "").unwrap();

    // Act, Assert
    assert_eq!(providers.alias_names().count(), 0);
    assert!(providers.alias("chat").is_none());
}

#[test]
fn every_target_of_a_self_hosted_provider_is_rewritten_to_its_listed_maximum() {
    // Arrange: Ollama listed by its full name and by a name it resolves,
    // with and without a `default_model` (whose 1024 must never stand in
    // for the listed model's 8192). The plan asked for `garmr check` to
    // refuse a later target whose rewrite can't be made; this pins that no
    // such target can load, since every target is a listed model.
    for forward in [false, true] {
        let providers = load(
            forward,
            "[aliases]\nchat = [\"openai:gpt-6-luna\", \"ollama:llama3.1\", \
             \"ollama:llama3.1:latest\"]\n",
        )
        .unwrap();

        for target in providers.alias("chat").unwrap() {
            // Act: the request as the route aims it at this target, with
            // no cap of the client's.
            let body = format!(
                "{{\"model\":\"{}\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}]}}",
                target.model
            );
            let facts = crate::provider::openai::facts::ChatFacts::parse(body.as_bytes()).unwrap();
            let rewrite = crate::provider::openai::rewrite::ChatRewrite::for_provider(
                &facts,
                target.provider,
            );

            // Assert
            let rewrite = rewrite.unwrap_or_else(|e| panic!("{}: {e}", target.model));
            let sent: serde_json::Value =
                serde_json::from_slice(&rewrite.apply_now(&bytes::Bytes::from(body)).unwrap())
                    .unwrap();
            let expected = if target.provider.is_config_priced() {
                serde_json::json!(8192)
            } else {
                serde_json::Value::Null
            };
            assert_eq!(
                sent["max_tokens"], expected,
                "{} (forward {forward})",
                target.model
            );
        }
    }
}
