//! Errors returned to clients, shaped like Anthropic API errors so SDKs handle them.
//!
//! Rule: every message here is sent to the client, so variants carry only
//! static text. Log the real cause (upstream errors, parse errors, URLs) with
//! `tracing` at the call site, then return a variant from this enum.

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("missing API key: send `Authorization: Bearer <key>` or `x-api-key: <key>`")]
    MissingKey,
    #[error("invalid API key")]
    InvalidKey,
    #[error("invalid request: {0}")]
    BadRequest(&'static str),
    #[error("request body is too large")]
    PayloadTooLarge,
    #[error("upstream provider is unavailable")]
    UpstreamUnavailable,
    #[error("upstream provider timed out")]
    UpstreamTimeout,
    #[error("authentication service is temporarily unavailable")]
    AuthUnavailable,
    #[error("internal error")]
    Internal,
}

impl GatewayError {
    /// HTTP status sent to the client.
    pub(crate) fn status(&self) -> StatusCode {
        match self {
            Self::MissingKey | Self::InvalidKey => StatusCode::UNAUTHORIZED,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::PayloadTooLarge => StatusCode::PAYLOAD_TOO_LARGE,
            Self::UpstreamUnavailable => StatusCode::BAD_GATEWAY,
            Self::UpstreamTimeout => StatusCode::GATEWAY_TIMEOUT,
            Self::AuthUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    /// Anthropic's `error.type` value for this error.
    fn error_type(&self) -> &'static str {
        match self {
            Self::MissingKey | Self::InvalidKey => "authentication_error",
            Self::BadRequest(_) => "invalid_request_error",
            Self::PayloadTooLarge => "request_too_large",
            Self::UpstreamUnavailable
            | Self::UpstreamTimeout
            | Self::AuthUnavailable
            | Self::Internal => "api_error",
        }
    }
}

impl IntoResponse for GatewayError {
    fn into_response(self) -> Response {
        let body = json!({
            "type": "error",
            "error": { "type": self.error_type(), "message": self.to_string() },
        });
        (self.status(), Json(body)).into_response()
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
}
