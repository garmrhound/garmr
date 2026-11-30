//! `GET /v1/models`: the models a gateway key can route, in Anthropic's
//! list shape when the client sends `anthropic-version`, else OpenAI's.
//! Only listed models (configured, or in a provider's built-in catalog)
//! appear, and nothing is recorded or held. No real API is ever called.

use crate::common;

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY, REAL_ANTHROPIC_KEY, RecordingSink, alice_store,
    gate::FakeGate,
    openai::{OPENAI_KEY, OPENAI_KEY_ENV, text},
};
use garmr::{
    AppState, build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    money::Micros,
    policy::Enforcement,
    provider::Providers,
};
use serde_json::Value;
use tower::ServiceExt;

const MODELS_PATH: &str = "/v1/models";
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Base URLs no request is ever sent to; the list must never show them.
const ANTHROPIC_URL: &str = "http://127.0.0.1:19001";
const OPENAI_URL: &str = "http://127.0.0.1:19002";
const VLLM_URL: &str = "http://127.0.0.1:19003";

const ANTHROPIC_UPSTREAM: &str = "[upstream]\nbase_url = \"http://127.0.0.1:19001\"\n";

/// A catalog-priced OpenAI provider.
fn openai_provider() -> String {
    format!(
        r#"
[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{OPENAI_URL}/v1"
api_key_env = "{OPENAI_KEY_ENV}"
catalog = "openai"
"#
    )
}

/// A config-priced vLLM listing `qwen3`, with `extra` in its table.
fn vllm_provider(extra: &str) -> String {
    format!(
        r#"
[[providers]]
slug = "vllm"
format = "openai_chat"
base_url = "{VLLM_URL}/v1"
{extra}
[providers.models."qwen3"]
input_usd_per_mtok = "0.50"
output_usd_per_mtok = "1.50"
context_window = 32768
max_output_tokens = 4096
"#
    )
}

/// The providers `tables` configure, with the Anthropic key set (which
/// alone configures `anthropic`).
fn providers(tables: &[&str]) -> Arc<Providers> {
    providers_with(tables, Some(REAL_ANTHROPIC_KEY))
}

/// The providers `tables` configure, with `anthropic_key` as the Anthropic
/// key.
fn providers_with(tables: &[&str], anthropic_key: Option<&str>) -> Arc<Providers> {
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n{}",
        tables.concat()
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => anthropic_key.map(str::to_string),
        OPENAI_KEY_ENV => Some(OPENAI_KEY.to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .expect("test config is valid");
    Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    )
}

/// Anthropic, OpenAI and vLLM.
fn all_three() -> Arc<Providers> {
    providers(&[ANTHROPIC_UPSTREAM, &openai_provider(), &vllm_provider("")])
}

/// The gateway over `providers`, with a strict gate that counts its calls
/// and a sink that keeps every usage record.
fn app(providers: Arc<Providers>) -> (Router, Arc<FakeGate>, Arc<RecordingSink>) {
    let gate = FakeGate::new(Enforcement::Strict, Micros::new(1_000_000_000));
    let sink = Arc::new(RecordingSink::default());
    let state = AppState::from_providers(Arc::new(alice_store()), providers, gate.clone())
        .with_usage_sink(sink.clone());
    (build_app(state), gate, sink)
}

/// `GET /v1/models` as the OpenAI SDKs send it: a Bearer key.
fn openai_list() -> Request<Body> {
    Request::get(MODELS_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .body(Body::empty())
        .unwrap()
}

/// `GET /v1/models` as the Anthropic SDKs send it: `x-api-key` and
/// `anthropic-version`.
fn anthropic_list() -> Request<Body> {
    Request::get(MODELS_PATH)
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .body(Body::empty())
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let body = text(response).await;
    let json = serde_json::from_str(&body).expect("a JSON body");
    (status, content_type, json)
}

fn ids(body: &Value) -> Vec<String> {
    body["data"]
        .as_array()
        .expect("a data array")
        .iter()
        .map(|model| model["id"].as_str().expect("an id").to_owned())
        .collect()
}

fn entry<'a>(body: &'a Value, id: &str) -> &'a Value {
    body["data"]
        .as_array()
        .expect("a data array")
        .iter()
        .find(|model| model["id"] == id)
        .unwrap_or_else(|| panic!("{id} is listed"))
}

