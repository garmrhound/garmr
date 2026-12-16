//! Errors returned to clients, shaped like the route's API errors so SDKs
//! handle them: Anthropic's on `/v1/messages` (and every other route), and
//! OpenAI's on `/v1/chat/completions` ([`ErrorShape`]).
//!
//! Rule: every message here is sent to the client, so variants carry only
//! static text. Log the real cause (upstream errors, parse errors, URLs) with
//! `tracing` at the call site, then return a variant from this enum.
//!
//! Every error body, in both shapes, carries a `garmr` object inside
//! `error`: `{"reason", "request_id", "resets_at"?}` ([`ReasonCode`], the
//! gateway request ID, and for a budget refusal when the budget resets), and
//! every error response the [`REASON_HEADER`] header. Nothing in it comes
//! from the request.

mod reason;

use axum::{
    Json,
    http::{HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use time::{UtcDateTime, format_description::well_known::Rfc3339};

pub use reason::{REASON_HEADER, ReasonCode};

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("missing API key: send `Authorization: Bearer <key>` or `x-api-key: <key>`")]
    MissingKey,
    /// A path the gateway doesn't serve (it serves `POST /v1/messages`,
    /// `POST /v1/chat/completions` and `GET /garmr/v1/budget`).
    #[error(
        "not found: this gateway serves POST /v1/messages, POST /v1/chat/completions and GET /garmr/v1/budget"
    )]
    NotFound,
    #[error("invalid API key")]
    InvalidKey,
    #[error("invalid request: {0}")]
    BadRequest(&'static str),
    /// A 400 about one request field, named in OpenAI's `param`. Rendered
    /// as [`Self::BadRequest`] in Anthropic's shape.
    #[error("invalid request: {message}")]
    InvalidField {
        message: &'static str,
        param: &'static str,
    },
    /// No provider serves the requested model on this route (missing,
    /// malformed, unlisted, or another format's model). Never a fallback.
    #[error("model not found: no provider on this route serves the requested model")]
    ModelNotFound,
    #[error("request body is too large")]
    PayloadTooLarge,
    /// The whole body didn't arrive within `server.body_deadline_ms` of the
    /// request's headers.
    #[error("request body was not received in time")]
    RequestTimeout,
    #[error("upstream provider is unavailable")]
    UpstreamUnavailable,
    #[error("upstream provider timed out")]
    UpstreamTimeout,
    /// A model alias's last target failed before the first byte (ADR
    /// 0006): a pinned alias's one provider, or every target of one with
    /// several. A retryable 503, never another provider's answer.
    #[error("no provider behind this model alias is available; retry shortly")]
    AliasUnavailable,
    #[error("authentication service is temporarily unavailable")]
    AuthUnavailable,
    /// A budget refused the request. The message is one of a fixed set
    /// (`budget::exhausted_message`). 403, so SDKs don't retry it.
    /// `resets_at` is the start of the refusing budget's next period, when
    /// known (`AdmitError::into_gateway_error`).
    #[error("{message}")]
    BudgetExhausted {
        message: &'static str,
        resets_at: Option<UtcDateTime>,
    },
    #[error("budget service is temporarily unavailable")]
    BudgetUnavailable,
    /// Too many large bodies are being read at once
    /// (`proxy::large_body`); a retry soon should get through.
    #[error("the gateway is busy; retry shortly")]
    Busy,
    #[error("model is not in the gateway price catalog")]
    ModelNotPriced,
    /// The request's provider has no prices at all (`AdmitError::NoPriceBook`).
    /// Rendered as [`Self::ModelNotPriced`]; only the reason code differs.
    #[error("model is not in the gateway price catalog")]
    ProviderNotPriced,
    /// The estimate's cost can't be computed (only absurd catalogs get
    /// here). The same request fails the same way, so it isn't retried.
    #[error("the request's cost cannot be estimated")]
    Unpriceable,
    /// A rate limit (requests or tokens per minute, or a provider ceiling)
    /// refused the request. Retryable 429 with `retry-after`.
    #[error("{message}")]
    RateLimited {
        message: &'static str,
        retry_after_secs: u64,
    },
    /// An untrusted key attempted to assert an end user via header.
    /// Non-retryable 403 with its own reason code (`end_user_not_allowed`).
    #[error("this key is not trusted to assert an end user")]
    EndUserNotAllowed,
    #[error("internal error")]
    Internal,
    /// A `policy` callout denied the request (5c, ADR 0005 amendment 3):
    /// 403. `callout` is the entry's `name` from the config; `reason` is
    /// the callout's own code, or `invalid_reason` for a malformed denial,
    /// and is shown as `invalid_reason` unless it matches the pattern
    /// (`callout_reason`). The message stays static.
    #[error("a policy check set by the gateway's operator denied this request")]
    CalloutDenied { callout: Arc<str>, reason: Arc<str> },
    /// A `policy` callout failed under `on_failure = "deny"`: a retryable 503.
    #[error("a policy check set by the gateway's operator is unavailable; retry shortly")]
    CalloutUnavailable { callout: Arc<str> },
    /// The callout's request body, sized by the client's text, would pass
    /// 1 MiB: a 413 under either `on_failure`, never a skip.
    #[error("the request is too large for a policy check set by the gateway's operator")]
    CalloutRequestTooLarge { callout: Arc<str> },
}

