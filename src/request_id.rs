//! A gateway request ID on every response, so a client's error can be
//! matched to the gateway's logs.

use std::sync::Arc;

use axum::{
    extract::Request,
    http::{HeaderName, HeaderValue},
    middleware::Next,
    response::Response,
};
use tracing::Instrument;
use uuid::Uuid;

/// Response header carrying the gateway request ID. Anthropic's own
/// `request-id` header is passed through separately.
pub const REQUEST_ID_HEADER: HeaderName = HeaderName::from_static("x-garmr-request-id");

/// Unique ID of one gateway request, e.g. `req_garmr_3f2a…`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestId(Arc<str>);

impl RequestId {
    #[must_use]
    pub fn generate() -> Self {
        Self(format!("req_garmr_{}", Uuid::new_v4().simple()).into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Outermost middleware: assigns the ID, puts it in the request
/// extensions and a tracing span (so every log line carries it), and returns
/// it in [`REQUEST_ID_HEADER`].
pub async fn assign_request_id(mut request: Request, next: Next) -> Response {
    let request_id = RequestId::generate();
    request.extensions_mut().insert(request_id.clone());
    let span = tracing::info_span!("request", request_id = request_id.as_str());

    let mut response = next.run(request).instrument(span).await;
    if let Ok(value) = HeaderValue::from_str(request_id.as_str()) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_are_prefixed_and_unique() {
        let first = RequestId::generate();
        let second = RequestId::generate();

        assert!(first.as_str().starts_with("req_garmr_"));
        assert_eq!(first.as_str().len(), "req_garmr_".len() + 32);
        assert_ne!(first, second);
    }
}