#[tokio::test]
async fn without_anthropic_version_the_list_is_in_openai_s_shape() {
    // Arrange
    let (app, _, _) = app(all_three());

    // Act
    let (status, content_type, body) = send(&app, openai_list()).await;

    // Assert: OpenAI's list object; each model owned by its provider.
    assert_eq!(status, StatusCode::OK);
    assert!(
        content_type.starts_with("application/json"),
        "{content_type}"
    );
    assert_eq!(body["object"], "list");
    let models = body["data"].as_array().unwrap();
    assert!(!models.is_empty());
    for model in models {
        assert_eq!(model["object"], "model");
        assert!(model["created"].is_u64(), "created is a Unix time");
        assert!(model["owned_by"].is_string());
        let mut keys: Vec<&str> = model
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["created", "id", "object", "owned_by"]);
    }
    assert_eq!(entry(&body, "gpt-6-astra")["owned_by"], "openai");
    assert_eq!(entry(&body, "qwen3")["owned_by"], "vllm");
}

#[tokio::test]
async fn the_openai_shape_lists_only_models_chat_completions_routes() {
    // Arrange: Claude models are served by `/v1/messages` only.
    let (app, _, _) = app(all_three());

    // Act
    let (_, _, body) = send(&app, openai_list()).await;

    // Assert
    let ids = ids(&body);
    assert!(ids.iter().all(|id| !id.starts_with("claude-")), "{ids:?}");
    assert!(ids.iter().any(|id| id == "gpt-6-sol"));
}

#[tokio::test]
async fn with_anthropic_version_the_list_is_in_anthropic_s_shape() {
    // Arrange
    let (app, _, _) = app(all_three());

    // Act
    let (status, content_type, body) = send(&app, anthropic_list()).await;

    // Assert: Anthropic's page, with every model in it.
    assert_eq!(status, StatusCode::OK);
    assert!(
        content_type.starts_with("application/json"),
        "{content_type}"
    );
    assert_eq!(body["has_more"], false);
    let ids = ids(&body);
    assert!(!ids.is_empty());
    assert_eq!(body["first_id"], ids[0].as_str());
    assert_eq!(body["last_id"], ids[ids.len() - 1].as_str());
    for model in body["data"].as_array().unwrap() {
        assert_eq!(model["type"], "model");
        assert!(model["display_name"].is_string());
        let created_at = model["created_at"].as_str().expect("created_at");
        assert!(
            time::OffsetDateTime::parse(created_at, &time::format_description::well_known::Rfc3339)
                .is_ok(),
            "{created_at} is RFC 3339"
        );
        let mut keys: Vec<&str> = model
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["created_at", "display_name", "id", "type"]);
    }
    assert_eq!(
        entry(&body, "claude-fable-5-1")["display_name"],
        "Claude Fable 5.1"
    );
}

#[tokio::test]
async fn the_anthropic_shape_lists_only_models_messages_routes() {
    // Arrange: `/v1/messages` sends every request to Anthropic.
    let (app, _, _) = app(all_three());

    // Act
    let (_, _, body) = send(&app, anthropic_list()).await;

    // Assert
    let ids = ids(&body);
    assert!(ids.iter().all(|id| id.starts_with("claude-")), "{ids:?}");
}

#[tokio::test]
async fn the_list_is_sorted_without_repeats_and_stable() {
    // Arrange
    let (app, _, _) = app(all_three());

    for request in [openai_list as fn() -> Request<Body>, anthropic_list] {
        // Act
        let (_, _, first) = send(&app, request()).await;
        let (_, _, second) = send(&app, request()).await;

        // Assert
        let ids = ids(&first);
        let mut sorted = ids.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(ids, sorted, "sorted, each model once");
        assert_eq!(first, second, "the same answer every time");
    }
}

