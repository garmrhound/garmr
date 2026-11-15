//! The admin API's one error shape:
//! `{"error": {"type": "<stable code>", "message": "<static text>"}}`.
//!
//! Messages are fixed text or come from [`AdminError`], which names schema
//! rules but never echoes the database or the request. The cause of a 5xx
//! is logged here, with `Display` only.

use axum::{
    Json,
    extract::rejection::{JsonRejection, PathRejection, QueryRejection},
    http::{
        HeaderValue, StatusCode,
        header::{RETRY_AFTER, WWW_AUTHENTICATE},
    },
    response::{IntoResponse, Response},
};
use serde::Serialize;

use crate::{admin::AdminError, store};

/// Why an admin request failed. `message` is shown to the caller.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            kind,
            message: message.into(),
        }
    }

    /// 400 with a fixed message.
    #[must_use]
    pub fn bad_request(message: &'static str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }

    /// 400 naming the field, with a parse error whose text never echoes
    /// the input (such as `MoneyParseError`).
    #[must_use]
    pub fn bad_field(field: &'static str, error: &impl std::fmt::Display) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            format!("{field}: {error}"),
        )
    }

    #[must_use]
    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "a valid admin token is required",
        )
    }

    /// A valid caller asking for something its credential may not do.
    #[must_use]
    pub fn forbidden(message: &'static str) -> Self {
        Self::new(StatusCode::FORBIDDEN, "permission_error", message)
    }

    /// 404 with a fixed message, for something that isn't a database row.
    #[must_use]
    pub fn not_found(message: &'static str) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    /// 422: a price override for a provider this gateway has no prices
    /// for (not configured, or configured without prices). The name isn't
    /// echoed.
    #[must_use]
    pub fn unknown_provider() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "unknown_provider",
            "provider is not configured with prices on this gateway",
        )
    }

    /// 422: replacement rates for a provider in the OpenAI Chat format,
    /// whose prices the five Anthropic-shaped rate columns can't express.
    #[must_use]
    pub fn rates_not_supported() -> Self {
        Self::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "rates_not_supported",
            "this provider is priced in the OpenAI Chat format: an override may set only \
             discount_ppm, not rates_usd_per_mtok",
        )
    }

    #[must_use]
    pub fn no_route() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "no such admin route")
    }

    /// 405, in the same shape as every other error.
    #[must_use]
    pub fn method_not_allowed() -> Self {
        Self::new(
            StatusCode::METHOD_NOT_ALLOWED,
            "method_not_allowed",
            "this admin route does not take that method",
        )
    }

    /// 503: too many admin requests at once.
    #[must_use]
    pub fn busy() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "busy",
            "too many admin requests at once; try again",
        )
    }

    /// 503: the request took too long.
    #[must_use]
    pub fn timed_out() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the admin request took too long; try again",
        )
    }

    /// 503: the database can't be reached right now.
    #[must_use]
    pub fn unavailable() -> Self {
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "unavailable",
            "the database is unavailable; try again",
        )
    }

    #[must_use]
    pub fn status(&self) -> StatusCode {
        self.status
    }

    #[must_use]
    pub fn kind(&self) -> &'static str {
        self.kind
    }
}

#[derive(Serialize)]
struct Envelope<'a> {
    error: Body<'a>,
}

#[derive(Serialize)]
struct Body<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    message: &'a str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = Envelope {
            error: Body {
                kind: self.kind,
                message: &self.message,
            },
        };
        let mut response = (self.status, Json(body)).into_response();
        let headers = response.headers_mut();
        match self.status {
            StatusCode::UNAUTHORIZED => {
                headers.insert(WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
            }
            StatusCode::SERVICE_UNAVAILABLE => {
                headers.insert(RETRY_AFTER, HeaderValue::from_static("1"));
            }
            _ => {}
        }
        response
    }
}

impl From<AdminError> for ApiError {
    fn from(error: AdminError) -> Self {
        let message = error.to_string();
        let (status, kind) = match &error {
            AdminError::NotFound(_) => (StatusCode::NOT_FOUND, "not_found"),
            AdminError::Ambiguous(_) => (StatusCode::CONFLICT, "ambiguous"),
            AdminError::Inactive(_) => (StatusCode::CONFLICT, "inactive"),
            AdminError::Conflict { .. } => (StatusCode::CONFLICT, "conflict"),
            AdminError::TooManyKeys => (StatusCode::CONFLICT, "limit_reached"),
            AdminError::Forbidden => (StatusCode::CONFLICT, "forbidden_change"),
            AdminError::BadReference { .. } => {
                (StatusCode::UNPROCESSABLE_ENTITY, "invalid_reference")
            }
            AdminError::Invalid { .. } | AdminError::NoChange | AdminError::Price(_) => {
                (StatusCode::BAD_REQUEST, "invalid_request")
            }
            AdminError::Busy => (StatusCode::SERVICE_UNAVAILABLE, "busy"),
            AdminError::Store(source) if store::is_unavailable(source) => {
                tracing::warn!(error = %source, "admin request: the database is unavailable");
                return Self::unavailable();
            }
            AdminError::Store(source) => {
                tracing::error!(error = %source, "admin request failed in the database");
                return internal();
            }
            AdminError::Random(source) => {
                tracing::error!(error = %source, "admin request: cannot generate a key");
                return internal();
            }
            AdminError::Audit(source) => {
                tracing::error!(error = %source, "admin request: cannot handle an audit document");
                return internal();
            }
        };
        Self::new(status, kind, message)
    }
}

/// A pool that can't hand out a connection.
impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        AdminError::Store(error).into()
    }
}

fn internal() -> ApiError {
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "the admin request failed; see the gateway log",
    )
}

/// A body that is too large, not JSON, or not this endpoint's shape. The
/// parser's own text is dropped: it can quote the request.
impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        match rejection.status() {
            StatusCode::PAYLOAD_TOO_LARGE => Self::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request_too_large",
                "the request body is over 64 KiB",
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE => {
                Self::bad_request("the request body must be JSON (Content-Type: application/json)")
            }
            _ => Self::bad_request(
                "the request body is not valid JSON for this endpoint: check field names, \
                 types and required fields",
            ),
        }
    }
}

impl From<PathRejection> for ApiError {
    fn from(rejection: PathRejection) -> Self {
        if rejection.status().is_server_error() {
            // A route whose handler expects a parameter the path lacks.
            tracing::error!(error = %rejection.body_text(), "admin route is miswired");
            return internal();
        }
        Self::bad_request("a membership in the path must be its id (a UUID)")
    }
}

impl From<QueryRejection> for ApiError {
    fn from(_: QueryRejection) -> Self {
        Self::bad_request("the query string is not valid: use after=<id> and limit=1..500")
    }
}
