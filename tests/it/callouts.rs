//! The `policy` slot wired into the kernel (5c task 4): the callouts run
//! after prepare and before the budget gate, on both routes and on the
//! estimate routes. A denial holds and sends nothing; `skip` admits and
//! flags; `deny` on a timeout is a retryable 503; the first denial wins;
//! and nothing the client authenticated with, nor the provider's key,
//! reaches a callout.

use crate::common;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY, REAL_ANTHROPIC_KEY, RecordingSink, alice_store,
    gate::FakeGate,
    openai::{self, OPENAI_KEY, chat, fixture, openai_answering, untouched},
};
use garmr::{
    AppState,
    budget::{BudgetGate, settle::budget_spend},
    build_app,
    callout::{
        Grants,
        client::CalloutClient,
        policy::{PolicyCallouts, PolicyEntry},
    },
    config::OnFailure,
    money::Micros,
    policy::Enforcement,
    record::{DecisionRow, UsageRecord},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

/// A callout answering every call with `template`, expecting `calls`.
async fn callout(template: ResponseTemplate, calls: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(template)
        .expect(calls)
        .mount(&server)
        .await;
    server
}

fn allow() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(r#"{"decision":"allow"}"#)
}

fn deny(reason: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_string(format!(r#"{{"decision":"deny","reason":"{reason}"}}"#))
}

const READ_ALL: Grants = Grants {
    identity: true,
    prompt: true,
};

fn entry(name: &str, server: &MockServer, on_failure: OnFailure, grants: Grants) -> PolicyEntry {
    let url = format!("{}/check", server.uri()).parse().expect("URL");
    let client = CalloutClient::new(url, Duration::from_millis(200), None).expect("client");
    PolicyEntry::new(name, on_failure, grants, client)
}

/// `/v1/messages` against `anthropic`, with `callouts` and `gate`.
fn messages_app(
    anthropic: &MockServer,
    gate: Arc<dyn BudgetGate>,
    callouts: Vec<PolicyEntry>,
) -> (Router, Arc<RecordingSink>) {
    let sink = Arc::new(RecordingSink::default());
    let state = common::state_with_gate(&anthropic.uri(), gate)
        .with_callouts(PolicyCallouts::from_entries(callouts))
        .with_usage_sink(sink.clone());
    (build_app(state), sink)
}

/// `/v1/chat/completions` against OpenAI at `openai`, with `callouts`.
fn chat_app(
    openai: &MockServer,
    gate: Option<Arc<dyn BudgetGate>>,
    callouts: Vec<PolicyEntry>,
) -> (Router, Arc<RecordingSink>) {
    let providers = openai::providers(&openai.uri(), "http://127.0.0.1:9");
    let gate = gate.unwrap_or_else(|| openai::strict(&providers, "openai"));
    let sink = Arc::new(RecordingSink::default());
    let state = AppState::from_providers(Arc::new(alice_store()), providers, gate)
        .with_callouts(PolicyCallouts::from_entries(callouts))
        .with_usage_sink(sink.clone());
    (build_app(state), sink)
}

fn messages_request(path: &str) -> Request<Body> {
    Request::post(path)
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "model": "claude-haiku-5-5",
                "max_tokens": 100,
                "system": "be brief",
                "messages": [{"role": "user", "content": "hello there"}],
            })
            .to_string(),
        ))
        .unwrap()
}

fn chat_body() -> Value {
    openai::astra(json!({"max_completion_tokens": 100}))
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).expect("a JSON body")
}

fn only_record(sink: &RecordingSink) -> UsageRecord {
    let mut records = sink.reports();
    assert_eq!(records.len(), 1, "exactly one record");
    records.remove(0)
}

/// The record's callout rows: (name, outcome, callout reason).
fn callout_rows(record: &UsageRecord) -> Vec<(String, &'static str, Option<String>)> {
    record
        .decisions
        .iter()
        .filter(|row: &&DecisionRow| row.callout.is_some())
        .map(|row| {
            assert_eq!(row.phase, "admit", "a callout's row is an admit row");
            (
                row.callout.clone().unwrap(),
                row.outcome,
                row.callout_reason.clone(),
            )
        })
        .collect()
}

