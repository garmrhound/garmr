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
    http::header,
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
    let too_large = headers
        .get_all(header::CONTENT_LENGTH)
        .iter()
        .any(|value| over_limit(value.as_bytes()));
    if !too_large {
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

/// Whether a `content-length` value declares more than the body limit. One
/// that isn't a number is left to hyper, which refuses it.
fn over_limit(value: &[u8]) -> bool {
    std::str::from_utf8(value)
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok())
        .is_some_and(|length| length > MAX_REQUEST_BODY_BYTES as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_length_over_the_limit_counts() {
        let limit = MAX_REQUEST_BODY_BYTES as u64;
        assert!(!over_limit(limit.to_string().as_bytes()));
        assert!(over_limit((limit + 1).to_string().as_bytes()));
        assert!(!over_limit(b"not a number"));
        assert!(over_limit(b" 99999999999999 "));
    }
}
