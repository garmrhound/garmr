//! The pre-flight cost read (milestone 5a slice 4, part D):
//! `POST /garmr/v1/estimate/messages` and
//! `POST /garmr/v1/estimate/chat/completions` answer what the same request
//! would be estimated at and hold, and whether it would be admitted now,
//! holding, sending and recording nothing. Against the real in-memory gate
//! (ephemeral mode's dev key, a strict daily cap) and fake providers.
//!
//! Acceptance, one test per format: the estimate and hold it reports equal
//! what the same real request then takes (its `x-garmr-cost-usd` on a
//! stream, which is the admission estimate, and what its hold leaves in
//! `x-garmr-budget-remaining-usd`).

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use std::sync::Arc;

use garmr::{
    AppState, build_app,
    control::{
        ControlCache,
        dev::{DevKey, EphemeralSource, dev_snapshot},
    },
    metrics::{Gauges, Metrics, MetricsSink, ModelLabels, render},
    money::Micros,
    record::outbox::Outbox,
    store::memory_store,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use crate::ephemeral::{DEV_KEY, budget, dev_gateway, providers, send};

const DEV_DAILY_USD_ENV: &str = "GARMR_DEV_DAILY_USD";
const DEV_KEY_ENV: &str = "GARMR_DEV_KEY";

fn messages_body() -> Value {
    json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 1000,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
    })
}

fn chat_body() -> Value {
    json!({
        "model": "gpt-6-astra",
        "max_completion_tokens": 100,
        "stream": true,
        "messages": [{"role": "user", "content": "hi"}],
    })
}

fn post(path: &str, body: &Value) -> Request<Body> {
    Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {DEV_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn send_with_headers(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    // Read the stream to its end, as a client would.
    let _ = response.into_body().collect().await.unwrap();
    (status, headers)
}

fn usd(value: &Value) -> Micros {
    Micros::parse_usd(value.as_str().expect("a decimal string")).expect("dollars")
}

fn header_usd(headers: &HeaderMap, name: &str) -> Micros {
    Micros::parse_usd(headers[name].to_str().unwrap()).expect("dollars")
}

/// A fake Anthropic and OpenAI that stream `calls` answers each.
async fn upstreams(anthropic_calls: u64, openai_calls: u64) -> (MockServer, MockServer) {
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    std::fs::read_to_string("tests/fixtures/stream_complete.sse").unwrap(),
                ),
        )
        .expect(anthropic_calls)
        .mount(&anthropic)
        .await;
    let openai = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(
                    std::fs::read_to_string("tests/fixtures/openai_chat_stream.sse").unwrap(),
                ),
        )
        .expect(openai_calls)
        .mount(&openai)
        .await;
    (anthropic, openai)
}

fn gateway(anthropic: &MockServer, openai: &MockServer, daily_usd: &str) -> Router {
    dev_gateway(
        providers(&anthropic.uri(), &openai.uri()),
        &[(DEV_KEY_ENV, DEV_KEY), (DEV_DAILY_USD_ENV, daily_usd)],
    )
}

/// The estimate of `body` on `estimate_path`, then the same body sent for
/// real on `real_path`: the estimate's cost and hold equal the real
/// request's estimate header and what its hold leaves.
async fn the_estimate_is_what_the_real_request_takes(
    estimate_path: &str,
    real_path: &str,
    body: &Value,
    upstreams: (MockServer, MockServer),
) {
    // Arrange
    let (anthropic, openai) = upstreams;
    let app = gateway(&anthropic, &openai, "5");
    let limit = Micros::parse_usd("5").unwrap();

    // Act
    let (status, estimated) = send(&app, post(estimate_path, body)).await;
    let (real_status, real) = send_with_headers(&app, post(real_path, body)).await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{estimated}");
    assert_eq!(real_status, StatusCode::OK);
    assert_eq!(estimated["admitted"], true);
    assert!(estimated.get("enforcement").is_none(), "not in the headers");
    assert!(
        estimated.get("during_outage").is_none(),
        "not in the headers"
    );
    assert_eq!(estimated["estimate"]["basis"], "estimate");
    assert_eq!(real["x-garmr-cost-basis"], "estimate");
    let estimate = usd(&estimated["estimate"]["cost_usd"]);
    let hold = usd(&estimated["hold"]["usd"]);
    assert_eq!(estimate, header_usd(&real, "x-garmr-cost-usd"));
    assert_eq!(hold, estimate, "strict holds the estimate");
    assert_eq!(
        limit.checked_sub(hold).unwrap(),
        header_usd(&real, "x-garmr-budget-remaining-usd"),
        "the hold leaves what the real request's hold leaves"
    );
    assert_eq!(
        usd(&estimated["tightest"]["usd"]["remaining_usd"]),
        header_usd(&real, "x-garmr-budget-remaining-usd")
    );
    assert_eq!(
        estimated["tightest"]["usd"]["scope"],
        real["x-garmr-budget-remaining-usd-for"]
            .to_str()
            .unwrap()
            .split('/')
            .next()
            .unwrap()
    );
}

