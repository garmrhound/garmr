//! The kernel's fixed phases (milestone 5a, slice 1): what each early phase
//! decides, and what the one usage record says when a phase ends the
//! request. Both routes run the same sequence: pin, read, route, prepare,
//! admit, rewrite, send.

use crate::common;

use std::{
    io,
    sync::{Arc, Mutex},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY, RecordingSink, alice_store,
    gate::{self, FakeGate},
    openai::{self, CHAT_PATH, OLLAMA_MODEL, chat},
};
use garmr::{
    AppState,
    budget::{AdmitError, BudgetScope},
    build_app,
    config::{Config, DATABASE_URL_ENV},
    period::Period,
    provider::Providers,
    proxy::context::DECISION_TARGET,
    record::UsageRecord,
    request_id::REQUEST_ID_HEADER,
};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;
use tracing_subscriber::EnvFilter;
use wiremock::ResponseTemplate;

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

/// Collects what a tracing subscriber writes.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// A JSON subscriber writing here, with decision records on and the
    /// request's span (info) kept, so each record carries its request ID.
    /// Set with `set_default`, it reaches the admission task only because
    /// `#[tokio::test]` runs every task on the test's own thread: a
    /// `multi_thread` flavour would lose the admit records.
    fn subscriber(&self) -> impl tracing::Subscriber + Send + Sync {
        let writer = self.clone();
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(EnvFilter::new(format!("info,{DECISION_TARGET}=debug")))
            .with_writer(move || writer.clone())
            .finish()
    }

    /// Every log line written.
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }

    /// The decision records written, in order.
    fn decisions(&self) -> Vec<serde_json::Value> {
        self.text()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a JSON line"))
            .filter(|line| line["target"] == DECISION_TARGET)
            .collect()
    }
}

/// Each record's phase, outcome, provider, reason and upstream status.
fn summary(decisions: &[serde_json::Value]) -> Vec<serde_json::Value> {
    decisions
        .iter()
        .map(|line| {
            let fields = &line["fields"];
            json!([
                fields["phase"],
                fields["outcome"],
                fields["provider"],
                fields["reason"],
                fields["upstream_status"],
            ])
        })
        .collect()
}

/// The record's decisions in [`summary`]'s shape, so the two compare.
fn rows(record: &UsageRecord) -> Vec<serde_json::Value> {
    record
        .decisions
        .iter()
        .map(|row| {
            json!([
                row.phase,
                row.outcome,
                row.provider,
                row.reason.map(|reason| reason.as_str()),
                row.status,
            ])
        })
        .collect()
}

/// The record carries exactly the decisions the log wrote, in order and
/// in time order (5a slice 5: what the decision store keeps).
fn assert_record_matches_log(record: &UsageRecord, captured: &Captured) {
    assert_eq!(rows(record), summary(&captured.decisions()));
    assert!(
        record
            .decisions
            .windows(2)
            .all(|pair| pair[0].at <= pair[1].at),
        "in time order"
    );
}