/// Anthropic's SDKs obey this before the status: `false` stops a retry of
/// a 403 or 500 that would fail the same way, `true` asks for one.
const SHOULD_RETRY: &str = "x-should-retry";
const RETRY_AFTER: &str = "retry-after";
/// Seconds a client should wait before retrying a briefly unavailable store.
const RETRY_AFTER_SECS: &str = "1";

/// Whose error body a route sends: its clients' SDKs parse it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ErrorShape {
    /// `{"type":"error","error":{"type","message"}}`.
    #[default]
    Anthropic,
    /// `{"error":{"message","type","param","code"}}`.
    OpenAi,
}

/// The header every Anthropic SDK sends, and OpenAI's never do.
pub const ANTHROPIC_VERSION: HeaderName = HeaderName::from_static("anthropic-version");

impl ErrorShape {
    /// The shape for a route both kinds of client call (`GET /v1/models`):
    /// Anthropic's when the request carries `anthropic-version`, else
    /// OpenAI's. Only the header's presence counts, never its value.
    #[must_use]
    pub fn of_client(headers: &axum::http::HeaderMap) -> Self {
        if headers.contains_key(ANTHROPIC_VERSION) {
            Self::Anthropic
        } else {
            Self::OpenAi
        }
    }
}

impl GatewayError {
    /// HTTP status sent to the client.
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::MissingKey | Self::InvalidKey => StatusCode::UNAUTHORIZED,
            Self::BadRequest(_) | Self::InvalidField { .. } => StatusCode::BAD_REQUEST,
            Self::NotFound | Self::ModelNotFound => StatusCode::NOT_FOUND,
            Self::PayloadTooLarge | Self::CalloutRequestTooLarge { .. } => {
                StatusCode::PAYLOAD_TOO_LARGE
            }
            Self::RequestTimeout => StatusCode::REQUEST_TIMEOUT,
            Self::UpstreamUnavailable => StatusCode::BAD_GATEWAY,
            Self::UpstreamTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::AuthUnavailable
            | Self::BudgetUnavailable
            | Self::Busy
            | Self::AliasUnavailable
            | Self::CalloutUnavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
            Self::BudgetExhausted { .. }
            | Self::ModelNotPriced
            | Self::ProviderNotPriced
            | Self::CalloutDenied { .. }
            | Self::EndUserNotAllowed => StatusCode::FORBIDDEN,
            Self::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
            Self::Unpriceable | Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// `x-should-retry` and `retry-after`, for the errors whose outcome a
    /// retry would or wouldn't change; none for the rest, so clients use
    /// their own defaults.
    pub(crate) fn retry_headers(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::BudgetExhausted { .. }
            | Self::ModelNotPriced
            | Self::ProviderNotPriced
            | Self::Unpriceable
            | Self::CalloutDenied { .. }
            | Self::CalloutRequestTooLarge { .. }
            | Self::EndUserNotAllowed => &[(SHOULD_RETRY, "false")],
            Self::AuthUnavailable
            | Self::BudgetUnavailable
            | Self::Busy
            | Self::AliasUnavailable
            | Self::CalloutUnavailable { .. } => {
                &[(SHOULD_RETRY, "true"), (RETRY_AFTER, RETRY_AFTER_SECS)]
            }
            Self::RateLimited { .. } => &[(SHOULD_RETRY, "true")],
            Self::MissingKey
            | Self::NotFound
            | Self::InvalidKey
            | Self::BadRequest(_)
            | Self::InvalidField { .. }
            | Self::ModelNotFound
            | Self::PayloadTooLarge
            | Self::RequestTimeout
            | Self::UpstreamUnavailable
            | Self::UpstreamTimeout
            | Self::Internal => &[],
        }
    }

    /// The stable reason code clients branch on.
    #[must_use]
    pub fn reason(&self) -> ReasonCode {
        match self {
            Self::MissingKey => ReasonCode::MissingApiKey,
            Self::InvalidKey => ReasonCode::InvalidApiKey,
            Self::NotFound => ReasonCode::UnknownRoute,
            Self::BadRequest(_) => ReasonCode::InvalidRequest,
            Self::InvalidField { .. } => ReasonCode::InvalidField,
            Self::ModelNotFound => ReasonCode::ModelNotFound,
            Self::PayloadTooLarge => ReasonCode::RequestTooLarge,
            Self::RequestTimeout => ReasonCode::RequestTimeout,
            Self::UpstreamUnavailable => ReasonCode::UpstreamUnavailable,
            Self::UpstreamTimeout => ReasonCode::UpstreamTimeout,
            Self::AliasUnavailable => ReasonCode::AliasUnavailable,
            Self::AuthUnavailable => ReasonCode::AuthUnavailable,
            Self::BudgetExhausted { .. } => ReasonCode::BudgetExhausted,
            Self::BudgetUnavailable => ReasonCode::BudgetUnavailable,
            Self::Busy => ReasonCode::GatewayBusy,
            Self::ModelNotPriced => ReasonCode::ModelNotPriced,
            Self::ProviderNotPriced => ReasonCode::ProviderNotPriced,
            Self::Unpriceable => ReasonCode::CostNotEstimable,
            Self::RateLimited { .. } => ReasonCode::RateLimited,
            Self::EndUserNotAllowed => ReasonCode::EndUserNotAllowed,
            Self::Internal => ReasonCode::InternalError,
            Self::CalloutDenied { .. } => ReasonCode::CalloutDenied,
            Self::CalloutUnavailable { .. } => ReasonCode::CalloutUnavailable,
            Self::CalloutRequestTooLarge { .. } => ReasonCode::CalloutRequestTooLarge,
        }
    }

    /// When the budget that refused resets: a budget refusal's only.
    #[must_use]
    pub fn resets_at(&self) -> Option<UtcDateTime> {
        match self {
            Self::BudgetExhausted { resets_at, .. } => *resets_at,
            _ => None,
        }
    }

    /// The `garmr` object of this error's body.
    pub(crate) fn garmr_object(&self) -> Value {
        let mut object = garmr_object(self.reason(), self.resets_at());
        let (callout, reason) = match self {
            Self::CalloutDenied { callout, reason } => (callout, Some(callout_reason(reason))),
            Self::CalloutUnavailable { callout } | Self::CalloutRequestTooLarge { callout } => {
                (callout, None)
            }
            _ => return object,
        };
        if let Value::Object(fields) = &mut object {
            fields.insert("callout".to_owned(), Value::from(&**callout));
            if let Some(reason) = reason {
                fields.insert("callout_reason".to_owned(), Value::from(reason));
            }
        }
        object
    }

    /// Anthropic's `error.type` value for this error.
    fn error_type(&self) -> &'static str {
        match self {
            Self::MissingKey | Self::InvalidKey => "authentication_error",
            Self::BadRequest(_) | Self::InvalidField { .. } | Self::RequestTimeout => {
                "invalid_request_error"
            }
            Self::NotFound | Self::ModelNotFound => "not_found_error",
            Self::BudgetExhausted { .. }
            | Self::ModelNotPriced
            | Self::ProviderNotPriced
            | Self::CalloutDenied { .. }
            | Self::EndUserNotAllowed => "permission_error",
            Self::RateLimited { .. } => "rate_limit_error",
            Self::PayloadTooLarge | Self::CalloutRequestTooLarge { .. } => "request_too_large",
            Self::UpstreamUnavailable
            | Self::UpstreamTimeout
            | Self::AliasUnavailable
            | Self::AuthUnavailable
            | Self::BudgetUnavailable
            | Self::Busy
            | Self::Unpriceable
            | Self::Internal
            | Self::CalloutUnavailable { .. } => "api_error",
        }
    }
}

