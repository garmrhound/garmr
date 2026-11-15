//! A request to a path Garmr doesn't serve gets an Anthropic-style 404, and
//! is logged (method and path, never the query) so an operator can see what
//! clients ask for.
//!
//! One test: the log line is throttled process-wide, so a second test in
//! this binary could take the second's only line.

mod common;

use std::sync::{Arc, Mutex};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;
use tracing_subscriber::fmt::MakeWriter;

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
) -> (StatusCode, bool, serde_json::Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("x-api-key", common::ALICE_KEY)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let has_id = response.headers().contains_key("x-garmr-request-id");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, has_id, body)
}

#[tokio::test]
async fn an_unknown_path_is_a_logged_anthropic_style_404() {
    // Arrange
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(captured.clone())
        .finish();
    let app = common::gateway("http://127.0.0.1:9", "");

    // Act: one logged request with a query that must not appear, then the
    // other paths Garmr doesn't serve (`GET /v1/models` is served; one
    // model by ID is not).
    let (status, has_id, body) = send(&app, "POST", "/v1/messages/count_tokens?secret=hunter2")
        .with_subscriber(subscriber)
        .await;
    let mut statuses = Vec::new();
    for (method, uri) in [
        ("HEAD", "/api/hello"),
        ("GET", "/v1/models/claude-fable-5-1"),
    ] {
        statuses.push(send(&app, method, uri).await.0);
    }

    // Assert: the response
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(has_id, "carries x-garmr-request-id");
    assert_eq!(body["type"], "error");
    assert_eq!(body["error"]["type"], "not_found_error");
    assert!(
        statuses.iter().all(|s| *s == StatusCode::NOT_FOUND),
        "{statuses:?}"
    );

    // Assert: the log line
    let logged = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    let line = logged
        .lines()
        .find(|line| line.contains("no such route"))
        .unwrap_or_else(|| panic!("no log line in {logged}"));
    let line: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(line["fields"]["method"], "POST");
    assert_eq!(line["fields"]["path"], "/v1/messages/count_tokens");
    assert!(!logged.contains("hunter2"), "the query is never logged");
}
