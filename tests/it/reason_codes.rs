//! Stable refusal reason codes (milestone 4b, decision 4): every error
//! Garmr writes names its reason in `error.garmr.reason` and in
//! `x-garmr-reason`, with the request ID it answers and, for a budget
//! refusal, when the budget resets, in both error shapes.

use crate::common;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use common::{
    ALICE_KEY,
    gate::FakeGate,
    gateway_with_gate,
    openai::{
        OLLAMA_MODEL, allow_all_for, app, astra, chat, openai_answering, providers, untouched,
    },
};
use garmr::{
    budget::{AdmitError, BudgetScope},
    error::{ErrorShape, GatewayError, REASON_HEADER, ReasonCode},
    period::Period,
    request_id::{self, REQUEST_ID_HEADER, RequestId},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use time::{UtcDateTime, format_description::well_known::Rfc3339};
use tower::ServiceExt;
use wiremock::ResponseTemplate;

/// `error` rendered in `shape` while answering request `id`.
async fn rendered(error: GatewayError, shape: ErrorShape, id: &RequestId) -> (HeaderMap, Value) {
    let response =
        request_id::scope(id.clone(), async move { error.into_response_as(shape) }).await;
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (headers, serde_json::from_slice(&bytes).unwrap())
}

/// The checks every reason gets in `shape`: the header and `garmr.reason`
/// name it, `garmr.request_id` is the request's, the message is the
/// variant's static text, only a budget refusal says when it resets, and
/// only the callout refusals name a callout.
async fn assert_reason(make: fn() -> GatewayError, shape: ErrorShape, reason: &str) {
    // Arrange
    let id = RequestId::generate();
    let message = make().to_string();

    // Act
    let (headers, body) = rendered(make(), shape, &id).await;

    // Assert
    assert_eq!(headers[REASON_HEADER], reason, "{shape:?}");
    let garmr = &body["error"]["garmr"];
    assert_eq!(garmr["reason"], reason, "{body}");
    assert_eq!(garmr["request_id"], id.as_str(), "{body}");
    assert_eq!(body["error"]["message"], message.as_str(), "{body}");
    let mut keys: Vec<_> = garmr.as_object().unwrap().keys().cloned().collect();
    keys.sort_unstable();
    let expected: &[&str] = match reason {
        "budget_exhausted" => &["reason", "request_id", "resets_at"],
        "callout_denied" => &["callout", "callout_reason", "reason", "request_id"],
        "callout_unavailable" | "callout_request_too_large" => &["callout", "reason", "request_id"],
        _ => &["reason", "request_id"],
    };
    assert_eq!(keys, expected, "{body}");
    match shape {
        ErrorShape::Anthropic => assert_eq!(body["type"], "error"),
        ErrorShape::OpenAi => assert!(body.get("type").is_none(), "{body}"),
    }
}

/// One test per reason in each shape, named after the reason.
macro_rules! reason_tests {
    ($($name:ident: $make:expr => $reason:literal;)*) => {
        $(
            mod $name {
                use super::*;

                #[tokio::test]
                async fn in_anthropic_s_shape() {
                    assert_reason($make, ErrorShape::Anthropic, $reason).await;
                }

                #[tokio::test]
                async fn in_openai_s_shape() {
                    assert_reason($make, ErrorShape::OpenAi, $reason).await;
                }
            }
        )*

        #[test]
        fn every_gateway_error_reason_has_its_tests() {
            let tested = [$($reason),*];
            for code in ReasonCode::ALL {
                // `upstream_error` is not a `GatewayError`: tested below.
                if code == ReasonCode::UpstreamError {
                    continue;
                }
                assert!(tested.contains(&code.as_str()), "{code} untested");
            }
        }
    };
}

reason_tests! {
    missing_api_key: || GatewayError::MissingKey => "missing_api_key";
    invalid_api_key: || GatewayError::InvalidKey => "invalid_api_key";
    unknown_route: || GatewayError::NotFound => "unknown_route";
    invalid_request: || GatewayError::BadRequest("the body is not JSON") => "invalid_request";
    invalid_field: || GatewayError::InvalidField {
        message: "n must be an integer from 1 to 128",
        param: "n",
    } => "invalid_field";
    model_not_found: || GatewayError::ModelNotFound => "model_not_found";
    request_too_large: || GatewayError::PayloadTooLarge => "request_too_large";
    request_timeout: || GatewayError::RequestTimeout => "request_timeout";
    upstream_unavailable: || GatewayError::UpstreamUnavailable => "upstream_unavailable";
    upstream_timeout: || GatewayError::UpstreamTimeout => "upstream_timeout";
    auth_unavailable: || GatewayError::AuthUnavailable => "auth_unavailable";
    budget_exhausted: || AdmitError::Exhausted {
        scope: BudgetScope::Team,
        period: Period::Daily,
    }
    .into_gateway_error(time::macros::utc_datetime!(2026-11-15 12:00)) => "budget_exhausted";
    budget_unavailable: || AdmitError::StoreUnavailable.into() => "budget_unavailable";
    gateway_busy: || GatewayError::Busy => "gateway_busy";
    model_not_priced: || AdmitError::ModelNotPriced.into() => "model_not_priced";
    provider_not_priced: || AdmitError::NoPriceBook.into() => "provider_not_priced";
    cost_not_estimable: || AdmitError::Unpriceable.into() => "cost_not_estimable";
    internal_error: || GatewayError::Internal => "internal_error";
    alias_unavailable: || GatewayError::AliasUnavailable => "alias_unavailable";
    callout_denied: || GatewayError::CalloutDenied {
        callout: "office-hours".into(),
        reason: "outside_office_hours".into(),
    } => "callout_denied";
    callout_unavailable: || GatewayError::CalloutUnavailable {
        callout: "office-hours".into(),
    } => "callout_unavailable";
    callout_request_too_large: || GatewayError::CalloutRequestTooLarge {
        callout: "office-hours".into(),
    } => "callout_request_too_large";
    rate_limited: || GatewayError::RateLimited {
        message: "rate limit exceeded for this key; retry shortly",
        retry_after_secs: 10,
    } => "rate_limited";
    end_user_not_allowed: || GatewayError::EndUserNotAllowed => "end_user_not_allowed";
}

fn messages() -> Request<Body> {
    let body = json!({
        "model": "claude-sonnet-5-5",
        "max_tokens": 1_000,
        "messages": [{"role": "user", "content": "hi"}],
    });
    Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, headers, serde_json::from_slice(&bytes).unwrap())
}

