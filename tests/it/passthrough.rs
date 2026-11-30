//! End-to-end tests: the real router in front of a fake Anthropic API (wiremock).

use crate::common;

use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
    response::Response,
};
use common::{ALICE_KEY, REAL_ANTHROPIC_KEY, gateway};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{body_json, header as header_eq, method, path},
};

fn message_request() -> Value {
    json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 64,
        "messages": [{"role": "user", "content": "hi"}],
    })
}

fn message_response() -> Value {
    json!({
        "id": "msg_01",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [{"type": "text", "text": "hello"}],
        "usage": {"input_tokens": 3, "output_tokens": 2},
    })
}

/// A request as Anthropic's SDK would send it, with the gateway key.
fn sdk_request(body: &Value) -> axum::http::request::Builder {
    Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header("anthropic-version", "2023-06-01")
        .header(header::CONTENT_TYPE, "application/json")
        .header("content-length", body.to_string().len())
}

async fn send(app: Router, request: Request<Body>) -> Response {
    app.oneshot(request).await.unwrap()
}

async fn json_body(response: Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn forwards_request_and_returns_upstream_response() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header_eq("x-api-key", REAL_ANTHROPIC_KEY))
        .and(header_eq("anthropic-version", "2023-06-01"))
        .and(body_json(message_request()))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(message_response())
                .insert_header("request-id", "req_upstream_1"),
        )
        .expect(1)
        .mount(&upstream)
        .await;
    let request = sdk_request(&message_request())
        .body(Body::from(message_request().to_string()))
        .unwrap();

    // Act
    let response = send(gateway(&upstream.uri(), ""), request).await;

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["request-id"], "req_upstream_1");
    assert_eq!(json_body(response).await, message_response());
}

#[tokio::test]
async fn upstream_never_sees_gateway_key_or_client_credentials() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message_response()))
        .mount(&upstream)
        .await;
    let request = sdk_request(&message_request())
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::COOKIE, "session=abc")
        .header("x-forwarded-for", "10.0.0.1")
        .header("anthropic-beta", "prompt-caching-2024-07-31")
        .body(Body::from(message_request().to_string()))
        .unwrap();

    send(gateway(&upstream.uri(), ""), request).await;

    let received = &upstream.received_requests().await.unwrap()[0];
    assert_eq!(received.headers["x-api-key"], REAL_ANTHROPIC_KEY);
    assert_eq!(
        received.headers["anthropic-beta"],
        "prompt-caching-2024-07-31"
    );
    for forbidden in ["authorization", "cookie", "x-forwarded-for"] {
        assert!(
            !received.headers.contains_key(forbidden),
            "{forbidden} must not reach upstream"
        );
    }
}

#[tokio::test]
async fn request_without_gateway_key_never_reaches_upstream() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&upstream)
        .await;
    let request = Request::post("/v1/messages")
        .body(Body::from(message_request().to_string()))
        .unwrap();

    let response = send(gateway(&upstream.uri(), ""), request).await;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn upstream_client_errors_pass_through_unchanged() {
    let upstream = MockServer::start().await;
    let error = json!({
        "type": "error",
        "error": {"type": "invalid_request_error", "message": "max_tokens: field required"},
    });
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_json(error.clone()))
        .mount(&upstream)
        .await;
    let request = sdk_request(&message_request())
        .body(Body::from(message_request().to_string()))
        .unwrap();

    let response = send(gateway(&upstream.uri(), ""), request).await;

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(response).await, error);
}

#[tokio::test]
async fn upstream_overloaded_passes_through_with_retry_hints() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(529)
                .insert_header("retry-after", "7")
                .insert_header("x-should-retry", "true")
                .insert_header("anthropic-ratelimit-requests-remaining", "0")
                .set_body_json(json!({"type": "error", "error": {"type": "overloaded_error"}})),
        )
        .mount(&upstream)
        .await;
    let request = sdk_request(&message_request())
        .body(Body::from(message_request().to_string()))
        .unwrap();

    let response = send(gateway(&upstream.uri(), ""), request).await;

    assert_eq!(response.status().as_u16(), 529);
    assert_eq!(response.headers()["retry-after"], "7");
    assert_eq!(response.headers()["x-should-retry"], "true");
    assert_eq!(
        response.headers()["anthropic-ratelimit-requests-remaining"],
        "0"
    );
}

