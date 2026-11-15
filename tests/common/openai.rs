//! A fake OpenAI and Ollama behind the gateway, for the
//! `/v1/chat/completions` tests.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{Request, header},
    response::Response,
};
use garmr::{
    AppState,
    budget::{AllowAll, BudgetGate, DEFAULT_SERVER_TOOL_USES},
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    money::Micros,
    policy::Enforcement,
    pricing::PriceBook,
    provider::Providers,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use super::{ALICE_KEY, RecordingSink, alice_store, gate::FakeGate};

/// The operator's OpenAI key; only the upstream may ever see it.
pub const OPENAI_KEY: &str = "sk-openai-real-operator-key";
pub const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";
pub const OLLAMA_MODEL: &str = "llama3.1:latest";
pub const OLLAMA_MAX_OUTPUT: u64 = 8192;
pub const CHAT_PATH: &str = "/v1/chat/completions";

/// Anthropic (never reached here), OpenAI on its catalog with a Bearer
/// key, and a keyless, config-priced Ollama.
pub fn providers(openai: &str, ollama: &str) -> Arc<Providers> {
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[upstream]
base_url = "http://127.0.0.1:9"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{openai}/v1"
api_key_env = "{OPENAI_KEY_ENV}"
catalog = "openai"

[[providers]]
slug = "ollama"
format = "openai_chat"
base_url = "{ollama}/v1"
quirks = ["ollama"]
[providers.models."{OLLAMA_MODEL}"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 131072
max_output_tokens = {OLLAMA_MAX_OUTPUT}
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
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    )
}

/// `slug`'s base prices, as the gate's one book.
pub fn book(providers: &Providers, slug: &str) -> Arc<PriceBook> {
    let prices = providers
        .get(slug)
        .and_then(|p| p.prices())
        .expect("prices");
    Arc::new(PriceBook::new(Arc::clone(prices), Vec::new()))
}

/// The gateway with `budget` deciding admission, recording into a sink.
pub fn app(providers: Arc<Providers>, budget: Arc<dyn BudgetGate>) -> (Router, Arc<RecordingSink>) {
    let sink = Arc::new(RecordingSink::default());
    let state = AppState::from_providers(Arc::new(alice_store()), providers, budget)
        .with_usage_sink(sink.clone());
    (build_app(state), sink)
}

/// A strict gate pricing from `slug`'s book, with room for any request.
pub fn strict(providers: &Providers, slug: &str) -> Arc<FakeGate> {
    FakeGate::priced_by(
        Enforcement::Strict,
        Micros::new(1_000_000_000),
        book(providers, slug),
    )
}

/// A chat request with `body`, authenticated as Alice with a Bearer key
/// (as the OpenAI SDKs send it).
pub fn chat(body: &Value) -> Request<Body> {
    Request::post(CHAT_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

pub fn astra(extra: Value) -> Value {
    let mut body = json!({
        "model": "gpt-6-astra",
        "messages": [{"role": "user", "content": "hi"}],
    });
    if let (Some(body), Some(extra)) = (body.as_object_mut(), extra.as_object()) {
        body.extend(extra.clone());
    }
    body
}

pub async fn text(response: Response) -> String {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// The only request the fake received, as JSON, with its headers.
pub async fn only_request(server: &MockServer) -> (axum::http::HeaderMap, Vec<u8>) {
    let received = server.received_requests().await.expect("recording");
    assert_eq!(received.len(), 1, "one request upstream");
    let request = &received[0];
    let mut headers = axum::http::HeaderMap::new();
    for (name, value) in &request.headers {
        headers.append(
            header::HeaderName::from_bytes(name.as_str().as_bytes()).unwrap(),
            header::HeaderValue::from_bytes(value.as_bytes()).unwrap(),
        );
    }
    (headers, request.body.clone())
}

pub async fn openai_answering(template: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHAT_PATH))
        .respond_with(template)
        .mount(&server)
        .await;
    server
}

/// A fake that must never be called.
pub async fn untouched() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    server
}

pub fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("tests/fixtures/{name}")).expect("fixture")
}

/// `gate::allow_all` pricing from `slug`'s book.
pub fn allow_all_for(providers: &Providers, slug: &str) -> Arc<AllowAll> {
    Arc::new(AllowAll::new(
        book(providers, slug),
        DEFAULT_SERVER_TOOL_USES,
    ))
}