/// `period`'s next start, as RFC 3339, for a request made at `at`.
fn reset(period: Period, at: UtcDateTime) -> String {
    period
        .next_start(at)
        .expect("in the calendar")
        .format(&Rfc3339)
        .unwrap()
}

/// The resets a request sent between `before` and now may carry: two only
/// if a period boundary fell in between.
fn resets_around(period: Period, before: UtcDateTime) -> [String; 2] {
    [reset(period, before), reset(period, UtcDateTime::now())]
}

#[tokio::test]
async fn a_budget_refusal_on_the_messages_route_says_when_each_period_resets() {
    for period in Period::ALL {
        // Arrange
        let gate = FakeGate::refusing(AdmitError::Exhausted {
            scope: BudgetScope::Developer,
            period,
        });
        let (app, _) = gateway_with_gate("http://127.0.0.1:9", gate);
        let before = UtcDateTime::now();

        // Act
        let (status, headers, body) = send(app, messages()).await;

        // Assert
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(headers[REASON_HEADER], "budget_exhausted");
        let garmr = &body["error"]["garmr"];
        assert_eq!(garmr["reason"], "budget_exhausted");
        assert_eq!(
            garmr["request_id"],
            headers[REQUEST_ID_HEADER].to_str().unwrap()
        );
        let resets_at = garmr["resets_at"].as_str().expect("resets_at");
        assert!(
            resets_around(period, before).iter().any(|r| r == resets_at),
            "{period:?}: {resets_at}"
        );
        assert!(resets_at.ends_with("T00:00:00Z"), "{resets_at}");
        assert_eq!(body["error"]["type"], "permission_error");
    }
}

