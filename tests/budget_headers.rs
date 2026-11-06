//! Remaining-budget headers: every admitted response says what is left of
//! the caller's tightest own or team budget, a refusal names the budget
//! that refused, and the org's budget never shows.

mod common;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use common::{
    ALICE_KEY,
    gate::{FakeGate, allow_all},
    gateway_with_gate,
};
use garmr::{
    budget::{AdmitError, BudgetScope},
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
const REMAINING_USD: &str = "x-garmr-budget-remaining-usd";
const REMAINING_USD_FOR: &str = "x-garmr-budget-remaining-usd-for";
const EXHAUSTED: &str = "x-garmr-budget-exhausted";

fn messages(stream: bool) -> Request<Body> {
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1_000,
        "stream": stream,
        "messages": [{"role": "user", "content": "hi"}],
    });
    Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

/// An Anthropic answering every call with `response`.
async fn anthropic(response: ResponseTemplate) -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response)
        .mount(&upstream)
        .await;
    upstream
}

fn json_reply() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "type": "message",
        "model": "claude-sonnet-5-5",
        "usage": {"input_tokens": 3, "output_tokens": 2},
    }))
}

async fn headers_of(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    // Drain the body so the record is written.
    response.into_body().collect().await.unwrap();
    (status, headers)
}

fn budget_headers(headers: &HeaderMap) -> Vec<String> {
    headers
        .keys()
        .map(|name| name.as_str().to_owned())
        .filter(|name| name.starts_with("x-garmr-budget-"))
        .collect()
}

#[tokio::test]
async fn an_admitted_response_says_what_is_left_after_its_hold() {
    // Arrange: the fake gate's one budget is the developer's daily one.
    let upstream = anthropic(json_reply()).await;
    let gate = FakeGate::new(Enforcement::Strict, PLENTY);
    let (app, sink) = gateway_with_gate(&upstream.uri(), gate.clone());

    // Act
    let (status, headers) = headers_of(app, messages(false)).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let held = sink.reports()[0].admission.as_ref().expect("ticket").held;
    let left = PLENTY.checked_sub(held).expect("room");
    assert_eq!(headers[REMAINING_USD], left.to_string().as_str());
    assert_eq!(headers[REMAINING_USD_FOR], "developer/daily");
    assert!(headers.get("x-garmr-budget-remaining-tokens").is_none());
    assert!(headers.get("x-garmr-budget-over-limit").is_none());
}

#[tokio::test]
async fn a_stream_carries_the_headers_with_its_first_bytes() {
    // Arrange
    let upstream = anthropic(
        ResponseTemplate::new(200)
            .insert_header("content-type", "text/event-stream")
            .set_body_string("event: ping\ndata: {\"type\":\"ping\"}\n\n"),
    )
    .await;
    let (app, _) = gateway_with_gate(&upstream.uri(), FakeGate::new(Enforcement::Strict, PLENTY));

    // Act: headers arrive before any of the body is read.
    let response = app.oneshot(messages(true)).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()[REMAINING_USD_FOR], "developer/daily");
}

#[tokio::test]
async fn without_a_team_or_developer_budget_no_budget_header_is_sent() {
    // Arrange
    let upstream = anthropic(json_reply()).await;
    let (app, _) = gateway_with_gate(&upstream.uri(), allow_all());

    // Act
    let (status, headers) = headers_of(app, messages(false)).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert!(budget_headers(&headers).is_empty(), "{headers:?}");
}

#[tokio::test]
async fn upstream_cannot_set_garmr_budget_headers() {
    // Arrange: Anthropic (or anything posing as it) sends its own.
    let upstream = anthropic(
        json_reply()
            .insert_header(REMAINING_USD, "999999.00")
            .insert_header(EXHAUSTED, "org/daily"),
    )
    .await;
    let (app, _) = gateway_with_gate(&upstream.uri(), allow_all());

    // Act
    let (_, headers) = headers_of(app, messages(false)).await;

    // Assert
    assert!(budget_headers(&headers).is_empty(), "{headers:?}");
}

#[tokio::test]
async fn an_admitted_request_that_upstream_rejects_still_carries_the_headers() {
    // Arrange: a 401 from Anthropic becomes Garmr's 502.
    let upstream = anthropic(ResponseTemplate::new(401)).await;
    let (app, _) = gateway_with_gate(&upstream.uri(), FakeGate::new(Enforcement::Strict, PLENTY));

    // Act
    let (status, headers) = headers_of(app, messages(false)).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(headers[REMAINING_USD_FOR], "developer/daily");
}

#[tokio::test]
async fn a_refusal_names_the_exhausted_team_or_developer_budget() {
    for (scope, period, expected) in [
        (BudgetScope::Team, Period::Daily, "team/daily"),
        (BudgetScope::Developer, Period::Monthly, "developer/monthly"),
    ] {
        // Arrange
        let upstream = anthropic(json_reply()).await;
        let gate = FakeGate::refusing(AdmitError::Exhausted { scope, period });
        let (app, _) = gateway_with_gate(&upstream.uri(), gate);

        // Act
        let (status, headers) = headers_of(app, messages(false)).await;

        // Assert
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(headers[EXHAUSTED], expected);
    }
}

#[tokio::test]
async fn a_refusal_by_the_org_cap_or_an_outage_sends_no_budget_header() {
    for refusal in [
        AdmitError::Exhausted {
            scope: BudgetScope::Org,
            period: Period::Daily,
        },
        AdmitError::StoreUnavailable,
        AdmitError::ModelNotPriced,
    ] {
        // Arrange
        let upstream = anthropic(json_reply()).await;
        let (app, _) = gateway_with_gate(&upstream.uri(), FakeGate::refusing(refusal));

        // Act
        let (_, headers) = headers_of(app, messages(false)).await;

        // Assert
        assert!(
            budget_headers(&headers).is_empty(),
            "{refusal:?}: {headers:?}"
        );
    }
}