impl GatewayError {
    /// The response in `shape`, with the retry headers either way.
    #[must_use]
    pub fn into_response_as(self, shape: ErrorShape) -> Response {
        let body = match shape {
            ErrorShape::Anthropic => json!({
                "type": "error",
                "error": {
                    "type": self.error_type(),
                    "message": self.to_string(),
                    "garmr": self.garmr_object(),
                },
            }),
            ErrorShape::OpenAi => crate::provider::openai::error::body(&self),
        };
        let mut response = (self.status(), Json(body)).into_response();
        let headers = response.headers_mut();
        for &(name, value) in self.retry_headers() {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        if let Self::RateLimited {
            retry_after_secs, ..
        } = self
        {
            let secs = retry_after_secs.max(1);
            if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
                headers.insert(HeaderName::from_static(RETRY_AFTER), value);
            }
        }
        headers.insert(REASON_HEADER, reason_header(self.reason()));
        response
    }
}

/// The `garmr` object of an error body: `reason`, the request ID of the
/// request being answered (`null` outside one), and `resets_at` (RFC 3339,
/// UTC) when given and representable.
pub(crate) fn garmr_object(reason: ReasonCode, resets_at: Option<UtcDateTime>) -> Value {
    let request_id = crate::request_id::current().map(|id| Value::from(id.as_str()));
    let resets_at = resets_at.and_then(|at| at.format(&Rfc3339).ok());
    let fields = [
        ("reason", Some(Value::from(reason.as_str()))),
        ("request_id", Some(request_id.unwrap_or(Value::Null))),
        ("resets_at", resets_at.map(Value::from)),
    ];
    Value::Object(
        fields
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?)))
            .collect::<Map<_, _>>(),
    )
}

