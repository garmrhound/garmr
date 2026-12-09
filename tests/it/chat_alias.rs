//! `[aliases]` on `/v1/chat/completions` (5a slice 5, part 2): a name the
//! operator maps to `<provider>:<model>` targets is sent to its first
//! target, with `model` set to the target's, and is held, priced, recorded
//! and settled exactly as a request naming that target would be. Falling
//! back to a later target is part 3. No real API is ever called.

use crate::common;

use std::sync::Arc;

use axum::http::StatusCode;
use common::openai::{
    OPENAI_KEY, OPENAI_KEY_ENV, app, astra, chat, fixture, only_request, openai_answering, strict,
    text, untouched,
};
use garmr::{
    budget::settle::budget_spend,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    money::Micros,
    provider::Providers,
};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::ResponseTemplate;

/// OpenAI on its catalog, a config-priced vLLM listing `qwen3`, and three
/// aliases: `chat` (vLLM first, then OpenAI), and the pinned `local`
/// (vLLM) and `hosted` (OpenAI).
fn providers(openai: &str, vllm: &str) -> Arc<Providers> {
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{openai}/v1"
api_key_env = "{OPENAI_KEY_ENV}"
catalog = "openai"

[[providers]]
slug = "vllm"
format = "openai_chat"
base_url = "{vllm}/v1"
[providers.models."qwen3"]
input_usd_per_mtok = "0.50"
output_usd_per_mtok = "1.50"
context_window = 32768
max_output_tokens = 4096

[aliases]
chat = ["vllm:qwen3", "openai:gpt-6-astra"]
hosted = ["openai:gpt-6-astra"]
local = ["vllm:qwen3"]
"#
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-unused".to_string()),
        OPENAI_KEY_ENV => Some(OPENAI_KEY.to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .expect("test config is valid");
    Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers)
            .and_then(|providers| providers.with_aliases(&config.aliases))
            .expect("providers"),
    )
}

/// OpenAI's documented completion, as `model` answers it.
fn completion(model: &str) -> ResponseTemplate {
    let body =
        fixture("openai_chat_completion.json").replace("\"gpt-6-astra\"", &format!("\"{model}\""));
    ResponseTemplate::new(200).set_body_raw(body, "application/json")
}

fn asking_for(model: &str) -> Value {
    json!({
        "model": model,
        "max_completion_tokens": 16,
        "messages": [{"role": "user", "content": "chat"}],
    })
}

#[tokio::test]
async fn a_pinned_alias_counts_exactly_as_a_request_for_its_target() {
    // Arrange: the same request twice, once naming the alias and once its
    // target, each against a fresh vLLM. (A pinned alias, so part 3's hold
    // at the dearest of several targets doesn't apply.)
    let mut seen = Vec::new();
    for model in ["local", "qwen3"] {
        let vllm = openai_answering(completion("qwen3")).await;
        let openai = untouched().await;
        let providers = providers(&openai.uri(), &vllm.uri());
        let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));

        // Act
        let response = app.oneshot(chat(&asking_for(model))).await.unwrap();

        // Assert (each): answered by vLLM, never OpenAI.
        assert_eq!(response.status(), StatusCode::OK, "{model}");
        let cost = response.headers()["x-garmr-cost-usd"].clone();
        let _ = text(response).await;
        let (_, body) = only_request(&vllm).await;
        let upstream: Value = serde_json::from_slice(&body).unwrap();
        let record = sink.reports().remove(0);
        seen.push((upstream, record, cost));
    }

    // Assert: vLLM was asked for `qwen3`, with the same body and the same
    // cap either way; the messages, which also say "chat", go as sent.
    let (alias_body, alias, alias_cost) = &seen[0];
    let (direct_body, direct, direct_cost) = &seen[1];
    assert_eq!(alias_body["model"], "qwen3");
    assert_eq!(alias_body["messages"][0]["content"], "chat");
    assert_eq!(alias_body, direct_body);
    // One record, naming the provider and model that served it, held and
    // settled exactly as the direct request.
    assert_eq!(alias.provider.as_deref(), Some("vllm"));
    assert_eq!(alias.model.as_deref(), Some("qwen3"));
    let (held, direct_held) = (
        alias.admission.as_ref().expect("admitted"),
        direct.admission.as_ref().expect("admitted"),
    );
    assert!(held.held > Micros::ZERO);
    assert_eq!(held.held, direct_held.held);
    assert_eq!(held.held_tokens, direct_held.held_tokens);
    let settled = budget_spend(alias).expect("settled");
    assert!(settled.amount > Micros::ZERO, "priced at vLLM's rates");
    assert_eq!(settled, budget_spend(direct).expect("settled"));
    assert_eq!(alias_cost, direct_cost);
}

#[tokio::test]
async fn an_alias_with_several_targets_goes_to_the_first() {
    // Arrange
    let vllm = openai_answering(completion("qwen3")).await;
    let openai = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));

    // Act
    let response = app.oneshot(chat(&asking_for("chat"))).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&vllm).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(upstream["model"], "qwen3");
    assert_eq!(sink.reports()[0].provider.as_deref(), Some("vllm"));
}

#[tokio::test]
async fn a_pinned_alias_at_a_hosted_provider_changes_only_the_model() {
    // Arrange
    let openai = openai_answering(completion("gpt-6-astra")).await;
    let vllm = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "openai"));
    let sent = astra(json!({"model": "hosted", "max_completion_tokens": 16}));

    // Act
    let response = app.oneshot(chat(&sent)).await.unwrap();

    // Assert: a hosted provider's caps pass through; only `model` changed.
    assert_eq!(response.status(), StatusCode::OK);
    let _ = text(response).await;
    let (_, body) = only_request(&openai).await;
    let upstream: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        upstream,
        astra(json!({"max_completion_tokens": 16})),
        "the target's name, nothing else"
    );
    let record = &sink.reports()[0];
    assert_eq!(record.provider.as_deref(), Some("openai"));
    assert_eq!(record.model.as_deref(), Some("gpt-6-astra"));
    assert!(budget_spend(record).expect("settled").amount > Micros::ZERO);
}

#[tokio::test]
async fn an_alias_name_is_matched_exactly() {
    // Arrange: an alias is the operator's exact name; no case folding,
    // snapshot or Ollama resolution applies to it.
    let openai = untouched().await;
    let vllm = untouched().await;
    let providers = providers(&openai.uri(), &vllm.uri());
    let (app, sink) = app(Arc::clone(&providers), strict(&providers, "vllm"));

    for model in ["Chat", "chat-2026-01-01", "chat:latest"] {
        // Act
        let response = app.clone().oneshot(chat(&asking_for(model))).await.unwrap();

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{model}");
    }
    assert!(sink.reports().iter().all(|r| r.admission.is_none()));
}
