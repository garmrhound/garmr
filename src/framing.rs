//! Request framing on the gateway's API routes, checked from the headers
//! before the body is read or the caller authenticated: a `content-length`
//! over the body limit ([`crate::proxy::MAX_REQUEST_BODY_BYTES`]) is a 413
//! at once, rather than once that much has arrived. It never reaches a
//! handler, so it writes no usage record (as a refused key doesn't).
//!
//! A request carrying both `transfer-encoding` and `content-length` never
//! gets here as such: hyper reads it by `transfer-encoding` alone, drops the
//! `content-length` header and closes the connection after answering, the
//! handling RFC 9112 section 6.3 allows (`tests/it/framing.rs` pins it).

use axum::{
    extract::{Request, State},
    http::{HeaderMap, header},
    middleware::Next,
    response::{IntoResponse, Response},
};

use crate::{
    error::{ErrorShape, GatewayError},
    proxy::MAX_REQUEST_BODY_BYTES,
};

/// The error shape a route's framing refusals take.
#[derive(Debug, Clone, Copy)]
pub enum Shape {
    /// The route's own shape.
    Fixed(ErrorShape),
    /// Chosen by the client, as `GET /v1/models` does.
    ByClient,
}

/// Middleware: a declared body over the limit is a 413 before it is read.
pub async fn check(State(shape): State<Shape>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    if !declares_body_over(headers, MAX_REQUEST_BODY_BYTES) {
        return next.run(request).await;
    }
    let error = GatewayError::PayloadTooLarge;
    let shape = match shape {
        Shape::Fixed(shape) => shape,
        Shape::ByClient => ErrorShape::of_client(headers),
    };
    tracing::debug!(
        reason = error.reason().as_str(),
        "refused a request from its framing headers"
    );
    error.into_response_as(shape).into_response()
}

/// Whether any `content-length` header declares more than `limit` bytes.
/// Values that aren't numbers are left to hyper, which refuses them.
#[must_use]
pub fn declares_body_over(headers: &HeaderMap, limit: usize) -> bool {
    headers
        .get_all(header::CONTENT_LENGTH)
        .iter()
        .any(|value| over_limit(value.as_bytes(), limit))
}

/// Whether a `content-length` value declares more than `limit` bytes. One
/// that isn't a number is left to hyper, which refuses it.
fn over_limit(value: &[u8], limit: usize) -> bool {
    std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .is_some_and(|length| length > limit as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_length_over_the_limit_counts() {
        let limit = MAX_REQUEST_BODY_BYTES as u64;
        assert!(!over_limit(
            limit.to_string().as_bytes(),
            MAX_REQUEST_BODY_BYTES
        ));
        assert!(over_limit(
            (limit + 1).to_string().as_bytes(),
            MAX_REQUEST_BODY_BYTES
        ));
        assert!(!over_limit(b"not a number", MAX_REQUEST_BODY_BYTES));
        assert!(over_limit(b" 99999999999999 ", MAX_REQUEST_BODY_BYTES));
    }

    #[test]
    fn declares_body_over_checks_every_content_length_against_the_limit() {
        let mut headers = HeaderMap::new();
        headers.append(header::CONTENT_LENGTH, "100".parse().unwrap());
        assert!(!declares_body_over(&headers, 100));
        assert!(declares_body_over(&headers, 99));

        headers.append(header::CONTENT_LENGTH, "101".parse().unwrap());
        assert!(declares_body_over(&headers, 100));
    }
}
