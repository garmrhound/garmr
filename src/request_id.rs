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

    /// Whether `id` has the shape [`Self::generate`] makes: `req_garmr_`
    /// and 32 lowercase hex digits (the decision store's key).
    #[must_use]
    pub fn is_gateway_id(id: &str) -> bool {
        id.strip_prefix("req_garmr_").is_some_and(|hex| {
            hex.len() == 32
                && hex
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
    }
}

tokio::task_local! {
    /// The ID of the request the current task is answering.
    static CURRENT: RequestId;
}

/// The ID of the request being answered, if the caller runs inside
/// [`assign_request_id`] or [`scope`]: what an error body names.
#[must_use]
pub fn current() -> Option<RequestId> {
    CURRENT.try_with(Clone::clone).ok()
}

/// Runs `future` as part of request `id`, so [`current`] returns it. A task
/// spawned for a request (which doesn't inherit the scope) uses this.
pub async fn scope<F: Future>(id: RequestId, future: F) -> F::Output {
    CURRENT.scope(id, future).await
}

/// Outermost middleware: assigns the ID, puts it in the request
/// extensions, a tracing span (so every log line carries it) and the
/// task-local [`current`] (so error bodies carry it), and returns it in
/// [`REQUEST_ID_HEADER`].
pub async fn assign_request_id(mut request: Request, next: Next) -> Response {
    let request_id = RequestId::generate();
    request.extensions_mut().insert(request_id.clone());
    let span = tracing::info_span!("request", request_id = request_id.as_str());

    let mut response = scope(request_id.clone(), next.run(request).instrument(span)).await;
    if let Ok(value) = HeaderValue::from_str(request_id.as_str()) {
        response.headers_mut().insert(REQUEST_ID_HEADER, value);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_id_has_the_gateway_shape_and_nothing_else_does() {
        assert!(RequestId::is_gateway_id(RequestId::generate().as_str()));
        for id in [
            "",
            "req_garmr_",
            "req_garmr_0123456789ABCDEF0123456789abcdef",
            "req_garmr_0123456789abcdef0123456789abcde",
            "req_garmr_0123456789abcdef0123456789abcdef0",
            "req_other_0123456789abcdef0123456789abcdef",
        ] {
            assert!(!RequestId::is_gateway_id(id), "{id}");
        }
    }

    #[test]
    fn generated_ids_are_prefixed_and_unique() {
        let first = RequestId::generate();
        let second = RequestId::generate();

        assert!(first.as_str().starts_with("req_garmr_"));
        assert_eq!(first.as_str().len(), "req_garmr_".len() + 32);
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn the_current_id_is_the_scope_s_and_none_outside_one() {
        // Arrange
        let id = RequestId::generate();

        // Act
        let inside = scope(id.clone(), async { current() }).await;

        // Assert
        assert_eq!(inside, Some(id));
        assert_eq!(current(), None);
    }
}
