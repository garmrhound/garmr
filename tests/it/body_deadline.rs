//! The whole-body deadline on the gateway's routes (the accept loop, part
//! 2): a body still arriving at `server.body_deadline_ms` is answered 408,
//! `request_timeout`, in the route's error shape, and nothing is sent
//! upstream.

use std::time::Duration;

use crate::common::{self, ALICE_KEY};

use axum::{
    body::{Body, Bytes},
    http::{Request, StatusCode, header},
};
use futures_util::{StreamExt, stream};
use garmr::error::REASON_HEADER;
use http_body_util::BodyExt;
use serde_json::Value;
use tokio::time::Instant;
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

const DEADLINE: Duration = Duration::from_millis(300);

/// The start of a JSON body, and then nothing more.
fn stalled() -> Body {
    Body::from_stream(
        stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"{\"model\":")) })
            .chain(stream::pending()),
    )
}

/// An upstream that fails the test if anything reaches it.
async fn untouched() -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&upstream)
        .await;
    upstream
}

async fn send(request: Request<Body>, upstream: &MockServer) -> (StatusCode, String, Value) {
    let (app, _) = common::gateway_with_body_deadline(&upstream.uri(), DEADLINE);
    let response = tokio::time::timeout(Duration::from_secs(5), app.oneshot(request))
        .await
        .expect("answered within 5 s, not left waiting for the body")
        .unwrap();
    let status = response.status();
    let reason = response.headers()[REASON_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, reason, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn a_stalled_messages_body_is_a_408_in_anthropics_shape() {
    // Arrange
    let upstream = untouched().await;
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(stalled())
        .unwrap();
    let started = Instant::now();

    // Act
    let (status, reason, body) = send(request, &upstream).await;

    // Assert
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(reason, "request_timeout");
    assert_eq!(body["type"], "error", "{body}");
    assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    assert_eq!(body["error"]["garmr"]["reason"], "request_timeout");
    assert!(started.elapsed() >= DEADLINE);
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn a_stalled_chat_body_is_a_408_in_openais_shape() {
    // Arrange
    let upstream = untouched().await;
    let request = Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(stalled())
        .unwrap();

    // Act
    let (status, reason, body) = send(request, &upstream).await;

    // Assert
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(reason, "request_timeout");
    assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
    assert_eq!(body["error"]["code"], "request_timeout", "{body}");
}

#[tokio::test]
async fn a_body_in_time_is_unaffected() {
    // Arrange: a whole body, well inside the deadline; the model is one no
    // provider serves, so the answer comes from routing, after the read.
    let upstream = untouched().await;
    let request = Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            r#"{"model":"no-such-model","messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap();

    // Act
    let (status, reason, _) = send(request, &upstream).await;

    // Assert
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(reason, "model_not_found");
}