#[tokio::test]
async fn without_a_key_the_refusal_is_in_openai_s_shape() {
    // Arrange
    let (app, _, _) = app(all_three());
    let request = Request::get(MODELS_PATH).body(Body::empty()).unwrap();

    // Act
    let (status, _, body) = send(&app, request).await;

    // Assert
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "invalid_api_key");
    assert!(body.get("type").is_none());
}

#[tokio::test]
async fn without_a_key_and_with_anthropic_version_the_refusal_is_in_anthropic_s_shape() {
    // Arrange
    let (app, _, _) = app(all_three());
    let request = Request::get(MODELS_PATH)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .header("x-api-key", "sk-garmr-not-a-key")
        .body(Body::empty())
        .unwrap();

    // Act
    let (status, _, body) = send(&app, request).await;

    // Assert
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "authentication_error");
}

#[tokio::test]
async fn no_model_of_an_unconfigured_provider_is_listed() {
    // Arrange: vLLM alone; no Anthropic key, no OpenAI provider.
    let (app, _, _) = app(providers_with(&[&vllm_provider("")], None));

    // Act
    let (_, _, openai) = send(&app, openai_list()).await;
    let (_, _, anthropic) = send(&app, anthropic_list()).await;

    // Assert
    assert_eq!(ids(&openai), ["qwen3"]);
    assert!(ids(&anthropic).is_empty());
    assert_eq!(anthropic["has_more"], false);
    assert!(anthropic["first_id"].is_null());
    assert!(anthropic["last_id"].is_null());
}

#[tokio::test]
async fn a_forwarding_provider_shows_only_its_listed_models() {
    // Arrange: vLLM forwards any unlisted name, priced at its default.
    let forwarding = vllm_provider(
        "unlisted_models = \"forward\"\n\
         default_model = { input_usd_per_mtok = \"1\", output_usd_per_mtok = \"2\", \
         context_window = 8192, max_output_tokens = 512 }",
    );
    let (app, _, _) = app(providers(&[&forwarding]));

    // Act
    let (_, _, body) = send(&app, openai_list()).await;

    // Assert
    assert_eq!(ids(&body), ["qwen3"]);
}

#[tokio::test]
async fn listing_models_records_nothing_and_holds_nothing() {
    // Arrange
    let (app, gate, sink) = app(all_three());

    // Act
    let (openai, _, _) = send(&app, openai_list()).await;
    let (anthropic, _, _) = send(&app, anthropic_list()).await;

    // Assert
    assert_eq!((openai, anthropic), (StatusCode::OK, StatusCode::OK));
    assert_eq!(gate.calls(), 0, "admission never ran");
    assert_eq!(gate.spent(), Micros::ZERO);
    assert!(sink.reports().is_empty(), "no usage record");
}

#[tokio::test]
async fn the_list_never_shows_a_base_url_or_a_key() {
    // Arrange
    let (app, _, _) = app(all_three());

    for request in [openai_list(), anthropic_list()] {
        // Act
        let response = app.clone().oneshot(request).await.unwrap();
        let body = text(response).await;

        // Assert
        for secret in [
            ANTHROPIC_URL,
            OPENAI_URL,
            VLLM_URL,
            "127.0.0.1",
            REAL_ANTHROPIC_KEY,
            OPENAI_KEY,
        ] {
            assert!(!body.contains(secret), "{secret} leaked");
        }
    }
}

#[tokio::test]
async fn pagination_parameters_are_ignored_and_the_page_is_whole() {
    // Arrange: Claude Code's gateway model discovery asks for 1000.
    let (app, _, _) = app(all_three());
    let (_, _, whole) = send(&app, anthropic_list()).await;
    let request = Request::get("/v1/models?limit=1&after_id=claude-fable-5-1")
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", ANTHROPIC_VERSION)
        .body(Body::empty())
        .unwrap();

    // Act
    let (status, _, page) = send(&app, request).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page, whole);
}

#[tokio::test]
async fn only_get_lists_models() {
    // Arrange
    let (app, _, _) = app(all_three());
    let request = Request::post(MODELS_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .body(Body::empty())
        .unwrap();

    // Act
    let response = app.oneshot(request).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}
