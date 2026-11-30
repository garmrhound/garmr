//! `x-garmr-cost-usd` and `x-garmr-cost-basis` (Decision 3 of the
//! milestone 4b plan): a non-streamed JSON answer carries its settled cost,
//! a stream or a body over the metering cap the admission estimate, and a
//! refusal `0`. Only Garmr sets them. No real API is ever called.

use crate::common;

use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use common::{
    ALICE_KEY, RecordingSink, Step, closing_upstream,
    gate::{FakeGate, allow_all},
    gateway_with_gate, scripted_upstream,
};
use garmr::{
    budget::{AdmitError, BudgetScope, settle::budget_spend},
    metering::MAX_METERED_JSON_BYTES,
    money::Micros,
    period::Period,
    policy::Enforcement,
};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

/// $1,000: room for any single request.
const PLENTY: Micros = Micros::new(1_000_000_000);
const COST_USD: &str = "x-garmr-cost-usd";
const COST_BASIS: &str = "x-garmr-cost-basis";

fn messages(body: &str) -> Request<Body> {
    Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

fn request_body(stream: bool) -> String {
    json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1_000,
        "stream": stream,
        "messages": [{"role": "user", "content": "hi"}],
    })
    .to_string()
}

fn ask(stream: bool) -> Request<Body> {
    messages(&request_body(stream))
}

const ANSWER: &str = r#"{"type":"message","model":"claude-sonnet-5-5","usage":{"input_tokens":30,"output_tokens":20}}"#;

/// An Anthropic answering every call with `response`.
async fn anthropic(response: ResponseTemplate) -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response)
        .mount(&upstream)
        .await;
    upstream
}

fn json_answer(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.to_owned(), "application/json")
}

/// `micros` as the header writes it: decimal dollars, six places.
fn usd(micros: Micros) -> String {
    let micros = micros.get();
    format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000)
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body.to_vec())
}

fn strict() -> std::sync::Arc<FakeGate> {
    FakeGate::new(Enforcement::Strict, PLENTY)
}

fn only_record(sink: &RecordingSink) -> garmr::record::UsageRecord {
    let records = sink.reports();
    assert_eq!(records.len(), 1, "one record per request");
    records[0].clone()
}

#[tokio::test]
async fn a_non_streamed_answer_carries_its_settled_cost() {
    // Arrange
    let upstream = anthropic(json_answer(ANSWER)).await;
    let (app, sink) = gateway_with_gate(&upstream.uri(), strict());

    // Act
    let (status, headers, body) = send(app, ask(false)).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let record = only_record(&sink);
    let settled = budget_spend(&record).expect("settled");
    assert!(settled.amount > Micros::ZERO);
    assert_eq!(headers[COST_USD], usd(settled.amount).as_str());
    assert_eq!(headers[COST_BASIS], "settled");
    assert_eq!(body, ANSWER.as_bytes(), "sent once, unchanged");
}

#[tokio::test]
async fn a_non_streamed_answer_is_sent_whole_exactly_once_with_its_length() {
    // Arrange: upstream sends the body in pieces, with pauses.
    let head = &ANSWER[..20];
    let tail = &ANSWER[20..];
    let upstream = scripted_upstream(
        "application/json",
        vec![
            Step::Send(head.to_owned()),
            Step::Pause(Duration::from_millis(20)),
            Step::Send(tail.to_owned()),
        ],
    )
    .await;
    let (app, sink) = gateway_with_gate(&upstream, strict());

    // Act
    let response = app.oneshot(ask(false)).await.unwrap();
    let length = response.headers().get(header::CONTENT_LENGTH).cloned();
    let body = response.into_body().collect().await.unwrap().to_bytes();

    // Assert
    assert_eq!(body, ANSWER.as_bytes());
    let expected = ANSWER.len().to_string();
    assert_eq!(
        length.as_ref().map(|v| v.to_str().unwrap()),
        Some(expected.as_str())
    );
    let record = only_record(&sink);
    assert!(!record.usage_uncertain);
}

#[tokio::test]
async fn a_stream_carries_the_estimate_with_its_first_bytes() {
    // Arrange: one event, then upstream never finishes.
    let upstream = scripted_upstream(
        "text/event-stream",
        vec![
            Step::Send("event: ping\ndata: {\"type\":\"ping\"}\n\n".to_owned()),
            Step::Hang,
        ],
    )
    .await;
    let (app, sink) = gateway_with_gate(&upstream, strict());

    // Act: the headers and first event arrive while the stream is open.
    let response = tokio::time::timeout(Duration::from_secs(5), app.oneshot(ask(true)))
        .await
        .expect("headers before the stream ends")
        .unwrap();
    let headers = response.headers().clone();
    let mut body = response.into_body();
    let first = tokio::time::timeout(Duration::from_secs(5), body.frame())
        .await
        .expect("first event before the stream ends");
    assert!(first.is_some());
    drop(body);

    // Assert
    let record = only_record(&sink);
    let estimate = record.admission.as_ref().expect("admitted").estimated_cost;
    assert!(estimate > Micros::ZERO);
    assert_eq!(headers[COST_USD], usd(estimate).as_str());
    assert_eq!(headers[COST_BASIS], "estimate");
}

