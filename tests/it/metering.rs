//! Usage metering end to end: every proxied request yields one usage report.

use crate::common;

use std::time::Duration;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY, Step, gate::FakeGate, gateway_with_gate, gateway_with_sink, gateway_with_timeouts,
    scripted_upstream,
};
use garmr::{
    budget::settle::{SettleOutcome, budget_spend},
    money::Micros,
    policy::Enforcement,
    record::BodyEnd,
    usage::{StreamOutcome, Usage},
};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const COMPLETE_SSE: &str = include_str!("../fixtures/stream_complete.sse");
const SSE: &str = "text/event-stream";
const COMPLETE_USAGE: Usage = Usage {
    input_tokens: 25,
    output_tokens: 15,
    cache_write_tokens: 0,
    cache_read_tokens: 10,
    ..Usage::ANTHROPIC_ZERO
};
/// $1,000: room for any single request.
const PLENTY: Micros = Micros::new(1_000_000_000);
/// How long a test waits for something that should happen at once.
const PROMPTLY: Duration = Duration::from_secs(5);
/// The upstream read timeout in the timeout tests: under half the
/// shortest the config allows (1 s), so they don't wait seconds, and long
/// enough that a gap of a quarter of it stays 300 ms short of it on a
/// loaded runner.
const READ_TIMEOUT: Duration = Duration::from_millis(400);

fn messages_request(stream: bool) -> Request<Body> {
    messages_request_capped(stream, 64)
}

fn messages_request_capped(stream: bool, max_tokens: u32) -> Request<Body> {
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": max_tokens,
        "stream": stream,
        "messages": [{"role": "user", "content": "hi"}],
    });
    Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// The first part of `COMPLETE_SSE`: just the `message_start` event.
fn message_start_event() -> String {
    let end = COMPLETE_SSE.find("\n\n").unwrap() + 2;
    COMPLETE_SSE[..end].to_string()
}

#[tokio::test]
async fn non_streaming_response_reports_usage_once() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-sonnet-5-5",
            "usage": {"input_tokens": 3, "output_tokens": 2},
        })))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app.oneshot(messages_request(false)).await.unwrap();
    response.into_body().collect().await.unwrap();

    let reports = sink.reports();
    assert_eq!(reports.len(), 1);
    let report = &reports[0];
    assert_eq!(report.status, Some(StatusCode::OK));
    assert_eq!(report.upstream_status, Some(StatusCode::OK));
    assert!(!report.stream);
    assert_eq!(report.outcome, Some(StreamOutcome::Completed));
    assert_eq!(report.body_end, Some(BodyEnd::Complete));
    assert!(!report.usage_uncertain);
    let usage = report.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (3, 2));
}

#[tokio::test]
async fn stream_is_relayed_byte_for_byte_and_reports_usage() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(COMPLETE_SSE, SSE))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app.oneshot(messages_request(true)).await.unwrap();
    let relayed = response.into_body().collect().await.unwrap().to_bytes();

    assert_eq!(relayed, COMPLETE_SSE.as_bytes());
    let reports = sink.reports();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].stream);
    assert_eq!(reports[0].usage, Some(COMPLETE_USAGE));
    assert_eq!(reports[0].outcome, Some(StreamOutcome::Completed));
}

#[tokio::test]
async fn a_stream_with_an_oversized_ignored_event_settles_at_its_usage_not_its_estimate() {
    // Arrange: a 200 KiB content_block_start, which carries no usage.
    let stream = COMPLETE_SSE.replace(
        r#""text":""}}"#,
        &format!(r#""text":"{}"}}"#, "x".repeat(200 * 1024)),
    );
    assert!(stream.len() > 200 * 1024, "the block was grown");
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(stream.clone(), SSE))
        .mount(&upstream)
        .await;
    let (app, sink) =
        gateway_with_gate(&upstream.uri(), FakeGate::new(Enforcement::Strict, PLENTY));

    // Act: max_tokens 1,000 makes the estimate far dearer than the real usage.
    let response = app
        .oneshot(messages_request_capped(true, 1_000))
        .await
        .unwrap();
    let relayed = response.into_body().collect().await.unwrap().to_bytes();

    // Assert
    assert_eq!(relayed, stream.as_bytes(), "relayed byte for byte");
    let reports = sink.reports();
    assert_eq!(reports.len(), 1);
    let record = &reports[0];
    assert_eq!(record.usage, Some(COMPLETE_USAGE));
    assert_eq!(record.outcome, Some(StreamOutcome::Completed));
    assert!(!record.usage_uncertain);
    let settled = budget_spend(record).expect("settled");
    // Per million tokens: 25 input at $2, 10 cache reads at $0.10 and 15 output at $10 are
    // 201 micro-dollars; the stream reports no inference_geo, so the dearer US rate (1.1x)
    // applies, rounded up.
    assert_eq!(settled.amount, Micros::new(222));
    assert_eq!(settled.outcome, SettleOutcome::Completed);
    assert!(settled.flags.is_empty(), "{:?}", settled.flags);
    let estimate = record.admission.as_ref().expect("admitted").estimated_cost;
    assert!(settled.amount < estimate, "not the estimate: {estimate:?}");
}