#[tokio::test]
async fn each_phase_of_an_answered_request_writes_its_decision_in_the_request_span() {
    // Arrange: a config-priced provider that answers, and a prompt marker
    // that must never reach a record.
    let marker = "decision-record-prompt-marker";
    let ollama = openai::openai_answering(ResponseTemplate::new(200).set_body_raw(
        openai::fixture("ollama_chat_completion.json"),
        "application/json",
    ))
    .await;
    let providers = openai::providers("http://127.0.0.1:9", &ollama.uri());
    let gate = openai::allow_all_for(&providers, "ollama");
    let (app, sink) = openai::app(providers, gate);
    let body = json!({
        "model": OLLAMA_MODEL,
        "messages": [{"role": "user", "content": marker}],
    });
    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(captured.subscriber());

    // Act
    let response = app.oneshot(chat(&body)).await.unwrap();
    let request_id = response.headers()[REQUEST_ID_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    response.into_body().collect().await.unwrap();

    // Assert: read, route, admit and send, in order, by stable names.
    let decisions = captured.decisions();
    assert_eq!(
        summary(&decisions),
        [
            json!(["read", "accepted", null, null, null]),
            json!(["route", "routed", "ollama", null, null]),
            json!(["admit", "admitted", "ollama", null, null]),
            json!(["send", "answered", "ollama", null, 200]),
        ]
    );
    for decision in &decisions {
        assert_eq!(decision["span"]["request_id"], request_id.as_str());
    }
    assert!(
        !captured.text().contains(marker),
        "no prompt in any log line"
    );
    let record = only_record(&sink);
    assert_record_matches_log(&record, &captured);
    assert!(
        !format!("{:?}", record.decisions).contains(marker),
        "no prompt in the record's decisions"
    );
}

#[tokio::test]
async fn a_chat_model_nothing_routes_records_the_route_phase_refusing_it() {
    // Arrange
    let providers = openai::providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let (app, sink) = app(providers);
    let body = json!({"model": "claude-sonnet-5-5", "messages": []});
    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(captured.subscriber());

    // Act
    let response = app.oneshot(chat(&body)).await.unwrap();

    // Assert: the read accepted it, the route refused it, and no later
    // phase ran.
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        summary(&captured.decisions()),
        [
            json!(["read", "accepted", null, null, null]),
            json!(["route", "refused", null, "model_not_found", null]),
        ]
    );
    assert_record_matches_log(&only_record(&sink), &captured);
}

#[tokio::test]
async fn a_bad_messages_body_records_the_read_phase_refusing_it_with_the_clients_reason() {
    // Arrange
    let providers = openai::providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let (app, sink) = app(providers);
    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(captured.subscriber());

    // Act
    let response = app.oneshot(messages("not json")).await.unwrap();

    // Assert: the record's reason is the one the client was sent.
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let reason = response.headers()["x-garmr-reason"].to_str().unwrap();
    assert_eq!(
        summary(&captured.decisions()),
        [json!(["read", "refused", "anthropic", reason, null])]
    );
    assert_record_matches_log(&only_record(&sink), &captured);
}

#[tokio::test]
async fn a_budget_refusal_records_the_admit_phase_refusing_it() {
    // Arrange: the member's daily budget is spent.
    let providers = openai::providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let gate = FakeGate::refusing(AdmitError::Exhausted {
        scope: BudgetScope::Developer,
        period: Period::Daily,
    });
    let (app, sink) = openai::app(providers, gate);
    let body = json!({"model": OLLAMA_MODEL, "messages": []});
    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(captured.subscriber());

    // Act
    let response = app.oneshot(chat(&body)).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let decisions = summary(&captured.decisions());
    assert_eq!(
        decisions.last(),
        Some(&json!([
            "admit",
            "refused",
            "ollama",
            "budget_exhausted",
            null
        ]))
    );
    assert!(
        decisions.iter().all(|decision| decision[0] != "send"),
        "nothing was sent: {decisions:?}"
    );
    assert_record_matches_log(&only_record(&sink), &captured);
}

#[tokio::test]
async fn an_operator_key_the_provider_rejects_records_the_send_phase_failing_with_its_status() {
    // Arrange: the provider answers 401, which Garmr turns into a 502.
    let ollama = openai::openai_answering(ResponseTemplate::new(401)).await;
    let providers = openai::providers("http://127.0.0.1:9", &ollama.uri());
    let gate = openai::allow_all_for(&providers, "ollama");
    let (app, sink) = openai::app(providers, gate);
    let body = json!({"model": OLLAMA_MODEL, "messages": []});
    let captured = Captured::default();
    let _guard = tracing::subscriber::set_default(captured.subscriber());

    // Act
    let response = app.oneshot(chat(&body)).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let reason = response.headers()["x-garmr-reason"].to_str().unwrap();
    let decisions = summary(&captured.decisions());
    assert_eq!(
        decisions.last(),
        Some(&json!(["send", "failed", "ollama", reason, 401]))
    );
    assert_record_matches_log(&only_record(&sink), &captured);
}