/// The JSON bodies a callout received.
async fn received(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .expect("recording")
        .iter()
        .map(|request| serde_json::from_slice(&request.body).expect("JSON"))
        .collect()
}

#[tokio::test]
async fn a_denial_on_messages_holds_and_sends_nothing_and_names_the_callout() {
    // Arrange
    let anthropic = untouched().await;
    let check = callout(deny("outside_office_hours"), 1).await;
    let gate = FakeGate::new(Enforcement::Strict, Micros::new(1_000_000));
    let (app, sink) = messages_app(
        &anthropic,
        gate.clone(),
        vec![entry("hours", &check, OnFailure::Deny, Grants::default())],
    );

    // Act
    let response = app.oneshot(messages_request("/v1/messages")).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()["x-garmr-reason"], "callout_denied");
    assert_eq!(response.headers()["x-should-retry"], "false");
    let body = json_body(response).await;
    assert_eq!(body["error"]["type"], "permission_error");
    assert_eq!(body["error"]["garmr"]["callout"], "hours");
    assert_eq!(
        body["error"]["garmr"]["callout_reason"],
        "outside_office_hours"
    );
    assert_eq!(gate.calls(), 0, "the gate never ran");
    let record = only_record(&sink);
    assert!(record.admission.is_none(), "nothing was held");
    assert_eq!(
        callout_rows(&record),
        [(
            "hours".to_owned(),
            "refused",
            Some("outside_office_hours".to_owned())
        )]
    );
}

#[tokio::test]
async fn a_denial_on_chat_completions_answers_in_openai_shape() {
    // Arrange
    let openai = untouched().await;
    let check = callout(deny("model_banned"), 1).await;
    let (app, sink) = chat_app(
        &openai,
        None,
        vec![entry("bans", &check, OnFailure::Skip, Grants::default())],
    );

    // Act
    let response = app.oneshot(chat(&chat_body())).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = json_body(response).await;
    assert_eq!(body["error"]["code"], "callout_denied");
    assert_eq!(body["error"]["garmr"]["reason"], "callout_denied");
    assert_eq!(body["error"]["garmr"]["callout"], "bans");
    assert_eq!(body["error"]["garmr"]["callout_reason"], "model_banned");
    assert!(only_record(&sink).admission.is_none());
}

#[tokio::test]
async fn a_malformed_denial_under_skip_is_still_a_denial_with_invalid_reason() {
    // Arrange: the code breaks the pattern.
    let openai = untouched().await;
    let check = callout(deny("Not Allowed!"), 1).await;
    let (app, _sink) = chat_app(
        &openai,
        None,
        vec![entry("bans", &check, OnFailure::Skip, Grants::default())],
    );

    // Act
    let response = app.oneshot(chat(&chat_body())).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = json_body(response).await;
    assert_eq!(body["error"]["garmr"]["callout_reason"], "invalid_reason");
}

#[tokio::test]
async fn skip_admits_a_failed_callout_and_flags_the_ledger_entry() {
    // Arrange
    let openai = openai_answering(
        ResponseTemplate::new(200)
            .set_body_raw(fixture("openai_chat_completion.json"), "application/json"),
    )
    .await;
    let check = callout(ResponseTemplate::new(500), 1).await;
    let (app, sink) = chat_app(
        &openai,
        None,
        vec![entry("flaky", &check, OnFailure::Skip, Grants::default())],
    );

    // Act
    let response = app.oneshot(chat(&chat_body())).await.unwrap();
    let status = response.status();
    let _ = response.into_body().collect().await.unwrap();

    // Assert
    assert_eq!(status, StatusCode::OK);
    let record = only_record(&sink);
    assert_eq!(
        callout_rows(&record),
        [("flaky".to_owned(), "skipped", None)]
    );
    let settled = budget_spend(&record).expect("settled");
    assert!(
        settled.flags.contains(&"callout_skipped"),
        "flags: {:?}",
        settled.flags
    );
}

