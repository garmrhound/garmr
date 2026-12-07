//! One usage record per authenticated request, whatever happens to it.

use crate::common;

use std::{
    io,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{ALICE_KEY, closing_upstream, gateway_with_sink, silent_upstream};
use garmr::{
    record::{
        BodyEnd, LogUsageSink, UsageRecord, UsageSink,
        outbox::{Forward, Outbox},
    },
    usage::{InferenceGeo, ServiceTier, Speed, StreamOutcome},
};
use http_body_util::BodyExt;
use serde_json::json;
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const REQUEST_ID_HEADER: &str = "x-garmr-request-id";

fn messages_request(model: &str) -> Request<Body> {
    let body = json!({"model": model, "max_tokens": 64, "messages": []});
    Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn ok_upstream() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-sonnet-5-5",
            "usage": {"input_tokens": 3, "output_tokens": 2},
        })))
        .mount(&upstream)
        .await;
    upstream
}

/// An address that refuses connections.
fn closed_port_url() -> String {
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    url
}

#[tokio::test]
async fn record_carries_identity_model_request_id_and_latency() {
    let upstream = ok_upstream().await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app
        .oneshot(messages_request("claude-sonnet-5-5"))
        .await
        .unwrap();
    let request_id = response.headers()[REQUEST_ID_HEADER]
        .to_str()
        .unwrap()
        .to_string();
    response.into_body().collect().await.unwrap();

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    let record = &records[0];
    assert_eq!(record.request_id, request_id);
    assert!(record.request_id.starts_with("req_garmr_"));
    assert_eq!(record.identity.key_label, "laptop");
    assert_eq!(record.identity.developer, "alice");
    assert_eq!(record.identity.team, "payments");
    assert_eq!(record.identity.org, "acme");
    assert_eq!(record.model.as_deref(), Some("claude-sonnet-5-5"));
    assert!(record.latency < Duration::from_secs(5));
}

#[tokio::test]
async fn each_request_gets_its_own_request_id() {
    let upstream = ok_upstream().await;
    let (app, _sink) = gateway_with_sink(&upstream.uri(), "");

    let first = app.clone().oneshot(messages_request("m")).await.unwrap();
    let second = app.oneshot(messages_request("m")).await.unwrap();

    assert_ne!(
        first.headers()[REQUEST_ID_HEADER],
        second.headers()[REQUEST_ID_HEADER]
    );
}

#[tokio::test]
async fn model_name_outside_the_model_charset_is_labelled_invalid() {
    let upstream = ok_upstream().await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app
        .oneshot(messages_request("claude\u{202e}evil"))
        .await
        .unwrap();
    response.into_body().collect().await.unwrap();

    assert_eq!(sink.reports()[0].model.as_deref(), Some("invalid"));
}

#[tokio::test]
async fn overlong_model_name_is_cut_in_the_record() {
    let upstream = ok_upstream().await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app
        .oneshot(messages_request(&"m".repeat(10_000)))
        .await
        .unwrap();
    response.into_body().collect().await.unwrap();

    assert_eq!(sink.reports()[0].model.as_ref().unwrap().len(), 128);
}

#[tokio::test]
async fn unreachable_upstream_is_recorded_as_502_without_usage() {
    let (app, sink) = gateway_with_sink(&closed_port_url(), "");

    let response = app.oneshot(messages_request("m")).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, Some(StatusCode::BAD_GATEWAY));
    assert_eq!(records[0].upstream_status, None);
    assert_eq!(records[0].usage, None);
    assert!(!records[0].usage_uncertain, "nothing reached Anthropic");
}

#[tokio::test]
async fn upstream_rejecting_operator_key_is_recorded_with_both_statuses() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    app.oneshot(messages_request("m")).await.unwrap();

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, Some(StatusCode::BAD_GATEWAY));
    assert_eq!(records[0].upstream_status, Some(StatusCode::UNAUTHORIZED));
}

#[tokio::test]
async fn connection_lost_after_sending_is_recorded_as_uncertain() {
    // The request reached Anthropic, so it may be generating; no status came back.
    let (app, sink) = gateway_with_sink(&closing_upstream().await, "");

    let response = app.oneshot(messages_request("m")).await.unwrap();

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].upstream_status, None);
    assert!(records[0].usage_uncertain);
}