#[tokio::test]
async fn a_body_over_the_metering_cap_falls_back_to_the_estimate() {
    // Arrange: a valid answer padded past the cap.
    let padded = format!("{}{ANSWER}", " ".repeat(MAX_METERED_JSON_BYTES));
    let upstream = anthropic(json_answer(&padded)).await;
    let (app, sink) = gateway_with_gate(&upstream.uri(), strict());

    // Act
    let (status, headers, body) = send(app, ask(false)).await;

    // Assert: the whole body still arrives, once.
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.len(), padded.len());
    assert!(body.ends_with(ANSWER.as_bytes()));
    let record = only_record(&sink);
    assert!(record.usage_uncertain);
    let estimate = record.admission.as_ref().expect("admitted").estimated_cost;
    assert_eq!(headers[COST_USD], usd(estimate).as_str());
    assert_eq!(headers[COST_BASIS], "estimate");
}

#[tokio::test]
async fn a_budget_refusal_costs_nothing() {
    // Arrange
    let upstream = anthropic(json_answer(ANSWER)).await;
    let gate = FakeGate::refusing(AdmitError::Exhausted {
        scope: BudgetScope::Developer,
        period: Period::Daily,
    });
    let (app, _) = gateway_with_gate(&upstream.uri(), gate);

    // Act
    let (status, headers, _) = send(app, ask(false)).await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(headers[COST_USD], "0.000000");
    assert_eq!(headers[COST_BASIS], "settled");
}

#[tokio::test]
async fn a_bad_request_costs_nothing() {
    // Arrange
    let upstream = anthropic(json_answer(ANSWER)).await;
    let (app, _) = gateway_with_gate(&upstream.uri(), allow_all());

    // Act
    let (status, headers, _) = send(app, messages("{not json")).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(headers[COST_USD], "0.000000");
    assert_eq!(headers[COST_BASIS], "settled");
}

#[tokio::test]
async fn an_upstream_error_status_costs_nothing() {
    // Arrange: Anthropic's own overloaded error, passed through.
    let upstream = anthropic(ResponseTemplate::new(529).set_body_raw(
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        "application/json",
    ))
    .await;
    let (app, sink) = gateway_with_gate(&upstream.uri(), strict());

    // Act
    let (status, headers, _) = send(app, ask(false)).await;

    // Assert
    assert_eq!(status.as_u16(), 529);
    assert_eq!(headers[COST_USD], "0.000000");
    assert_eq!(headers[COST_BASIS], "settled");
    let settled = budget_spend(&only_record(&sink)).expect("settled");
    assert_eq!(settled.amount, Micros::ZERO);
}

#[tokio::test]
async fn a_request_delivered_with_no_answer_costs_what_settlement_counts() {
    // Arrange: upstream reads the request, then hangs up.
    let upstream = closing_upstream().await;
    let (app, sink) = gateway_with_gate(&upstream, strict());

    // Act
    let (status, headers, _) = send(app, ask(false)).await;

    // Assert: possibly spent, so the estimate counts, and the header says so.
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let settled = budget_spend(&only_record(&sink)).expect("settled");
    assert!(settled.amount > Micros::ZERO);
    assert_eq!(headers[COST_USD], usd(settled.amount).as_str());
    assert_eq!(headers[COST_BASIS], "settled");
}

#[tokio::test]
async fn upstream_cannot_set_the_cost_headers() {
    // Arrange: the upstream (or anything posing as it) sends its own.
    let upstream = anthropic(
        json_answer(ANSWER)
            .insert_header(COST_USD, "999.000000")
            .insert_header(COST_BASIS, "estimate"),
    )
    .await;
    let (app, sink) = gateway_with_gate(&upstream.uri(), strict());

    // Act
    let (_, headers, _) = send(app, ask(false)).await;

    // Assert: exactly one of each, Garmr's.
    assert_eq!(headers.get_all(COST_USD).iter().count(), 1);
    assert_eq!(headers.get_all(COST_BASIS).iter().count(), 1);
    let settled = budget_spend(&only_record(&sink)).expect("settled");
    assert_eq!(headers[COST_USD], usd(settled.amount).as_str());
    assert_eq!(headers[COST_BASIS], "settled");
}
