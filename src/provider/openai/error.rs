//! OpenAI's error body, `{"error":{"message","type","param","code"}}`, for
//! every error on `POST /v1/chat/completions` (authentication included).
//! The status and the retry headers are the same as in Anthropic's shape
//! ([`GatewayError::into_response_as`]); only the body differs.
//!
//! Every value is static: the message is the variant's text and `param`
//! names a request field, never its value. Beside OpenAI's four fields,
//! `error.garmr` carries Garmr's reason code and request ID (decision 4 of
//! milestone 4b); `code` keeps OpenAI's values, which SDKs branch on.
//!
//! **Budget refusals are `insufficient_quota`.** It is the type OpenAI
//! clients and tools already read as "out of credit, don't retry", unlike
//! `permission_error`, which they read as a key without access. The status
//! stays 403 (OpenAI sends 429, which SDKs retry), and `x-should-retry:
//! false` comes with it.

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::error::{GatewayError, ReasonCode, garmr_object};

/// OpenAI's `type` for errors it would call its own fault.
const SERVER_ERROR: &str = "server_error";
const INVALID_REQUEST: &str = "invalid_request_error";

/// The body for `error`.
#[must_use]
pub fn body(error: &GatewayError) -> Value {
    let (error_type, code) = type_and_code(error);
    json!({
        "error": {
            "message": error.to_string(),
            "type": error_type,
            "param": param(error),
            "code": code,
            "garmr": error.garmr_object(),
        }
    })
}

/// The fixed text sent in place of a self-hosted provider's error body.
pub const UPSTREAM_ERROR_MESSAGE: &str = "the upstream provider returned an error";

/// The static body sent for a self-hosted provider's error answer (see
/// `Provider::passes_upstream_error_bodies`): OpenAI's shape, its `code`
/// by status class, Garmr's `upstream_error` reason, and nothing from the
/// upstream.
#[must_use]
pub fn upstream_error_body(status: StatusCode) -> Value {
    let code = if status == StatusCode::TOO_MANY_REQUESTS {
        "rate_limit_exceeded"
    } else if status.is_client_error() {
        "client_error"
    } else {
        "server_error"
    };
    json!({
        "error": {
            "message": UPSTREAM_ERROR_MESSAGE,
            "type": "upstream_error",
            "param": null,
            "code": code,
            "garmr": garmr_object(ReasonCode::UpstreamError, None),
        }
    })
}

/// OpenAI's `error.type` and `error.code` for `error`.
fn type_and_code(error: &GatewayError) -> (&'static str, Option<&'static str>) {
    match error {
        GatewayError::MissingKey | GatewayError::InvalidKey => {
            (INVALID_REQUEST, Some("invalid_api_key"))
        }
        GatewayError::BadRequest(_) | GatewayError::InvalidField { .. } => (INVALID_REQUEST, None),
        GatewayError::NotFound => (INVALID_REQUEST, Some("unknown_url")),
        GatewayError::ModelNotFound => (INVALID_REQUEST, Some("model_not_found")),
        GatewayError::PayloadTooLarge | GatewayError::CalloutRequestTooLarge { .. } => {
            (INVALID_REQUEST, Some("request_too_large"))
        }
        GatewayError::CalloutDenied { .. } => (INVALID_REQUEST, Some("callout_denied")),
        GatewayError::RequestTimeout => (INVALID_REQUEST, Some("request_timeout")),
        GatewayError::BudgetExhausted { .. } => ("insufficient_quota", Some("insufficient_quota")),
        GatewayError::RateLimited { .. } => ("rate_limit_error", Some("rate_limit_exceeded")),
        GatewayError::EndUserNotAllowed => ("permission_error", Some("end_user_not_allowed")),
        GatewayError::ModelNotPriced | GatewayError::ProviderNotPriced => {
            (INVALID_REQUEST, Some("model_not_priced"))
        }
        GatewayError::UpstreamUnavailable
        | GatewayError::UpstreamTimeout
        | GatewayError::AliasUnavailable
        | GatewayError::AuthUnavailable
        | GatewayError::BudgetUnavailable
        | GatewayError::Busy
        | GatewayError::Unpriceable
        | GatewayError::Internal
        | GatewayError::CalloutUnavailable { .. } => (SERVER_ERROR, None),
    }
}