#[tokio::test]
async fn upstream_server_error_is_recorded_with_its_status() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_json(json!({"type": "error"})))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app.oneshot(messages_request("m")).await.unwrap();
    response.into_body().collect().await.unwrap();

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, Some(StatusCode::INTERNAL_SERVER_ERROR));
    assert_eq!(
        records[0].upstream_status,
        Some(StatusCode::INTERNAL_SERVER_ERROR)
    );
    assert!(!records[0].usage_uncertain);
}

#[tokio::test]
async fn streamed_response_gives_a_full_record() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_str!("../fixtures/stream_complete.sse"),
            "text/event-stream",
        ))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app
        .oneshot(messages_request("claude-sonnet-5-5"))
        .await
        .unwrap();
    response.into_body().collect().await.unwrap();

    let record = &sink.reports()[0];
    assert!(record.stream);
    assert_eq!(record.identity.developer, "alice");
    assert_eq!(record.status, Some(StatusCode::OK));
    assert_eq!(record.outcome, Some(StreamOutcome::Completed));
    assert_eq!(record.body_end, Some(BodyEnd::Complete));
    assert_eq!(record.usage.unwrap().output_tokens, 15);
}

#[tokio::test]
async fn response_dropped_unread_gives_one_client_gone_record() {
    // A stream: a JSON body is read whole before its response exists.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "event: ping\ndata: {\"type\":\"ping\"}\n\n",
            "text/event-stream",
        ))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app.oneshot(messages_request("m")).await.unwrap();
    drop(response);

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].body_end, Some(BodyEnd::ClientGone));
}

#[tokio::test]
async fn a_json_answer_dropped_unread_was_already_recorded_complete() {
    // Read whole before the response exists, so its usage is known even
    // if the client leaves before reading it.
    let upstream = ok_upstream().await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app.oneshot(messages_request("m")).await.unwrap();
    drop(response);

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].body_end, Some(BodyEnd::Complete));
    assert_eq!(records[0].usage.unwrap().output_tokens, 2);
}

#[tokio::test]
async fn upstream_timeout_is_recorded_as_uncertain() {
    // Anthropic may have generated tokens before we gave up waiting.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(
        &upstream.uri(),
        "connect_timeout_secs = 1\nread_timeout_secs = 1",
    );

    app.oneshot(messages_request("m")).await.unwrap();

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, Some(StatusCode::GATEWAY_TIMEOUT));
    assert!(records[0].usage_uncertain);
}

#[tokio::test]
async fn oversized_body_is_recorded_as_413() {
    let (app, sink) = gateway_with_sink("http://127.0.0.1:9", "");
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .body(Body::from(vec![
            b'x';
            garmr::proxy::MAX_REQUEST_BODY_BYTES + 1
        ]))
        .unwrap();

    app.oneshot(request).await.unwrap();

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, Some(StatusCode::PAYLOAD_TOO_LARGE));
    assert_eq!(records[0].model, None);
}

#[tokio::test]
async fn client_leaving_before_upstream_answers_is_recorded() {
    let (base_url, arrived) = silent_upstream().await;
    let (app, sink) = gateway_with_sink(&base_url, "");
    let call = tokio::spawn(app.oneshot(messages_request("m")));

    arrived.await.unwrap(); // the request reached Anthropic
    call.abort(); // the client hangs up
    let _ = call.await;

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, None, "no response was ever sent");
    assert_eq!(records[0].body_end, Some(BodyEnd::ClientGone));
    assert!(
        records[0].usage_uncertain,
        "Anthropic may already be generating"
    );
}

#[tokio::test]
async fn unauthenticated_request_gets_request_id_but_no_usage_record() {
    let (app, sink) = gateway_with_sink("http://127.0.0.1:9", "");
    let request = Request::post("/v1/messages")
        .header("x-api-key", "sk-garmr-test-mallory")
        .body(Body::from("{}"))
        .unwrap();

    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(response.headers().contains_key(REQUEST_ID_HEADER));
    assert!(sink.reports().is_empty());
}

