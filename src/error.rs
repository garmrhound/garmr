//! Errors returned to clients, shaped like the route's API errors so SDKs
//! handle them: Anthropic's on `/v1/messages` (and every other route), and
//! OpenAI's on `/v1/chat/completions` ([`ErrorShape`]).
//!
//! Rule: every message here is sent to the client, so variants carry only
//! static text. Log the real cause (upstream errors, parse errors, URLs) with
//! `tracing` at the call site, then return a variant from this enum.

use axum::{
    Json,
    http::{HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::json;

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
    #[error("upstream provider is unavailable")]
    UpstreamUnavailable,
    #[error("upstream provider timed out")]
    UpstreamTimeout,
    #[error("authentication service is temporarily unavailable")]
    AuthUnavailable,
    /// A budget refused the request. The message is one of a fixed set
    /// (`budget::exhausted_message`). 403, so SDKs don't retry it.
    #[error("{0}")]
    BudgetExhausted(&'static str),
    #[error("budget service is temporarily unavailable")]
    BudgetUnavailable,
    /// Too many large bodies are being read at once
    /// (`proxy::large_body`); a retry soon should get through.
    #[error("the gateway is busy; retry shortly")]
    Busy,
    #[error("model is not in the gateway price catalog")]
    ModelNotPriced,
    /// The estimate's cost can't be computed (only absurd catalogs get
    /// here). The same request fails the same way, so it isn't retried.
    #[error("the request's cost cannot be estimated")]
    Unpriceable,
    #[error("internal error")]
    Internal,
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
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UpstreamUnavailable => StatusCode::BAD_GATEWAY,
            Self::UpstreamTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::AuthUnavailable | Self::BudgetUnavailable | Self::Busy => {
                StatusCode::SERVICE_UNAVAILABLE
            }
            Self::BudgetExhausted(_) | Self::ModelNotPriced => StatusCode::FORBIDDEN,
            Self::Unpriceable | Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// `x-should-retry` and `retry-after`, for the errors whose outcome a
    /// retry would or wouldn't change; none for the rest, so clients use
    /// their own defaults.
    pub(crate) fn retry_headers(&self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::BudgetExhausted(_) | Self::ModelNotPriced | Self::Unpriceable => {
                &[(SHOULD_RETRY, "false")]
            }
            Self::AuthUnavailable | Self::BudgetUnavailable | Self::Busy => {
                &[(SHOULD_RETRY, "true"), (RETRY_AFTER, RETRY_AFTER_SECS)]
            }
            Self::MissingKey
            | Self::NotFound
            | Self::InvalidKey
            | Self::BadRequest(_)
            | Self::InvalidField { .. }
            | Self::ModelNotFound
            | Self::PayloadTooLarge
            | Self::UpstreamUnavailable
            | Self::UpstreamTimeout
            | Self::Internal => &[],
        }
    }

    /// Anthropic's `error.type` value for this error.
    fn error_type(&self) -> &'static str {
        match self {
            Self::MissingKey | Self::InvalidKey => "authentication_error",
            Self::BadRequest(_) | Self::InvalidField { .. } => "invalid_request_error",
            Self::NotFound | Self::ModelNotFound => "not_found_error",
            Self::BudgetExhausted(_) | Self::ModelNotPriced => "permission_error",
            Self::PayloadTooLarge => "request_too_large",
            Self::UpstreamUnavailable
            | Self::UpstreamTimeout
            | Self::AuthUnavailable
            | Self::BudgetUnavailable
            | Self::Busy
            | Self::Unpriceable
            | Self::Internal => "api_error",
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
                "error": { "type": self.error_type(), "message": self.to_string() },
            }),
            ErrorShape::OpenAi => crate::provider::openai::error::body(&self),
        };
        let mut response = (self.status(), Json(body)).into_response();
        for &(name, value) in self.retry_headers() {
            response.headers_mut().insert(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        response
    }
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

    #[tokio::test]
    async fn anthropic_s_shape_is_unchanged_byte_for_byte() {
        // Arrange: each case builds its error afresh (it isn't `Clone`).
        type MakeError = fn() -> GatewayError;
        let cases: [(MakeError, &str); 4] = [
            (
                || GatewayError::InvalidKey,
                r#"{"error":{"message":"invalid API key","type":"authentication_error"},"type":"error"}"#,
            ),
            (
                || GatewayError::BadRequest("x"),
                r#"{"error":{"message":"invalid request: x","type":"invalid_request_error"},"type":"error"}"#,
            ),
            (
                || GatewayError::InvalidField {
                    message: "n must be an integer from 1 to 128",
                    param: "n",
                },
                r#"{"error":{"message":"invalid request: n must be an integer from 1 to 128","type":"invalid_request_error"},"type":"error"}"#,
            ),
            (
                || GatewayError::BudgetExhausted("daily budget exhausted for this team"),
                r#"{"error":{"message":"daily budget exhausted for this team","type":"permission_error"},"type":"error"}"#,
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
        let refused = GatewayError::BudgetExhausted("x").into_response_as(ErrorShape::Anthropic);
        assert_eq!(
            refused.headers()["x-should-retry"],
            "false",
            "retry headers kept"
        );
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
                GatewayError::BudgetExhausted("daily budget exhausted for this team"),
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
            GatewayError::BudgetExhausted("daily budget exhausted for this team"),
            GatewayError::ModelNotPriced,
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
}