/// The request field at fault, if one is.
fn param(error: &GatewayError) -> Option<&'static str> {
    match error {
        GatewayError::InvalidField { param, .. } => Some(param),
        GatewayError::ModelNotFound
        | GatewayError::ModelNotPriced
        | GatewayError::ProviderNotPriced => Some("model"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use http_body_util::BodyExt;

    use super::*;
    use crate::error::ErrorShape;

    fn exhausted() -> GatewayError {
        GatewayError::BudgetExhausted {
            message: "daily budget exhausted for this team",
            resets_at: None,
        }
    }

    async fn rendered(error: GatewayError) -> (StatusCode, axum::http::HeaderMap, Value) {
        let response = error.into_response_as(ErrorShape::OpenAi);
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn every_error_has_openai_s_four_fields_and_the_garmr_object_only() {
        for error in [
            GatewayError::MissingKey,
            GatewayError::InvalidKey,
            GatewayError::BadRequest("x"),
            GatewayError::ModelNotFound,
            exhausted(),
            GatewayError::Internal,
        ] {
            // Act
            let (_, _, body) = rendered(error).await;

            // Assert
            let object = body.as_object().unwrap();
            assert_eq!(object.len(), 1, "{body}");
            let mut keys: Vec<_> = body["error"].as_object().unwrap().keys().collect();
            keys.sort_unstable();
            assert_eq!(keys, ["code", "garmr", "message", "param", "type"]);
            let mut garmr: Vec<_> = body["error"]["garmr"].as_object().unwrap().keys().collect();
            garmr.sort_unstable();
            assert_eq!(garmr, ["reason", "request_id"]);
        }
    }

    #[tokio::test]
    async fn codes_and_types_follow_openai() {
        // Arrange
        let cases = [
            (
                GatewayError::InvalidKey,
                StatusCode::UNAUTHORIZED,
                "invalid_request_error",
                json!("invalid_api_key"),
                Value::Null,
            ),
            (
                GatewayError::MissingKey,
                StatusCode::UNAUTHORIZED,
                "invalid_request_error",
                json!("invalid_api_key"),
                Value::Null,
            ),
            (
                GatewayError::ModelNotFound,
                StatusCode::NOT_FOUND,
                "invalid_request_error",
                json!("model_not_found"),
                json!("model"),
            ),
            (
                GatewayError::InvalidField {
                    message: "n must be an integer from 1 to 128",
                    param: "n",
                },
                StatusCode::BAD_REQUEST,
                "invalid_request_error",
                Value::Null,
                json!("n"),
            ),
            (
                exhausted(),
                StatusCode::FORBIDDEN,
                "insufficient_quota",
                json!("insufficient_quota"),
                Value::Null,
            ),
            (
                GatewayError::ModelNotPriced,
                StatusCode::FORBIDDEN,
                "invalid_request_error",
                json!("model_not_priced"),
                json!("model"),
            ),
            (
                GatewayError::ProviderNotPriced,
                StatusCode::FORBIDDEN,
                "invalid_request_error",
                json!("model_not_priced"),
                json!("model"),
            ),
            (
                GatewayError::BudgetUnavailable,
                StatusCode::SERVICE_UNAVAILABLE,
                "server_error",
                Value::Null,
                Value::Null,
            ),
            (
                GatewayError::UpstreamUnavailable,
                StatusCode::BAD_GATEWAY,
                "server_error",
                Value::Null,
                Value::Null,
            ),
        ];

        for (error, status, error_type, code, param) in cases {
            // Act
            let (got_status, _, body) = rendered(error).await;

            // Assert
            assert_eq!(got_status, status);
            assert_eq!(body["error"]["type"], error_type, "{body}");
            assert_eq!(body["error"]["code"], code, "{body}");
            assert_eq!(body["error"]["param"], param, "{body}");
        }
    }

    #[test]
    fn a_replaced_upstream_error_has_static_text_and_a_code_by_class() {
        for (status, code) in [
            (StatusCode::TOO_MANY_REQUESTS, "rate_limit_exceeded"),
            (StatusCode::BAD_REQUEST, "client_error"),
            (StatusCode::INTERNAL_SERVER_ERROR, "server_error"),
            (StatusCode::SERVICE_UNAVAILABLE, "server_error"),
        ] {
            // Act
            let body = upstream_error_body(status);

            // Assert
            assert_eq!(body["error"]["code"], code, "{status}");
            assert_eq!(body["error"]["type"], "upstream_error");
            assert_eq!(body["error"]["message"], UPSTREAM_ERROR_MESSAGE);
            assert!(body["error"]["param"].is_null());
            assert_eq!(body["error"]["garmr"]["reason"], "upstream_error");
        }
    }

    #[tokio::test]
    async fn the_message_is_the_static_text_and_retry_headers_are_kept() {
        // Act
        let (_, refused, refusal) = rendered(exhausted()).await;
        let (_, busy, _) = rendered(GatewayError::BudgetUnavailable).await;
        let (status, crowded, body) = rendered(GatewayError::Busy).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(crowded["x-should-retry"], "true");
        assert_eq!(body["error"]["type"], "server_error");

        // Assert
        assert_eq!(
            refusal["error"]["message"],
            "daily budget exhausted for this team"
        );
        assert_eq!(refused["x-should-retry"], "false");
        assert_eq!(busy["x-should-retry"], "true");
        assert_eq!(busy["retry-after"], "1");
    }
}