#[tokio::test]
async fn method_not_allowed_still_carries_a_request_id() {
    let (app, _sink) = gateway_with_sink("http://127.0.0.1:9", "");
    let request = Request::get("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .body(Body::empty())
        .unwrap();

    let response = app.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert!(response.headers().contains_key(REQUEST_ID_HEADER));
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

/// The log line `LogUsageSink` writes for `record`.
fn logged(record: UsageRecord) -> String {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || LogUsageSink.record(record));
    String::from_utf8(captured.0.lock().unwrap().clone()).unwrap()
}

#[tokio::test]
async fn full_stream_record_carries_pricing_details_and_the_response_model() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_str!("../fixtures/stream_full_usage.sse"),
            "text/event-stream",
        ))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    // Act
    let response = app
        .oneshot(messages_request("claude-sonnet-5-5"))
        .await
        .unwrap();
    response.into_body().collect().await.unwrap();

    // Assert
    let record = &sink.reports()[0];
    assert_eq!(record.model.as_deref(), Some("claude-sonnet-5-5"));
    assert_eq!(record.response_model.as_deref(), Some("claude-opus-5-5"));
    let usage = record.usage.unwrap();
    assert_eq!(
        usage.anthropic().unwrap().cache_creation_1h_input_tokens,
        2000
    );
    assert_eq!(usage.anthropic().unwrap().web_search_requests, 2);
    assert_eq!(
        usage.anthropic().unwrap().service_tier,
        Some(ServiceTier::Standard)
    );
    assert_eq!(
        usage.anthropic().unwrap().inference_geo,
        Some(InferenceGeo::Us)
    );
    assert_eq!(usage.anthropic().unwrap().speed, Some(Speed::Fast));
    assert!(!record.usage_uncertain);
}

#[tokio::test]
async fn json_record_carries_the_response_model_and_flags_invalid_counts() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-haiku-5-5",
            "usage": {"input_tokens": 3, "output_tokens": "many"},
        })))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    // Act
    let response = app
        .oneshot(messages_request("claude-sonnet-5-5"))
        .await
        .unwrap();
    response.into_body().collect().await.unwrap();

    // Assert
    let record = &sink.reports()[0];
    assert_eq!(record.response_model.as_deref(), Some("claude-haiku-5-5"));
    assert_eq!(record.usage.unwrap().input_tokens, 3);
    assert!(record.usage_uncertain);
}

#[tokio::test]
async fn logged_record_never_contains_prompt_or_response_text() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-opus-5-5",
            "content": [{"type": "text", "text": "RESPONSE-CANARY-9124"}],
            "usage": {"input_tokens": 3, "output_tokens": 2, "service_tier": "standard"},
        })))
        .mount(&upstream)
        .await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");
    let body = json!({
        "model": "claude-opus-5-5",
        "max_tokens": 64,
        "system": "SYSTEM-CANARY-5170",
        "messages": [{"role": "user", "content": "PROMPT-CANARY-7731"}],
    });
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();

    // Act
    let response = app.oneshot(request).await.unwrap();
    response.into_body().collect().await.unwrap();
    let line = logged(sink.reports()[0].clone());

    // Assert
    assert!(
        line.contains("\"response_model\":\"claude-opus-5-5\""),
        "{line}"
    );
    assert!(line.contains("\"service_tier\":\"standard\""), "{line}");
    for canary in [
        "PROMPT-CANARY",
        "RESPONSE-CANARY",
        "SYSTEM-CANARY",
        ALICE_KEY,
    ] {
        assert!(!line.contains(canary), "log line leaks {canary}");
    }
}

#[tokio::test]
async fn the_outbox_logs_the_completed_event_with_its_kind_then_hands_it_on() {
    // Arrange: a real request's record, and the outbox `main` builds
    // (the log line, then the money consumer, here a recorder).
    let upstream = ok_upstream().await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");
    app.oneshot(messages_request("claude-sonnet-5-5"))
        .await
        .unwrap()
        .into_body()
        .collect()
        .await
        .unwrap();
    let record = sink.reports().remove(0);
    let money = Arc::new(common::RecordingSink::default());
    let outbox = Outbox::new(vec![
        Arc::new(LogUsageSink),
        Arc::new(Forward(money.clone())),
    ]);
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || writer.clone())
        .finish();

    // Act
    tracing::subscriber::with_default(subscriber, || outbox.record(record.clone()));

    // Assert
    let line = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let logged: serde_json::Value = serde_json::from_str(line.trim()).expect("one JSON line");
    assert_eq!(logged["fields"]["kind"], "model_call", "{line}");
    assert_eq!(logged["fields"]["request_id"], record.request_id.as_str());
    assert_eq!(
        money.reports(),
        [record],
        "the money consumer got it unchanged"
    );
}