#[tokio::test]
async fn deny_on_a_timeout_is_a_retryable_503() {
    // Arrange: slower than the entry's 200 ms.
    let openai = untouched().await;
    let check = callout(allow().set_delay(Duration::from_millis(600)), 1).await;
    let (app, _sink) = chat_app(
        &openai,
        None,
        vec![entry("slow", &check, OnFailure::Deny, Grants::default())],
    );

    // Act
    let response = app.oneshot(chat(&chat_body())).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["x-should-retry"], "true");
    assert_eq!(response.headers()["x-garmr-reason"], "callout_unavailable");
    let body = json_body(response).await;
    assert_eq!(body["error"]["garmr"]["callout"], "slow");
}

#[tokio::test]
async fn the_first_denial_wins_and_later_entries_are_never_called() {
    // Arrange
    let openai = untouched().await;
    let first = callout(allow(), 1).await;
    let second = callout(deny("no"), 1).await;
    let third = callout(allow(), 0).await;
    let (app, sink) = chat_app(
        &openai,
        None,
        vec![
            entry("first", &first, OnFailure::Deny, Grants::default()),
            entry("second", &second, OnFailure::Deny, Grants::default()),
            entry("third", &third, OnFailure::Deny, Grants::default()),
        ],
    );

    // Act
    let response = app.oneshot(chat(&chat_body())).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        callout_rows(&only_record(&sink)),
        [
            ("first".to_owned(), "allowed", None),
            ("second".to_owned(), "refused", Some("no".to_owned())),
        ]
    );
}

#[tokio::test]
async fn a_callout_never_receives_a_key_or_a_client_header() {
    // Arrange: one entry granted everything, on each route.
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&anthropic)
        .await;
    let openai = untouched().await;
    let check = callout(deny("seen"), 2).await;
    let gate = FakeGate::new(Enforcement::Strict, Micros::new(1_000_000));
    let (messages, _) = messages_app(
        &anthropic,
        gate,
        vec![entry("all", &check, OnFailure::Deny, READ_ALL)],
    );
    let (chats, _) = chat_app(
        &openai,
        None,
        vec![entry("all", &check, OnFailure::Deny, READ_ALL)],
    );

    // Act
    let mut request = messages_request("/v1/messages");
    request
        .headers_mut()
        .insert("x-custom-client", "client-secret".parse().unwrap());
    let one = messages.oneshot(request).await.unwrap();
    let two = chats.oneshot(chat(&chat_body())).await.unwrap();

    // Assert
    assert_eq!(one.status(), StatusCode::FORBIDDEN);
    assert_eq!(two.status(), StatusCode::FORBIDDEN);
    let calls = check.received_requests().await.expect("recording");
    assert_eq!(calls.len(), 2);
    for call in &calls {
        let names: Vec<String> = call
            .headers
            .iter()
            .map(|(name, _)| name.as_str().to_ascii_lowercase())
            .collect();
        for name in &names {
            assert!(
                [
                    "content-type",
                    "user-agent",
                    "content-length",
                    "host",
                    "accept"
                ]
                .contains(&name.as_str()),
                "the callout got header {name}"
            );
        }
        let body = String::from_utf8(call.body.clone()).unwrap();
        for secret in [ALICE_KEY, REAL_ANTHROPIC_KEY, OPENAI_KEY, "client-secret"] {
            assert!(!body.contains(secret), "the callout got {secret}");
        }
    }
    // The granted fields did arrive: identity slugs and the text.
    let bodies = received(&check).await;
    assert_eq!(bodies[0]["endpoint"], "messages");
    assert_eq!(bodies[0]["identity"]["member"], "alice");
    assert_eq!(
        bodies[0]["messages"],
        json!([
            {"role": "system", "text": "be brief"},
            {"role": "user", "text": "hello there"},
        ])
    );
    assert_eq!(bodies[1]["endpoint"], "chat_completions");
    assert_eq!(bodies[1]["model"], "gpt-6-astra");
    assert_eq!(bodies[1]["estimate"], false);
}