#[tokio::test]
async fn events_reach_client_before_upstream_finishes_and_disconnect_is_reported() {
    // Upstream sends message_start, then goes quiet without finishing.
    let base_url =
        scripted_upstream(SSE, vec![Step::Send(message_start_event()), Step::Hang]).await;
    let (app, sink) = gateway_with_sink(&base_url, "");

    let response = app.oneshot(messages_request(true)).await.unwrap();
    let mut body = response.into_body();
    let first = tokio::time::timeout(PROMPTLY, body.frame())
        .await
        .expect("first event arrives while upstream is still open")
        .unwrap()
        .unwrap();
    assert!(String::from_utf8_lossy(first.data_ref().unwrap()).contains("message_start"));
    assert!(
        sink.reports().is_empty(),
        "nothing reported while streaming"
    );

    drop(body); // the client disconnects

    let reports = sink.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, Some(StreamOutcome::Truncated));
    assert_eq!(reports[0].body_end, Some(BodyEnd::ClientGone));
    assert_eq!(reports[0].usage.unwrap().input_tokens, 25);
}

#[tokio::test]
async fn stream_may_outlast_read_timeout_while_upstream_keeps_sending() {
    // The whole stream (eight gaps, each a quarter of the read timeout)
    // outlasts the read timeout; no gap does.
    let events: Vec<String> = COMPLETE_SSE
        .split_inclusive("\n\n")
        .map(String::from)
        .collect();
    let steps = events
        .into_iter()
        .flat_map(|event| [Step::Send(event), Step::Pause(READ_TIMEOUT / 4)])
        .collect();
    let base_url = scripted_upstream(SSE, steps).await;
    let (app, sink) = gateway_with_timeouts(&base_url, READ_TIMEOUT);

    let response = app.oneshot(messages_request(true)).await.unwrap();
    let relayed = response.into_body().collect().await.unwrap().to_bytes();

    assert_eq!(relayed, COMPLETE_SSE.as_bytes());
    assert_eq!(sink.reports()[0].outcome, Some(StreamOutcome::Completed));
}

#[tokio::test]
async fn stalled_stream_is_cut_after_read_timeout_and_reported() {
    let base_url =
        scripted_upstream(SSE, vec![Step::Send(message_start_event()), Step::Hang]).await;
    let (app, sink) = gateway_with_timeouts(&base_url, READ_TIMEOUT);

    let response = app.oneshot(messages_request(true)).await.unwrap();
    let result = tokio::time::timeout(PROMPTLY, response.into_body().collect())
        .await
        .expect("stream is cut by the read timeout");

    assert!(result.is_err(), "client sees the stream end abnormally");
    let reports = sink.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].outcome, Some(StreamOutcome::Truncated));
    assert_eq!(reports[0].body_end, Some(BodyEnd::UpstreamFailed));
    assert_eq!(reports[0].usage.unwrap().input_tokens, 25);
}

#[tokio::test]
async fn upstream_error_response_is_reported_without_usage() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "bad"},
        })))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app.oneshot(messages_request(false)).await.unwrap();
    response.into_body().collect().await.unwrap();

    let reports = sink.reports();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].status, Some(StatusCode::BAD_REQUEST));
    assert_eq!(reports[0].usage, None);
    assert!(!reports[0].usage_uncertain);
}

#[tokio::test]
async fn unreadable_success_responses_are_flagged_uncertain() {
    // Compressed, or of a type we cannot meter: tokens may have been used.
    let cases = [
        ResponseTemplate::new(200)
            .insert_header("content-encoding", "gzip")
            .set_body_raw(vec![0x1f, 0x8b, 0x08], "application/json"),
        ResponseTemplate::new(200).set_body_raw("hello", "text/plain"),
    ];
    for template in cases {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(template)
            .mount(&upstream)
            .await;
        let (app, sink) = gateway_with_sink(&upstream.uri(), "");

        let response = app.oneshot(messages_request(false)).await.unwrap();
        response.into_body().collect().await.unwrap();

        let reports = sink.reports();
        assert_eq!(reports[0].usage, None);
        assert!(reports[0].usage_uncertain);
    }
}

#[tokio::test]
async fn upstream_is_never_asked_for_compression() {
    // A compressed body would hide usage from the meter.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"usage": {}})))
        .mount(&upstream)
        .await;
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::ACCEPT_ENCODING, "gzip, br")
        .body(Body::from(r#"{"max_tokens":1}"#))
        .unwrap();
    let (app, _sink) = gateway_with_sink(&upstream.uri(), "");

    app.oneshot(request).await.unwrap();

    let received = &upstream.received_requests().await.unwrap()[0];
    assert!(!received.headers.contains_key("accept-encoding"));
}
