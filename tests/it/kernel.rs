//! The kernel's fixed phases (milestone 5a, slice 1): what each early phase
//! decides, and what the one usage record says when a phase ends the
//! request. Both routes run the same sequence: pin, read, route, prepare,
//! admit, rewrite, send.

use crate::common;

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY, RecordingSink, alice_store, gate,
    openai::{self, CHAT_PATH, chat},
};
use garmr::{
    AppState, build_app,
    config::{Config, DATABASE_URL_ENV},
    provider::Providers,
    record::UsageRecord,
};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;

/// A request to `/v1/messages` as Alice, with `body` sent as is.
fn messages(body: &'static str) -> Request<Body> {
    Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}

/// The gateway over `providers`, admitting everything, recording into a
/// sink.
fn app(providers: Arc<Providers>) -> (Router, Arc<RecordingSink>) {
    let sink = Arc::new(RecordingSink::default());
    let state = AppState::from_providers(Arc::new(alice_store()), providers, gate::allow_all())
        .with_usage_sink(sink.clone());
    (build_app(state), sink)
}

/// A response's body as JSON.
async fn json_body(response: axum::response::Response) -> serde_json::Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).expect("a JSON body")
}

/// The one record the sink holds.
fn only_record(sink: &RecordingSink) -> UsageRecord {
    let mut records = sink.reports();
    assert_eq!(records.len(), 1, "exactly one record");
    records.remove(0)
}

/// A config with no Anthropic provider: one self-hosted OpenAI Chat one.
fn without_anthropic() -> Arc<Providers> {
    let source = r#"
[server]
listen_addr = "127.0.0.1:0"

[[providers]]
slug = "ollama"
format = "openai_chat"
base_url = "http://127.0.0.1:9/v1"
[providers.models."llama3.1:latest"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 1000
max_output_tokens = 100
"#;
    let config = Config::parse(source, |name| match name {
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .expect("test config is valid");
    Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    )
}

#[tokio::test]
async fn messages_pins_its_provider_before_reading_so_a_bad_body_with_none_is_a_404() {
    // Arrange: no Anthropic provider, and a body that would be a 400.
    let (app, sink) = app(without_anthropic());

    // Act
    let response = app.oneshot(messages("not json")).await.unwrap();

    // Assert: the pin phase ends it before the read phase sees the body,
    // in Anthropic's shape.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()["x-garmr-reason"], "model_not_found");
    let body = json_body(response).await;
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["garmr"]["reason"], "model_not_found");
    let record = only_record(&sink);
    assert_eq!(record.status, Some(StatusCode::NOT_FOUND));
    assert_eq!(record.provider, None);
    assert_eq!(record.model, None);
}

#[tokio::test]
async fn a_bad_messages_body_is_recorded_against_the_pinned_provider() {
    // Arrange
    let providers = openai::providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let (app, sink) = app(providers);

    // Act
    let response = app.oneshot(messages("not json")).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let record = only_record(&sink);
    assert_eq!(record.provider.as_deref(), Some("anthropic"));
    assert!(record.admission.is_none(), "nothing was held");
}

#[tokio::test]
async fn a_bad_chat_body_is_recorded_before_any_provider_is_chosen() {
    // Arrange
    let providers = openai::providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let (app, sink) = app(providers);
    let request = Request::post(CHAT_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"n":0}"#))
        .unwrap();

    // Act
    let response = app.oneshot(request).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let record = only_record(&sink);
    assert_eq!(record.provider, None);
}

#[tokio::test]
async fn a_chat_model_nothing_routes_is_recorded_with_its_label_and_no_provider() {
    // Arrange
    let providers = openai::providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let (app, sink) = app(providers);
    let body = json!({"model": "claude-sonnet-5-5", "messages": []});

    // Act
    let response = app.oneshot(chat(&body)).await.unwrap();

    // Assert: the route phase ends it after the read phase labelled it,
    // in OpenAI's shape.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()["x-garmr-reason"], "model_not_found");
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "model_not_found");
    assert!(body.get("type").is_none(), "not Anthropic's shape: {body}");
    let record = only_record(&sink);
    assert_eq!(record.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(record.provider, None);
    assert!(record.admission.is_none(), "nothing was held");
}