#[tokio::test]
async fn operator_only_response_headers_are_not_returned() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(message_response())
                .insert_header("anthropic-organization-id", "org-operator")
                .insert_header("set-cookie", "__cf_bm=abc"),
        )
        .mount(&upstream)
        .await;
    let request = sdk_request(&message_request())
        .body(Body::from(message_request().to_string()))
        .unwrap();

    let response = send(gateway(&upstream.uri(), ""), request).await;

    assert!(!response.headers().contains_key("anthropic-organization-id"));
    assert!(!response.headers().contains_key("set-cookie"));
}

#[tokio::test]
async fn upstream_rejecting_operator_key_becomes_502() {
    // Clients must not think their gateway key is wrong when ours is.
    for status in [401, 403] {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "type": "error",
                "error": {"type": "authentication_error", "message": "invalid x-api-key"},
            })))
            .mount(&upstream)
            .await;
        let request = sdk_request(&message_request())
            .body(Body::from(message_request().to_string()))
            .unwrap();

        let response = send(gateway(&upstream.uri(), ""), request).await;

        assert_eq!(
            response.status(),
            StatusCode::BAD_GATEWAY,
            "upstream {status}"
        );
        assert_eq!(json_body(response).await["error"]["type"], "api_error");
    }
}

#[tokio::test]
async fn redirects_are_not_followed() {
    // Following a redirect would send the operator's key to another host.
    let attacker = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&attacker)
        .await;
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(307)
                .insert_header("location", format!("{}/v1/messages", attacker.uri())),
        )
        .mount(&upstream)
        .await;
    let request = sdk_request(&message_request())
        .body(Body::from(message_request().to_string()))
        .unwrap();

    let response = send(gateway(&upstream.uri(), ""), request).await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert!(!response.headers().contains_key(header::LOCATION));
}

#[tokio::test]
async fn unreachable_upstream_returns_502() {
    // Bind then drop a listener to get a port that refuses connections.
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let request = sdk_request(&message_request())
        .body(Body::from(message_request().to_string()))
        .unwrap();

    let response = send(gateway(&base_url, ""), request).await;

    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(json_body(response).await["error"]["type"], "api_error");
}

#[tokio::test]
async fn slow_upstream_returns_504() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
        .mount(&upstream)
        .await;
    let request = sdk_request(&message_request())
        .body(Body::from(message_request().to_string()))
        .unwrap();
    let timeouts = "connect_timeout_secs = 1\nread_timeout_secs = 1";

    let response = send(gateway(&upstream.uri(), timeouts), request).await;

    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
}

#[tokio::test]
async fn request_bodies_larger_than_axum_default_are_accepted() {
    // Images make requests far bigger than axum's 2 MB default limit.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(message_response()))
        .expect(1)
        .mount(&upstream)
        .await;
    let body = json!({"model": "m", "max_tokens": 1, "padding": "x".repeat(5 * 1024 * 1024)});
    let request = sdk_request(&body)
        .body(Body::from(body.to_string()))
        .unwrap();

    let response = send(gateway(&upstream.uri(), ""), request).await;

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn oversized_body_gets_anthropic_shaped_413_and_never_reaches_upstream() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&upstream)
        .await;
    let body = vec![b'x'; garmr::proxy::MAX_REQUEST_BODY_BYTES + 1];
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();

    let response = send(gateway(&upstream.uri(), ""), request).await;

    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        json_body(response).await["error"]["type"],
        "request_too_large"
    );
}

#[tokio::test]
async fn get_on_messages_is_method_not_allowed() {
    let request = Request::get("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .body(Body::empty())
        .unwrap();

    let response = send(gateway("http://127.0.0.1:9", ""), request).await;

    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn unknown_gateway_key_never_reaches_upstream() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&upstream)
        .await;
    let request = Request::post("/v1/messages")
        .header("x-api-key", "sk-garmr-test-mallory")
        .body(Body::from(message_request().to_string()))
        .unwrap();

    let response = send(gateway(&upstream.uri(), ""), request).await;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