/// The `callout_reason` shown for a callout's code: the code when it is
/// `^[a-z0-9_]{1,64}$`, else (and for nothing a callout may send) the fixed
/// `invalid_reason`. The answer reader already enforces this; checking it
/// again here keeps a code that bypassed it out of the client's body.
fn callout_reason(code: &str) -> &str {
    let valid = (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_');
    if valid {
        code
    } else {
        crate::callout::answer::INVALID_REASON
    }
}

/// The [`REASON_HEADER`] value for `reason`.
pub(crate) fn reason_header(reason: ReasonCode) -> HeaderValue {
    HeaderValue::from_static(reason.as_str())
}

/// Anthropic's shape: the default for every route but `/v1/chat/completions`.
impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        self.into_response_as(ErrorShape::Anthropic)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    async fn body_json(response: Response) -> serde_json::Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn invalid_key_maps_to_401_authentication_error() {
        let response = GatewayError::InvalidKey.into_response();

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let body = body_json(response).await;
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "authentication_error");
    }

    /// A budget refusal with no reset time, as the tests build it.
    fn exhausted(message: &'static str) -> GatewayError {
        GatewayError::BudgetExhausted {
            message,
            resets_at: None,
        }
    }

    #[tokio::test]
    async fn anthropic_s_shape_is_its_two_fields_plus_the_garmr_object_byte_for_byte() {
        // Arrange: each case builds its error afresh (it isn't `Clone`).
        type MakeError = fn() -> GatewayError;
        let cases: [(MakeError, &str); 5] = [
            (
                || GatewayError::InvalidKey,
                r#"{"error":{"garmr":{"reason":"invalid_api_key","request_id":null},"message":"invalid API key","type":"authentication_error"},"type":"error"}"#,
            ),
            (
                || GatewayError::BadRequest("x"),
                r#"{"error":{"garmr":{"reason":"invalid_request","request_id":null},"message":"invalid request: x","type":"invalid_request_error"},"type":"error"}"#,
            ),
            (
                || GatewayError::InvalidField {
                    message: "n must be an integer from 1 to 128",
                    param: "n",
                },
                r#"{"error":{"garmr":{"reason":"invalid_field","request_id":null},"message":"invalid request: n must be an integer from 1 to 128","type":"invalid_request_error"},"type":"error"}"#,
            ),
            (
                || exhausted("daily budget exhausted for this team"),
                r#"{"error":{"garmr":{"reason":"budget_exhausted","request_id":null},"message":"daily budget exhausted for this team","type":"permission_error"},"type":"error"}"#,
            ),
            (
                || GatewayError::BudgetExhausted {
                    message: "daily budget exhausted for this team",
                    resets_at: Some(time::macros::utc_datetime!(2026-11-16 00:00)),
                },
                r#"{"error":{"garmr":{"reason":"budget_exhausted","request_id":null,"resets_at":"2026-11-16T00:00:00Z"},"message":"daily budget exhausted for this team","type":"permission_error"},"type":"error"}"#,
            ),
        ];

        for (error, expected) in cases {
            // Act: the default and the explicit shape alike.
            let explicit = error().into_response_as(ErrorShape::Anthropic);
            let default = error().into_response();

            // Assert
            assert_eq!(explicit.status(), default.status(), "{expected}");
            assert_eq!(explicit.headers(), default.headers(), "{expected}");
            let explicit = explicit.into_body().collect().await.unwrap().to_bytes();
            let default = default.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(explicit, default);
            assert_eq!(std::str::from_utf8(&default).unwrap(), expected);
        }
        let refused = exhausted("x").into_response_as(ErrorShape::Anthropic);
        assert_eq!(
            refused.headers()["x-should-retry"],
            "false",
            "retry headers kept"
        );
    }

    /// One of every variant.
    fn every_error() -> Vec<GatewayError> {
        vec![
            GatewayError::MissingKey,
            GatewayError::NotFound,
            GatewayError::InvalidKey,
            GatewayError::BadRequest("x"),
            GatewayError::InvalidField {
                message: "x",
                param: "n",
            },
            GatewayError::ModelNotFound,
            GatewayError::PayloadTooLarge,
            GatewayError::RequestTimeout,
            GatewayError::UpstreamUnavailable,
            GatewayError::UpstreamTimeout,
            GatewayError::AliasUnavailable,
            GatewayError::AuthUnavailable,
            exhausted("x"),
            GatewayError::BudgetUnavailable,
            GatewayError::Busy,
            GatewayError::ModelNotPriced,
            GatewayError::ProviderNotPriced,
            GatewayError::Unpriceable,
            GatewayError::RateLimited {
                message: "rate limit exceeded for this key; retry shortly",
                retry_after_secs: 10,
            },
            GatewayError::EndUserNotAllowed,
            GatewayError::Internal,
            denied("x"),
            GatewayError::CalloutUnavailable {
                callout: "x".into(),
            },
            GatewayError::CalloutRequestTooLarge {
                callout: "x".into(),
            },
        ]
    }

    #[tokio::test]
    async fn every_error_names_its_reason_in_the_header_and_both_bodies() {
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            for error in every_error() {
                // Arrange
                let reason = error.reason().as_str();

                // Act
                let response = error.into_response_as(shape);

                // Assert
                assert_eq!(response.headers()[REASON_HEADER], reason, "{shape:?}");
                let body = body_json(response).await;
                assert_eq!(body["error"]["garmr"]["reason"], reason, "{shape:?}");
            }
        }
    }

    #[test]
    fn every_reason_but_the_replaced_upstream_error_belongs_to_one_variant() {
        // Act
        let reasons: Vec<_> = every_error().iter().map(GatewayError::reason).collect();

        // Assert
        for code in ReasonCode::ALL {
            let expected = usize::from(code != ReasonCode::UpstreamError);
            let count = reasons.iter().filter(|&&reason| reason == code).count();
            assert_eq!(count, expected, "{code}");
        }
    }

    #[tokio::test]
    async fn the_request_id_is_the_one_being_answered() {
        // Arrange
        let id = crate::request_id::RequestId::generate();

        // Act
        let response =
            crate::request_id::scope(id.clone(), async { GatewayError::Busy.into_response() })
                .await;

        // Assert
        assert_eq!(
            body_json(response).await["error"]["garmr"]["request_id"],
            id.as_str()
        );
    }

    #[tokio::test]
    async fn only_a_budget_refusal_with_a_known_reset_says_when_it_resets() {
        // Arrange
        let reset = time::macros::utc_datetime!(2026-12-01 00:00);
        let refused = GatewayError::BudgetExhausted {
            message: "monthly budget exhausted for this team",
            resets_at: Some(reset),
        };

        // Act
        let refused = body_json(refused.into_response_as(ErrorShape::OpenAi)).await;
        let unknown = body_json(exhausted("x").into_response()).await;
        let other = body_json(GatewayError::Internal.into_response()).await;

        // Assert
        assert_eq!(
            refused["error"]["garmr"]["resets_at"],
            "2026-12-01T00:00:00Z"
        );
        assert!(unknown["error"]["garmr"].get("resets_at").is_none());
        assert!(other["error"]["garmr"].get("resets_at").is_none());
    }

    #[tokio::test]
    async fn auth_unavailable_maps_to_503_api_error() {
        let response = GatewayError::AuthUnavailable.into_response();

        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body_json(response).await["error"]["type"], "api_error");
    }

    #[tokio::test]
    async fn internal_error_returns_generic_500_message() {
        let response = GatewayError::Internal.into_response();

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_json(response).await;
        assert_eq!(body["error"]["type"], "api_error");
        assert_eq!(body["error"]["message"], "internal error");
    }

    #[tokio::test]
    async fn upstream_timeout_maps_to_504_api_error() {
        let response = GatewayError::UpstreamTimeout.into_response();

        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(body_json(response).await["error"]["type"], "api_error");
    }

    #[tokio::test]
    async fn budget_refusals_are_403_permission_errors_and_outages_503() {
        // Arrange
        let cases = [
            (
                exhausted("daily budget exhausted for this team"),
                StatusCode::FORBIDDEN,
                "permission_error",
                "daily budget exhausted for this team",
            ),
            (
                GatewayError::ModelNotPriced,
                StatusCode::FORBIDDEN,
                "permission_error",
                "model is not in the gateway price catalog",
            ),
            (
                GatewayError::BudgetUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "api_error",
                "budget service is temporarily unavailable",
            ),
        ];

        for (error, status, error_type, message) in cases {
            // Act
            let response = error.into_response();

            // Assert
            assert_eq!(response.status(), status);
            let body = body_json(response).await;
            assert_eq!(body["error"]["type"], error_type);
            assert_eq!(body["error"]["message"], message);
        }
    }

    #[test]
    fn refusals_that_will_fail_again_say_not_to_retry() {
        for error in [
            exhausted("daily budget exhausted for this team"),
            GatewayError::ModelNotPriced,
            GatewayError::ProviderNotPriced,
            GatewayError::Unpriceable,
        ] {
            // Act
            let response = error.into_response();

            // Assert
            assert_eq!(response.headers()["x-should-retry"], "false");
            assert!(response.headers().get("retry-after").is_none());
        }
    }

    #[test]
    fn a_store_that_is_briefly_unavailable_says_to_retry_after_a_second() {
        for error in [
            GatewayError::BudgetUnavailable,
            GatewayError::AuthUnavailable,
            GatewayError::Busy,
            GatewayError::AliasUnavailable,
        ] {
            // Act
            let response = error.into_response();

            // Assert
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["x-should-retry"], "true");
            assert_eq!(response.headers()["retry-after"], "1");
        }
    }

    #[test]
    fn other_errors_leave_retrying_to_the_client() {
        for error in [
            GatewayError::InvalidKey,
            GatewayError::BadRequest("x"),
            GatewayError::UpstreamUnavailable,
            GatewayError::UpstreamTimeout,
            GatewayError::Internal,
        ] {
            // Act
            let response = error.into_response();

            // Assert
            assert!(response.headers().get("x-should-retry").is_none());
            assert!(response.headers().get("retry-after").is_none());
        }
    }

    #[tokio::test]
    async fn an_unpriceable_estimate_is_a_500_with_a_static_message() {
        // Act
        let response = GatewayError::Unpriceable.into_response();

        // Assert
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = body_json(response).await;
        assert_eq!(body["error"]["type"], "api_error");
        assert_eq!(
            body["error"]["message"],
            "the request's cost cannot be estimated"
        );
    }

    fn denied(reason: &str) -> GatewayError {
        GatewayError::CalloutDenied {
            callout: "office-hours".into(),
            reason: reason.into(),
        }
    }

    #[tokio::test]
    async fn a_callout_denial_is_a_403_naming_the_entry_and_its_code_in_both_shapes() {
        for (shape, error_type) in [
            (ErrorShape::Anthropic, "permission_error"),
            (ErrorShape::OpenAi, "invalid_request_error"),
        ] {
            // Act
            let response = denied("outside_office_hours").into_response_as(shape);

            // Assert
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{shape:?}");
            assert_eq!(response.headers()[REASON_HEADER], "callout_denied");
            assert_eq!(response.headers()["x-should-retry"], "false");
            let body = body_json(response).await;
            let garmr = &body["error"]["garmr"];
            assert_eq!(garmr["reason"], "callout_denied", "{shape:?}");
            assert_eq!(garmr["callout"], "office-hours", "{shape:?}");
            assert_eq!(garmr["callout_reason"], "outside_office_hours", "{shape:?}");
            assert_eq!(body["error"]["type"], error_type, "{shape:?}");
            assert_eq!(
                body["error"]["message"],
                "a policy check set by the gateway's operator denied this request"
            );
        }
    }

    #[tokio::test]
    async fn a_callout_code_that_breaks_the_pattern_is_shown_as_invalid_reason() {
        for code in [
            "",
            "Has Spaces",
            "<script>",
            &"a".repeat(65),
            "invalid_reason",
        ] {
            // Act
            let body = body_json(denied(code).into_response()).await;

            // Assert
            assert_eq!(
                body["error"]["garmr"]["callout_reason"], "invalid_reason",
                "{code:?}"
            );
        }
        let body = body_json(denied(&"a".repeat(64)).into_response()).await;
        assert_eq!(body["error"]["garmr"]["callout_reason"], "a".repeat(64));
    }

    #[tokio::test]
    async fn a_callout_that_fails_under_deny_is_a_retryable_503_naming_the_entry() {
        for shape in [ErrorShape::Anthropic, ErrorShape::OpenAi] {
            // Act
            let response = GatewayError::CalloutUnavailable {
                callout: "office-hours".into(),
            }
            .into_response_as(shape);

            // Assert
            assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(response.headers()["x-should-retry"], "true");
            assert_eq!(response.headers()["retry-after"], "1");
            let body = body_json(response).await;
            assert_eq!(body["error"]["garmr"]["reason"], "callout_unavailable");
            assert_eq!(body["error"]["garmr"]["callout"], "office-hours");
            assert!(body["error"]["garmr"].get("callout_reason").is_none());
        }
    }

    #[tokio::test]
    async fn a_projection_over_the_cap_is_a_413_that_says_not_to_retry() {
        for (shape, error_type) in [
            (ErrorShape::Anthropic, "request_too_large"),
            (ErrorShape::OpenAi, "invalid_request_error"),
        ] {
            // Act
            let response = GatewayError::CalloutRequestTooLarge {
                callout: "office-hours".into(),
            }
            .into_response_as(shape);

            // Assert
            assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
            assert_eq!(response.headers()["x-should-retry"], "false");
            let body = body_json(response).await;
            assert_eq!(body["error"]["type"], error_type, "{shape:?}");
            assert_eq!(
                body["error"]["garmr"]["reason"],
                "callout_request_too_large"
            );
            assert_eq!(body["error"]["garmr"]["callout"], "office-hours");
        }
    }

    #[tokio::test]
    async fn errors_from_no_callout_carry_no_callout_fields() {
        for error in every_error() {
            if error.reason().as_str().starts_with("callout_") {
                continue;
            }
            // Act
            let body = body_json(error.into_response()).await;

            // Assert
            assert!(body["error"]["garmr"].get("callout").is_none());
            assert!(body["error"]["garmr"].get("callout_reason").is_none());
        }
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn mcp_reason_codes_render_in_garmr_object_and_reason_header() {
        for code in ReasonCode::MCP {
            // Act
            let object = garmr_object(code, None);
            let header = reason_header(code);

            // Assert
            assert_eq!(object["reason"], code.as_str(), "{code:?}");
            assert_eq!(header, code.as_str(), "{code:?}");
            assert!(!code.as_str().is_empty(), "{code:?}");
        }
    }
}
