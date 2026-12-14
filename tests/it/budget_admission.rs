//! Budget admission in the proxy: what is refused before anything reaches
//! Anthropic, under each strategy, and the ticket every record carries.

use crate::common;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY, RefusingUpstream,
    gate::{FakeGate, allow_all},
    gateway_with_gate,
};
use std::time::Duration;

use garmr::{budget::AdmitError, money::Micros, policy::Enforcement, record::UsageRecord};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

/// $1,000: room for any single request.
const PLENTY: Micros = Micros::new(1_000_000_000);
const ONE_CENT: Micros = Micros::new(10_000);
const EXHAUSTED: &str = "daily budget exhausted for this member";

fn request(body: &str) -> Request<Body> {
    Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

/// A Sonnet request allowed `max_tokens` of output.
fn messages(max_tokens: u64) -> Request<Body> {
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": max_tokens,
        "messages": [{"role": "user", "content": "hi"}],
    });
    request(&body.to_string())
}

/// An Anthropic that answers 200 with a request ID, expecting `calls` calls.
async fn anthropic(calls: u64) -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("request-id", "req_011CUpstream")
                .set_body_json(json!({
                    "type": "message",
                    "model": "claude-sonnet-5-5",
                    "usage": {"input_tokens": 3, "output_tokens": 2},
                })),
        )
        .expect(calls)
        .mount(&upstream)
        .await;
    upstream
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

fn only(records: Vec<UsageRecord>) -> UsageRecord {
    assert_eq!(records.len(), 1, "{records:?}");
    records.into_iter().next().unwrap()
}

#[tokio::test]
async fn strict_refuses_a_request_that_does_not_fit_before_anthropic_sees_it() {
    // Arrange
    let upstream = anthropic(0).await;
    let gate = FakeGate::new(Enforcement::Strict, ONE_CENT);
    let (app, sink) = gateway_with_gate(&upstream.uri(), gate.clone());

    // Act: 64k output tokens of Sonnet is far more than a cent.
    let (status, body) = send(app, messages(64_000)).await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["type"], "permission_error");
    assert_eq!(body["error"]["message"], EXHAUSTED);
    assert_eq!(gate.spent(), Micros::ZERO, "nothing held for a refusal");
    let record = only(sink.reports());
    assert_eq!(record.status, Some(StatusCode::FORBIDDEN));
    assert_eq!(record.admission, None, "a refused request has no ticket");
}

#[tokio::test]
async fn strict_admits_a_request_that_fits_and_holds_its_estimate() {
    // Arrange
    let upstream = anthropic(1).await;
    let gate = FakeGate::new(Enforcement::Strict, PLENTY);
    let (app, sink) = gateway_with_gate(&upstream.uri(), gate.clone());

    // Act
    let (status, _) = send(app, messages(64)).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let admission = only(sink.reports()).admission.expect("ticket");
    assert_eq!(admission.enforcement, Enforcement::Strict);
    assert!(admission.held > Micros::ZERO);
    assert_eq!(admission.held, admission.estimated_cost);
    assert_eq!(gate.spent(), admission.held);
}

#[tokio::test]
async fn loose_sends_a_request_bigger_than_the_room_left_holding_nothing() {
    // Arrange: nine tenths of a cent spent of one cent.
    let upstream = anthropic(1).await;
    let gate = FakeGate::new(Enforcement::Loose, ONE_CENT);
    gate.set_spent(Micros::new(9_000));
    let (app, sink) = gateway_with_gate(&upstream.uri(), gate.clone());

    // Act
    let (status, _) = send(app, messages(64_000)).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let admission = only(sink.reports()).admission.expect("ticket");
    assert_eq!(admission.enforcement, Enforcement::Loose);
    assert_eq!(admission.held, Micros::ZERO);
    assert!(
        admission.estimated_cost > ONE_CENT,
        "the estimate is still known"
    );
}

#[tokio::test]
async fn loose_refuses_once_the_budget_is_used_up() {
    // Arrange
    let upstream = anthropic(0).await;
    let gate = FakeGate::new(Enforcement::Loose, ONE_CENT);
    gate.set_spent(ONE_CENT);
    let (app, sink) = gateway_with_gate(&upstream.uri(), gate);

    // Act: even the smallest request.
    let (status, body) = send(app, messages(1)).await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"]["message"], EXHAUSTED);
    assert_eq!(only(sink.reports()).admission, None);
}

#[tokio::test]
async fn an_unreachable_budget_store_in_block_mode_is_a_503() {
    // Arrange
    let upstream = anthropic(0).await;
    let gate = FakeGate::refusing(AdmitError::StoreUnavailable);
    let (app, _) = gateway_with_gate(&upstream.uri(), gate);

    // Act
    let (status, body) = send(app, messages(64)).await;

    // Assert
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["type"], "api_error");
    assert_eq!(
        body["error"]["message"],
        "budget service is temporarily unavailable"
    );
}

#[tokio::test]
async fn an_unpriced_model_under_the_block_policy_is_a_403() {
    // Arrange
    let upstream = anthropic(0).await;
    let gate = FakeGate::refusing(AdmitError::ModelNotPriced);
    let (app, _) = gateway_with_gate(&upstream.uri(), gate);

    // Act
    let (status, body) = send(app, messages(64)).await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        body["error"]["message"],
        "model is not in the gateway price catalog"
    );
}

