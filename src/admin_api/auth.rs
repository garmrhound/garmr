//! The admin login: `Authorization: Bearer <GARMR_ADMIN_TOKEN>`, exactly
//! once. Gateway keys are never accepted (`x-api-key` is ignored, and a
//! gateway key is simply a wrong token).
//!
//! The presented token and the configured one are compared as SHA-256
//! digests, in constant time, so the comparison's timing says nothing about
//! the token. Neither is ever logged.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::header::AUTHORIZATION,
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

use super::error::ApiError;
use crate::{auth::LogThrottle, config::Secret};

/// The audit actor for every change made with the admin token.
pub const ADMIN_ACTOR: &str = "bootstrap-admin";

/// At most one "rejected admin request" line per second.
static REJECTION_LOG: LogThrottle = LogThrottle::new();

/// The configured admin token, kept only as its digest.
pub struct AdminToken {
    sha256: [u8; 32],
}

impl AdminToken {
    #[must_use]
    pub fn new(token: &Secret) -> Self {
        Self {
            sha256: Sha256::digest(token.expose().as_bytes()).into(),
        }
    }

    /// Whether `presented` is the token.
    #[must_use]
    pub fn matches(&self, presented: &str) -> bool {
        let digest: [u8; 32] = Sha256::digest(presented.as_bytes()).into();
        constant_time_eq(&digest, &self.sha256)
    }
}

/// Compares every byte, whatever the first difference.
fn constant_time_eq(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let difference = a.iter().zip(b).fold(0_u8, |acc, (x, y)| acc | (x ^ y));
    std::hint::black_box(difference) == 0
}

/// The bearer token in the request: one `Authorization` header with the
/// `Bearer` scheme (any case) and a non-empty token.
fn presented(request: &Request) -> Option<&str> {
    let mut values = request.headers().get_all(AUTHORIZATION).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

/// Lets a request through only with the admin token.
pub async fn require_admin(
    State(token): State<Arc<AdminToken>>,
    request: Request,
    next: Next,
) -> Response {
    if presented(&request).is_some_and(|presented| token.matches(presented)) {
        return next.run(request).await;
    }
    if let Some(suppressed) = REJECTION_LOG.allow() {
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip().to_string());
        tracing::warn!(
            peer,
            path = request.uri().path(),
            suppressed,
            "rejected admin request without a valid admin token"
        );
    }
    ApiError::unauthorized().into_response()
}

#[cfg(test)]
mod tests {
    use axum::body::Body;

    use super::*;

    fn token() -> AdminToken {
        AdminToken::new(&Secret::new("a".repeat(32)))
    }

    fn request(authorization: &[&str]) -> Request {
        let builder = authorization
            .iter()
            .fold(Request::builder(), |builder, value| {
                builder.header(AUTHORIZATION, *value)
            });
        builder.body(Body::empty()).unwrap()
    }

    #[test]
    fn only_the_configured_token_matches() {
        // Arrange
        let token = token();

        // Act + Assert
        assert!(token.matches(&"a".repeat(32)));
        assert!(!token.matches(&"a".repeat(31)));
        assert!(!token.matches(&"b".repeat(32)));
        assert!(!token.matches(""));
    }

    #[test]
    fn the_token_comes_from_one_bearer_header() {
        let cases: [(&[&str], Option<&str>); 6] = [
            (&["Bearer abc"], Some("abc")),
            (&["bearer abc"], Some("abc")),
            (&["Basic abc"], None),
            (&["Bearer "], None),
            (&["Bearer abc", "Bearer abc"], None),
            (&[], None),
        ];
        for (headers, expected) in cases {
            // Act
            let request = request(headers);

            // Assert
            assert_eq!(presented(&request), expected, "{headers:?}");
        }
    }

    #[test]
    fn digests_compare_equal_only_when_identical() {
        // Arrange
        let a = [7_u8; 32];
        let mut b = a;
        b[31] ^= 1;

        // Act + Assert
        assert!(constant_time_eq(&a, &a));
        assert!(!constant_time_eq(&a, &b));
    }
}