#[tokio::test]
async fn a_budget_refusal_in_openai_s_shape_keeps_its_code_and_adds_the_reason() {
    // Arrange
    let openai = untouched().await;
    let providers = providers(&openai.uri(), "http://127.0.0.1:9");
    let gate = FakeGate::refusing(AdmitError::Exhausted {
        scope: BudgetScope::Team,
        period: Period::Monthly,
    });
    let (app, _) = app(providers, gate);
    let before = UtcDateTime::now();

    // Act
    let (status, headers, body) = send(app, chat(&astra(json!({})))).await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(headers[REASON_HEADER], "budget_exhausted");
    assert_eq!(body["error"]["code"], "insufficient_quota");
    let garmr = &body["error"]["garmr"];
    assert_eq!(garmr["reason"], "budget_exhausted");
    assert_eq!(
        garmr["request_id"],
        headers[REQUEST_ID_HEADER].to_str().unwrap()
    );
    let resets_at = garmr["resets_at"].as_str().expect("resets_at");
    assert!(
        resets_around(Period::Monthly, before)
            .iter()
            .any(|r| r == resets_at),
        "{resets_at}"
    );
}

#[tokio::test]
async fn an_unknown_route_carries_the_request_id_it_answers() {
    // Arrange
    let (app, _) = gateway_with_gate("http://127.0.0.1:9", common::gate::allow_all());
    let request = Request::get("/v2/nothing").body(Body::empty()).unwrap();

    // Act
    let (status, headers, body) = send(app, request).await;

    // Assert
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(headers[REASON_HEADER], "unknown_route");
    assert_eq!(
        body["error"]["garmr"]["request_id"],
        headers[REQUEST_ID_HEADER].to_str().unwrap()
    );
}

#[tokio::test]
async fn an_authentication_failure_in_openai_s_shape_names_its_reason() {
    // Arrange
    let openai = untouched().await;
    let (app, _) = app(
        providers(&openai.uri(), "http://127.0.0.1:9"),
        common::gate::allow_all(),
    );
    let request = Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, "Bearer sk-garmr-not-a-key")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(astra(json!({})).to_string()))
        .unwrap();

    // Act
    let (status, headers, body) = send(app, request).await;

    // Assert
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(headers[REASON_HEADER], "invalid_api_key");
    assert_eq!(body["error"]["code"], "invalid_api_key");
    assert_eq!(body["error"]["garmr"]["reason"], "invalid_api_key");
    assert_eq!(
        body["error"]["garmr"]["request_id"],
        headers[REQUEST_ID_HEADER].to_str().unwrap()
    );
}

#[tokio::test]
async fn the_error_text_never_carries_request_data() {
    // Arrange: a model name no provider serves, and one a client might
    // have put something private in.
    let marker = "private-model-7f3a";
    let openai = untouched().await;
    let (app, _) = app(
        providers(&openai.uri(), "http://127.0.0.1:9"),
        common::gate::allow_all(),
    );
    let request =
        chat(&json!({"model": marker, "messages": [{"role": "user", "content": marker}]}));

    // Act
    let response = app.oneshot(request).await.unwrap();

    // Assert
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(response.headers()[REASON_HEADER], "model_not_found");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(!text.contains(marker), "{text}");
}

#[tokio::test]
async fn a_replaced_self_hosted_error_is_an_upstream_error() {
    // Arrange: a config-priced provider, whose error bodies Garmr replaces.
    let ollama = openai_answering(ResponseTemplate::new(500).set_body_string("boom")).await;
    let providers = providers("http://127.0.0.1:9", &ollama.uri());
    let gate = allow_all_for(&providers, "ollama");
    let (app, _) = app(providers, gate);
    let request = chat(&json!({"model": OLLAMA_MODEL, "messages": []}));

    // Act
    let (status, headers, body) = send(app, request).await;

    // Assert
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(headers[REASON_HEADER], "upstream_error");
    assert_eq!(body["error"]["code"], "server_error");
    assert_eq!(body["error"]["garmr"]["reason"], "upstream_error");
    assert_eq!(
        body["error"]["garmr"]["request_id"],
        headers[REQUEST_ID_HEADER].to_str().unwrap()
    );
}