#[tokio::test]
async fn a_bad_body_is_a_400_and_never_reaches_the_gate() {
    // Arrange
    let max_tokens = "max_tokens is required and must be a positive integer";
    let cases = [
        (r#"{"model":"claude-sonnet-5-5","messages":[]}"#, max_tokens),
        (
            r#"{"model":"claude-sonnet-5-5","max_tokens":0}"#,
            max_tokens,
        ),
        ("not json", "request body is not a JSON object"),
        (
            r#"{"model":"claude-sonnet-5-5","max_tokens":1,"MAX_TOKENS":4096}"#,
            "request body spells a known field in another case",
        ),
    ];
    for (body, message) in cases {
        let upstream = anthropic(0).await;
        let gate = FakeGate::new(Enforcement::Strict, PLENTY);
        let (app, sink) = gateway_with_gate(&upstream.uri(), gate.clone());

        // Act
        let (status, response) = send(app, request(body)).await;

        // Assert
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(response["error"]["type"], "invalid_request_error");
        assert_eq!(
            response["error"]["message"],
            format!("invalid request: {message}")
        );
        assert_eq!(gate.calls(), 0, "{body}");
        assert_eq!(only(sink.reports()).admission, None);
    }
}

#[tokio::test]
async fn the_ticket_and_anthropic_request_id_reach_the_record() {
    // Arrange
    let upstream = anthropic(1).await;
    let (app, sink) = gateway_with_gate(&upstream.uri(), allow_all());

    // Act
    let (status, _) = send(app, messages(64)).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let record = only(sink.reports());
    assert!(record.admission.is_some());
    assert_eq!(
        record.upstream_request_id.as_deref(),
        Some("req_011CUpstream")
    );
}

#[tokio::test]
async fn the_ticket_reaches_the_record_when_anthropic_fails() {
    // Arrange: an error status with a malformed ID, then an Anthropic that
    // can't be reached.
    let failing = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(529).insert_header("request-id", "req bad id"))
        .mount(&failing)
        .await;
    let refusing = RefusingUpstream::bind();

    for (base_url, expected_id) in [
        (failing.uri(), Some("invalid")),
        (refusing.url().to_owned(), None),
    ] {
        let (app, sink) = gateway_with_gate(&base_url, allow_all());

        // Act
        let (status, _) = send(app, messages(64)).await;

        // Assert
        let record = only(sink.reports());
        assert_ne!(status, StatusCode::OK);
        assert!(
            record.admission.is_some(),
            "{base_url}: the ticket survives"
        );
        assert_eq!(
            record.upstream_request_id.as_deref(),
            expected_id,
            "{base_url}"
        );
    }
}

#[tokio::test]
async fn every_admitted_request_holds_its_own_estimate() {
    // Arrange
    let upstream = anthropic(3).await;
    let gate = FakeGate::new(Enforcement::Strict, PLENTY);
    let (app, sink) = gateway_with_gate(&upstream.uri(), gate.clone());

    // Act
    for _ in 0..3 {
        send(app.clone(), messages(64)).await;
    }

    // Assert
    let total = sink
        .reports()
        .into_iter()
        .map(|record| record.admission.expect("ticket").held)
        .try_fold(Micros::ZERO, Micros::checked_add)
        .expect("no overflow");
    assert!(total > Micros::ZERO);
    assert_eq!(gate.spent(), total);
}

#[tokio::test]
async fn a_client_leaving_during_admission_leaves_one_record_with_its_ticket() {
    // Arrange: the gate takes 300 ms; the client gives up after 50 ms.
    let upstream = anthropic(0).await;
    let gate = FakeGate::slow(Enforcement::Strict, PLENTY, Duration::from_millis(300));
    let (app, sink) = gateway_with_gate(&upstream.uri(), gate.clone());

    // Act
    let gave_up = tokio::time::timeout(Duration::from_millis(50), app.oneshot(messages(64))).await;
    tokio::time::sleep(Duration::from_millis(600)).await;

    // Assert: the hold the gate made is in the one record, ready to settle.
    assert!(
        gave_up.is_err(),
        "the client left before admission finished"
    );
    let record = only(sink.reports());
    let admission = record.admission.expect("the ticket was not lost");
    assert_eq!(gate.spent(), admission.held);
    assert!(admission.held > Micros::ZERO);
    assert_eq!(record.status, None, "nothing was sent to the client");
}

/// The estimated cost of `body`, as admitted.
async fn estimated_cost(body: &str) -> Micros {
    let upstream = anthropic(1).await;
    let (app, sink) = gateway_with_gate(&upstream.uri(), allow_all());
    let request = request(body);
    send(app, request).await;
    only(sink.reports())
        .admission
        .expect("ticket")
        .estimated_cost
}

#[tokio::test]
async fn input_from_a_file_is_estimated_at_the_whole_context_window() {
    // Arrange
    let plain = r#"{"model":"claude-haiku-5-5","max_tokens":64,"messages":[
        {"role":"user","content":"hi"}]}"#;
    let file = r#"{"model":"claude-haiku-5-5","max_tokens":64,"messages":[
        {"role":"user","content":[{"type":"document","source":{"type":"file","file_id":"file_1"}}]}]}"#;

    // Act
    let plain_cost = estimated_cost(plain).await;
    let file_cost = estimated_cost(file).await;

    // Assert: a tiny body that names a file reserves the whole window. (A
    // beta header can't show here: every catalog model has the largest
    // limits; the unit tests cover it.)
    assert!(
        file_cost.get() > plain_cost.get() * 100,
        "{file_cost} vs {plain_cost}"
    );
}
