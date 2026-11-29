//! `/readyz` (readiness, unlike `/healthz`'s liveness) and the
//! `x-garmr-store: ephemeral` header every response carries in ephemeral
//! mode.

use crate::common;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use common::{ALICE_KEY, gate::FakeGate, state_with_gate};
use garmr::{
    budget::{AdmitError, BudgetScope},
    build_app,
    money::Micros,
    period::Period,
    policy::Enforcement,
    readiness::Readiness,
    store_mode::{STORE_MODE_HEADER, StoreMode},
};
use http_body_util::BodyExt;
use tower::ServiceExt;

/// Nothing is ever sent upstream in these tests.
const NO_UPSTREAM: &str = "http://127.0.0.1:9";

fn app_with(readiness: Readiness, mode: StoreMode) -> Router {
    let gate = FakeGate::new(Enforcement::Strict, Micros::new(5_000_000));
    build_app(
        state_with_gate(NO_UPSTREAM, gate)
            .with_readiness(readiness)
            .with_store_mode(mode),
    )
}

async fn get(app: &Router, path: &str) -> (StatusCode, String) {
    let response = app
        .clone()
        .oneshot(Request::get(path).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

#[tokio::test]
async fn readyz_is_200_without_a_key_once_ready() {
    // Arrange
    let readiness = Readiness::starting();
    readiness.mark_ready();
    let app = app_with(readiness, StoreMode::Durable);

    // Act
    let (status, body) = get(&app, "/readyz").await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "ready");
}

#[tokio::test]
async fn readyz_is_503_before_the_snapshot_loads() {
    // Arrange
    let app = app_with(Readiness::starting(), StoreMode::Durable);

    // Act
    let (status, body) = get(&app, "/readyz").await;
    let (health, _) = get(&app, "/healthz").await;

    // Assert: not ready, but alive.
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, "starting");
    assert_eq!(health, StatusCode::OK);
}

#[tokio::test]
async fn readyz_is_503_while_draining() {
    // Arrange
    let readiness = Readiness::starting();
    readiness.mark_ready();
    let app = app_with(readiness.clone(), StoreMode::Durable);

    // Act
    readiness.mark_draining();
    let (status, body) = get(&app, "/readyz").await;
    // A late `mark_ready` (none happens, but the order must not matter)
    // never makes a draining gateway ready again.
    readiness.mark_ready();
    let (after, _) = get(&app, "/readyz").await;

    // Assert
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, "draining");
    assert_eq!(after, StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_gateway_built_without_a_readiness_flag_is_ready() {
    // Arrange: the tests' and `AppState::new`'s default.
    let app = common::gateway(NO_UPSTREAM, "");

    // Act
    let (status, _) = get(&app, "/readyz").await;

    // Assert
    assert_eq!(status, StatusCode::OK);
}

/// One request of each kind a client can get back: success, liveness,
/// readiness, a missing key in each shape, an unknown route, a budget
/// refusal.
fn requests() -> Vec<(&'static str, Request<Body>)> {
    let messages = |key: Option<&str>| {
        let builder = Request::post("/v1/messages")
            .header("content-type", "application/json")
            .header("anthropic-version", "2023-06-01");
        let builder = match key {
            Some(key) => builder.header("x-api-key", key),
            None => builder,
        };
        builder
            .body(Body::from(
                r#"{"model":"claude-sonnet-5-5","max_tokens":64,"messages":[{"role":"user","content":"hi"}]}"#,
            ))
            .unwrap()
    };
    vec![
        (
            "healthz",
            Request::get("/healthz").body(Body::empty()).unwrap(),
        ),
        (
            "readyz",
            Request::get("/readyz").body(Body::empty()).unwrap(),
        ),
        (
            "budget",
            Request::get("/garmr/v1/budget")
                .header("x-api-key", ALICE_KEY)
                .body(Body::empty())
                .unwrap(),
        ),
        ("messages without a key", messages(None)),
        (
            "chat without a key",
            Request::post("/v1/chat/completions")
                .body(Body::from("{}"))
                .unwrap(),
        ),
        (
            "models without a key",
            Request::get("/v1/models").body(Body::empty()).unwrap(),
        ),
        (
            "no such route",
            Request::get("/v2/nothing").body(Body::empty()).unwrap(),
        ),
        ("budget refusal", messages(Some(ALICE_KEY))),
    ]
}

fn refusing_app(mode: StoreMode) -> Router {
    let gate = FakeGate::refusing(AdmitError::Exhausted {
        scope: BudgetScope::Developer,
        period: Period::Daily,
    });
    build_app(state_with_gate(NO_UPSTREAM, gate).with_store_mode(mode))
}

#[tokio::test]
async fn every_response_says_ephemeral_in_ephemeral_mode() {
    // Arrange
    let app = refusing_app(StoreMode::Ephemeral);

    for (name, request) in requests() {
        // Act
        let response = app.clone().oneshot(request).await.unwrap();

        // Assert
        let header = response.headers().get(STORE_MODE_HEADER);
        assert_eq!(
            header.map(|value| value.to_str().unwrap()),
            Some("ephemeral"),
            "{name}: {}",
            response.status()
        );
    }
}

#[tokio::test]
async fn the_refusals_and_404s_checked_are_what_they_claim() {
    // Arrange
    let app = refusing_app(StoreMode::Ephemeral);
    let expected = [
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::OK,
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
        StatusCode::UNAUTHORIZED,
        StatusCode::NOT_FOUND,
        StatusCode::FORBIDDEN,
    ];

    for ((name, request), expected) in requests().into_iter().zip(expected) {
        // Act
        let status = app.clone().oneshot(request).await.unwrap().status();

        // Assert
        assert_eq!(status, expected, "{name}");
    }
}

#[tokio::test]
async fn no_response_has_the_store_header_in_durable_mode() {
    // Arrange
    let app = refusing_app(StoreMode::Durable);

    for (name, request) in requests() {
        // Act
        let response = app.clone().oneshot(request).await.unwrap();

        // Assert
        assert!(
            !response.headers().contains_key(STORE_MODE_HEADER),
            "{name}"
        );
    }
}

#[tokio::test]
async fn the_default_state_is_durable_and_sends_no_store_header() {
    // Arrange
    let app = common::gateway(NO_UPSTREAM, "");

    // Act
    let response = app
        .oneshot(Request::get("/healthz").body(Body::empty()).unwrap())
        .await
        .unwrap();

    // Assert
    assert!(!response.headers().contains_key(STORE_MODE_HEADER));
}

#[test]
fn the_store_header_names_are_stable() {
    // Assert
    assert_eq!(STORE_MODE_HEADER, "x-garmr-store");
    assert_eq!(StoreMode::Ephemeral.as_str(), "ephemeral");
    assert_eq!(StoreMode::Durable.as_str(), "durable");
}