#[tokio::test]
async fn a_messages_estimate_is_what_the_real_request_holds() {
    the_estimate_is_what_the_real_request_takes(
        "/garmr/v1/estimate/messages",
        "/v1/messages",
        &messages_body(),
        upstreams(1, 0).await,
    )
    .await;
}

#[tokio::test]
async fn a_chat_estimate_is_what_the_real_request_holds() {
    the_estimate_is_what_the_real_request_takes(
        "/garmr/v1/estimate/chat/completions",
        "/v1/chat/completions",
        &chat_body(),
        upstreams(0, 1).await,
    )
    .await;
}

#[tokio::test]
async fn estimates_hold_send_and_record_nothing() {
    // Arrange: neither provider may be called.
    let (anthropic, openai) = upstreams(0, 0).await;
    let app = gateway(&anthropic, &openai, "5");
    let (_, before) = send(&app, budget(DEV_KEY)).await;

    // Act
    for _ in 0..3 {
        let (status, _) = send(&app, post("/garmr/v1/estimate/messages", &messages_body())).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = send(
            &app,
            post("/garmr/v1/estimate/chat/completions", &chat_body()),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
    let (_, after) = send(&app, budget(DEV_KEY)).await;

    // Assert: the budget is untouched (the mocks check no call was made).
    assert_eq!(after["budgets"], before["budgets"]);
}

#[tokio::test]
async fn a_refused_estimate_says_why_and_when_the_budget_resets_and_shows_no_budget() {
    // Arrange: a $0 daily cap refuses everything.
    let (anthropic, openai) = upstreams(0, 0).await;
    let app = gateway(&anthropic, &openai, "0");

    // Act
    let (status, estimated) =
        send(&app, post("/garmr/v1/estimate/messages", &messages_body())).await;

    // Assert: a 200 (the estimate is the answer), refused, with the
    // estimate still given and no budget figures.
    assert_eq!(status, StatusCode::OK, "{estimated}");
    assert_eq!(estimated["admitted"], false);
    assert_eq!(estimated["refusal"]["reason"], "budget_exhausted");
    assert!(
        estimated["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("daily budget exhausted for this member"),
        "{estimated}"
    );
    assert!(estimated["refusal"]["resets_at"].is_string(), "{estimated}");
    assert!(usd(&estimated["estimate"]["cost_usd"]) > Micros::ZERO);
    assert_eq!(estimated["budgets"], json!([]));
    assert_eq!(estimated["tightest"]["usd"], Value::Null);
}

#[tokio::test]
async fn estimate_errors_come_in_each_endpoint_s_own_shape() {
    // Arrange
    let (anthropic, openai) = upstreams(0, 0).await;
    let app = gateway(&anthropic, &openai, "5");
    let unrouted = json!({"model": "no-such-model", "messages": []});

    // Act
    let (bad_status, bad) = send(
        &app,
        Request::post("/garmr/v1/estimate/messages")
            .header(header::AUTHORIZATION, format!("Bearer {DEV_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{not json"))
            .unwrap(),
    )
    .await;
    let (unrouted_status, unrouted) =
        send(&app, post("/garmr/v1/estimate/chat/completions", &unrouted)).await;
    let (no_key_status, no_key) = send(
        &app,
        Request::post("/garmr/v1/estimate/chat/completions")
            .body(Body::from(chat_body().to_string()))
            .unwrap(),
    )
    .await;

    // Assert: Anthropic's shape on the Messages estimate, OpenAI's on the
    // Chat Completions one, as the real routes answer.
    assert_eq!(bad_status, StatusCode::BAD_REQUEST);
    assert_eq!(bad["type"], "error", "{bad}");
    assert_eq!(unrouted_status, StatusCode::NOT_FOUND);
    assert_eq!(unrouted["error"]["code"], "model_not_found", "{unrouted}");
    assert_eq!(no_key_status, StatusCode::UNAUTHORIZED);
    assert_eq!(no_key["error"]["code"], "invalid_api_key", "{no_key}");
}

/// As [`gateway`], counting into `metrics` the way `main` wires it.
fn counted(anthropic: &MockServer, openai: &MockServer, metrics: &Arc<Metrics>) -> Router {
    let providers = providers(&anthropic.uri(), &openai.uri());
    let lookup = |name: &str| (name == DEV_KEY_ENV).then(|| DEV_KEY.to_owned());
    let EphemeralSource::Dev(settings) = EphemeralSource::from_env(lookup).expect("valid") else {
        panic!("the dev identity");
    };
    let key = DevKey::resolve(settings.key).expect("key");
    let snapshot = dev_snapshot(key.sha256(), settings.daily_limit, &providers.catalogs());
    let cache = Arc::new(ControlCache::new(snapshot));
    let (gate, money) = memory_store(Arc::clone(&cache), 10);
    let sink = Outbox::gateway(
        Some(Arc::new(MetricsSink::new(
            Arc::clone(metrics),
            Arc::new(ModelLabels::from_providers(&providers)),
        ))),
        Arc::new(money),
    );
    build_app(
        AppState::from_providers(cache, providers, Arc::new(gate))
            .with_usage_sink(Arc::new(sink))
            .with_metrics(Arc::clone(metrics)),
    )
}

#[tokio::test]
async fn estimates_are_counted_as_estimates_never_as_requests_or_refusals() {
    // Arrange
    let (anthropic, openai) = upstreams(0, 0).await;
    let metrics = Arc::new(Metrics::new(false));
    let app = counted(&anthropic, &openai, &metrics);

    // Act: one admitted, one failed (no provider serves the model).
    let (admitted, _) = send(&app, post("/garmr/v1/estimate/messages", &messages_body())).await;
    let (failed, _) = send(
        &app,
        post("/garmr/v1/estimate/chat/completions", &json!({"model": 1})),
    )
    .await;

    // Assert
    assert_eq!(admitted, StatusCode::OK);
    assert_eq!(failed, StatusCode::NOT_FOUND);
    let text = render(&metrics, &Gauges::default());
    assert!(
        text.contains("garmr_estimates_total{outcome=\"admitted\"} 1\n"),
        "{text}"
    );
    assert!(
        text.contains("garmr_estimates_total{outcome=\"refused\"} 0\n"),
        "{text}"
    );
    assert!(
        text.contains("garmr_estimates_total{outcome=\"failed\"} 1\n"),
        "{text}"
    );
    assert!(
        !text
            .lines()
            .any(|line| line.starts_with("garmr_requests_total{")),
        "no request counted: {text}"
    );
    assert!(
        text.lines()
            .filter(|line| line.starts_with("garmr_admission_refusals_total{"))
            .all(|line| line.ends_with(" 0")),
        "no refusal counted: {text}"
    );
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn a_tool_calls_only_member_budget_is_omitted_from_estimate() {
    // Arrange: an ephemeral gateway seeded with a tool-calls-only member budget.
    let secret = "sk-garmr-tool-calls-only-estimate-alice";
    let source = format!(
        r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[teams]]
org = "acme"
slug = "payments"
name = "Payments"

[[members]]
org = "acme"
slug = "alice"
display_name = "Alice"

[[memberships]]
org = "acme"
team = "payments"
member = "alice"

[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "laptop"
key_sha256 = "{hash}"

[[budgets]]
org = "acme"
scope = "member"
team = "payments"
member = "alice"
period = "daily"
limit_tool_calls = 50
"#,
        hash = hex::encode(garmr::identity::hash_key(secret)),
    );
    let seed = garmr::admin::seed::Seed::parse(&source).expect("parse seed");
    let providers = providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let snapshot = seed
        .snapshot(&providers.catalogs(), time::UtcDateTime::now())
        .expect("snapshot");
    let cache = Arc::new(ControlCache::new(snapshot));
    let (gate, sink) = memory_store(cache.clone(), 10);
    let state = AppState::from_providers(cache, providers, Arc::new(gate))
        .with_usage_sink(Arc::new(Outbox::gateway(None, Arc::new(sink))));
    let app = build_app(state);
    let req = Request::post("/garmr/v1/estimate/messages")
        .header("x-api-key", secret)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(messages_body().to_string()))
        .unwrap();

    // Act
    let (status, body) = send(&app, req).await;

    // Assert: admitted with no all-null ghost entry in budgets.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["admitted"], true);
    assert_eq!(body["budgets"], json!([]));
    assert_eq!(body["tightest"], json!({"usd": null, "tokens": null}));
}