#[tokio::test]
async fn the_callout_gets_the_estimate_admission_would_make() {
    // Arrange: the request's own cost header (on a stream, the admission
    // estimate) is the figure to match.
    let openai = openai_answering(
        ResponseTemplate::new(200)
            .set_body_raw(fixture("openai_chat_stream.sse"), "text/event-stream"),
    )
    .await;
    let check = callout(allow(), 1).await;
    let (app, _sink) = chat_app(
        &openai,
        None,
        vec![entry("seen", &check, OnFailure::Deny, Grants::default())],
    );

    // Act
    let response = app
        .oneshot(chat(&openai::astra(json!({
            "max_completion_tokens": 100,
            "stream": true,
        }))))
        .await
        .unwrap();
    let cost = response.headers()["x-garmr-cost-usd"]
        .to_str()
        .unwrap()
        .to_owned();
    let _ = response.into_body().collect().await.unwrap();

    // Assert
    let bodies = received(&check).await;
    assert_eq!(bodies[0]["cost_estimate_usd"], cost.as_str());
}

#[tokio::test]
async fn the_estimate_route_reports_a_denial_as_not_admitted() {
    // Arrange
    let openai = untouched().await;
    let check = callout(deny("over_quota"), 1).await;
    let (app, sink) = chat_app(
        &openai,
        None,
        vec![entry("quota", &check, OnFailure::Deny, Grants::default())],
    );
    let request = Request::post("/garmr/v1/estimate/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(chat_body().to_string()))
        .unwrap();

    // Act
    let response = app.oneshot(request).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["admitted"], false);
    assert_eq!(body["refusal"]["reason"], "callout_denied");
    assert_eq!(body["refusal"]["callout"], "quota");
    assert_eq!(body["refusal"]["callout_reason"], "over_quota");
    assert!(body["estimate"].is_null());
    assert_eq!(received(&check).await[0]["estimate"], true);
    assert!(sink.reports().is_empty(), "the estimate records nothing");
}

#[tokio::test]
async fn an_unknown_role_is_refused_before_any_entry_is_called() {
    // Arrange
    let openai = untouched().await;
    let check = callout(allow(), 0).await;
    let (app, _sink) = chat_app(
        &openai,
        None,
        vec![entry("reader", &check, OnFailure::Skip, READ_ALL)],
    );
    let body = json!({
        "model": "gpt-6-astra",
        "max_completion_tokens": 100,
        "messages": [{"role": "narrator", "content": "hi"}],
    });

    // Act
    let response = app.oneshot(chat(&body)).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["param"], "messages");
}

#[tokio::test]
async fn a_key_rendered_into_the_prompt_is_refused_naming_it_when_an_entry_reads_the_prompt() {
    // Arrange: vLLM renders `documents` into the prompt; the callout could
    // not be shown it, so the request is refused before any entry is called.
    let openai = untouched().await;
    let check = callout(allow(), 0).await;
    let (app, sink) = chat_app(
        &openai,
        None,
        vec![entry("reader", &check, OnFailure::Skip, READ_ALL)],
    );
    let mut body = chat_body();
    body["documents"] = json!([{"title": "notes", "text": "unseen by the callout"}]);

    // Act
    let response = app.oneshot(chat(&body)).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = json_body(response).await;
    assert_eq!(body["error"]["param"], "documents");
    assert!(!body.to_string().contains("unseen by the callout"));
    assert!(only_record(&sink).admission.is_none());
}

#[tokio::test]
async fn a_key_rendered_into_the_prompt_is_not_read_when_no_entry_reads_the_prompt() {
    // Arrange: a metadata entry never reads the messages, so the body is
    // not judged by the message reader at all.
    let openai = untouched().await;
    let check = callout(deny("model_banned"), 1).await;
    let (app, _sink) = chat_app(
        &openai,
        None,
        vec![entry("bans", &check, OnFailure::Skip, Grants::default())],
    );
    let mut body = chat_body();
    body["chat_template"] = json!("{{ messages }}");

    // Act
    let response = app.oneshot(chat(&body)).await.unwrap();

    // Assert: the entry was called and answered.
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}
