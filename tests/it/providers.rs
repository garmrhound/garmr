//! The provider registry behind the router: `/v1/messages` always goes to
//! the `anthropic` provider, whatever else is configured.

use crate::common;

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{ALICE_KEY, REAL_ANTHROPIC_KEY, alice_store, gate};
use garmr::{
    AppState, build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    provider::{ANTHROPIC, Providers, WireFormat},
};
use serde_json::json;
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header as header_eq, method, path},
};

const OLLAMA_MODEL: &str = "llama3.1:latest";

/// `[upstream]` at `anthropic`, plus an Ollama provider at `ollama`.
fn config(anthropic: &str, ollama: &str) -> Config {
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[upstream]
base_url = "{anthropic}"

[[providers]]
slug = "ollama"
format = "openai_chat"
base_url = "{ollama}/v1"
quirks = ["ollama"]
[providers.models."{OLLAMA_MODEL}"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 131072
max_output_tokens = 8192
"#
    );
    Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some(REAL_ANTHROPIC_KEY.to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .expect("test config is valid")
}

#[tokio::test]
async fn messages_go_to_the_anthropic_provider_when_others_are_configured() {
    // Arrange
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header_eq("x-api-key", REAL_ANTHROPIC_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "id": "msg_01",
            "type": "message",
            "model": "claude-sonnet-5-5",
            "content": [],
            "usage": {"input_tokens": 3, "output_tokens": 2},
        })))
        .expect(1)
        .mount(&anthropic)
        .await;
    let ollama = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&ollama)
        .await;
    let config = config(&anthropic.uri(), &ollama.uri());
    let providers = Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap();
    let state = AppState::from_providers(
        Arc::new(alice_store()),
        Arc::new(providers),
        gate::allow_all(),
    );
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string();
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();

    // Act
    let response = build_app(state).oneshot(request).await.unwrap();

    // Assert: the mocks' expectations are checked when they drop.
    assert_eq!(response.status(), StatusCode::OK);
}

#[test]
fn the_registry_holds_every_configured_provider() {
    // Arrange
    let config = config("https://api.anthropic.com", "http://127.0.0.1:11434");

    // Act
    let providers = Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap();

    // Assert
    assert_eq!(providers.anthropic().unwrap().slug(), ANTHROPIC);
    assert_eq!(
        providers.get("ollama").map(|ollama| ollama.format()),
        Some(WireFormat::OpenAiChat)
    );
    assert_eq!(
        providers
            .route(WireFormat::OpenAiChat, OLLAMA_MODEL)
            .map(|provider| provider.slug()),
        Some("ollama")
    );
    assert!(
        providers
            .route(WireFormat::OpenAiChat, "claude-sonnet-5-5")
            .is_none()
    );
}

#[tokio::test]
async fn messages_without_an_anthropic_provider_are_a_404_in_anthropic_shape() {
    // Arrange: Ollama only, and no Anthropic key.
    let ollama = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&ollama)
        .await;
    let source = format!(
        r#"
[[providers]]
slug = "ollama"
format = "openai_chat"
base_url = "{}/v1"
quirks = ["ollama"]
[providers.models."{OLLAMA_MODEL}"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 131072
max_output_tokens = 8192
"#,
        ollama.uri()
    );
    let config = Config::parse(&source, |name| {
        (name == DATABASE_URL_ENV).then(|| "postgres://localhost/unused".to_string())
    })
    .expect("test config is valid");
    assert!(config.upstream.is_none());
    let providers = Providers::from_config(config.upstream.as_ref(), &config.providers).unwrap();
    let state = AppState::from_providers(
        Arc::new(alice_store()),
        Arc::new(providers),
        gate::allow_all(),
    );
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string();
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();

    // Act
    let response = build_app(state).oneshot(request).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let error: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(error["type"], "error");
    assert_eq!(error["error"]["type"], "not_found_error");
}
