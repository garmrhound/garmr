//! One usage record per authenticated request, whatever happens to it.

mod common;

use std::time::Duration;

use axum::{
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{ALICE_KEY, closing_upstream, gateway_with_sink, silent_upstream};
use garmr::{record::BodyEnd, usage::StreamOutcome};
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
    assert_eq!(record.identity.key_id, "alice-laptop");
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
            include_str!("fixtures/stream_complete.sse"),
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
    let upstream = ok_upstream().await;
    let (app, sink) = gateway_with_sink(&upstream.uri(), "");

    let response = app.oneshot(messages_request("m")).await.unwrap();
    drop(response);

    let records = sink.reports();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].body_end, Some(BodyEnd::ClientGone));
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
