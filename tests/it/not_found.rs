//! A request to a path Garmr doesn't serve gets an Anthropic-style 404, and
//! is logged (method and path, never the query) so an operator can see what
//! clients ask for.
//!
//! One test: the log line is throttled process-wide, so a second test here
//! could take the second's only line. Under `cargo test` the integration
//! tests are one process, and other modules' tests reach unknown paths too,
//! so the logged request is sent again in a later second until its line is
//! captured.

use crate::common;

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use http_body_util::BodyExt;
use tower::ServiceExt;
use tracing::{Dispatch, instrument::WithSubscriber};
use tracing_subscriber::fmt::MakeWriter;

/// The most times the logged request is sent: a later second whose one
/// "no such route" line another test took is followed by one more try.
const LOG_TRIES: u32 = 5;
/// Long enough to reach the throttle's next second.
const NEXT_SECOND: Duration = Duration::from_secs(1);

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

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

/// `uri` sent under `dispatch` until a "no such route" line reaches
/// `captured`, at most [`LOG_TRIES`] times, one second apart; the last
/// answer.
async fn send_until_logged(
    app: &axum::Router,
    uri: &str,
    dispatch: &Dispatch,
    captured: &Captured,
) -> (StatusCode, bool, serde_json::Value) {
    for _ in 1..LOG_TRIES {
        let answer = send(app, "POST", uri)
            .with_subscriber(dispatch.clone())
            .await;
        if captured.text().contains("no such route") {
            return answer;
        }
        tokio::time::sleep(NEXT_SECOND).await;
    }
    send(app, "POST", uri)
        .with_subscriber(dispatch.clone())
        .await
}

#[tokio::test]
async fn an_unknown_path_is_a_logged_anthropic_style_404() {
    // Arrange
    let captured = Captured::default();
    let subscriber = Dispatch::new(
        tracing_subscriber::fmt()
            .json()
            .with_writer(captured.clone())
            .finish(),
    );
    let app = common::gateway("http://127.0.0.1:9", "");

    // Act: one logged request with a query that must not appear, then the
    // other paths Garmr doesn't serve (`GET /v1/models` is served; one
    // model by ID is not).
    let (status, has_id, body) = send_until_logged(
        &app,
        "/v1/messages/count_tokens?secret=hunter2",
        &subscriber,
        &captured,
    )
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
    let logged = captured.text();
    let line = logged
        .lines()
        .find(|line| line.contains("no such route"))
        .unwrap_or_else(|| panic!("no log line in {logged}"));
    let line: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(line["fields"]["method"], "POST");
    assert_eq!(line["fields"]["path"], "/v1/messages/count_tokens");
    assert!(!logged.contains("hunter2"), "the query is never logged");
}
