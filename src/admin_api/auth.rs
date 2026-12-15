//! The admin login: `Authorization: Bearer <token>`, exactly once, where the
//! token is the bootstrap admin token (`GARMR_ADMIN_TOKEN`) or an active,
//! unexpired admin key. Gateway keys are never accepted (`x-api-key` is
//! ignored, and a gateway key is simply a wrong token).
//!
//! The presented token and the bootstrap one are compared as SHA-256
//! digests, in constant time, so the comparison's timing says nothing about
//! the token. Only a token shaped like an admin key is looked up, by its
//! SHA-256. No token is ever logged. Whoever is let in is recorded as the
//! request's [`AdminCaller`], which every audit row it writes names.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, Request, State},
    http::header::AUTHORIZATION,
    middleware::Next,
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};

use super::{AdminCaller, AdminState, error::ApiError};
use crate::{admin, config::Secret, loggable_path, logging::LogThrottle};

/// What the audit log records for every change made with the admin token.
pub const ADMIN_CALLER: &str = "bootstrap-admin";
/// What the audit log records for an admin key: this, then the key's name.
pub const ADMIN_KEY_CALLER_PREFIX: &str = "admin-key:";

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

/// Lets a request through only with the admin token or an active admin
/// key, and records who is calling as its [`AdminCaller`].
pub async fn require_admin(
    State(state): State<AdminState>,
    mut request: Request,
    next: Next,
) -> Response {
    // Owned, so nothing borrowed from the request is held across the lookup.
    let presented = presented(&request).map(str::to_owned);
    match identify(&state, presented.as_deref()).await {
        Ok(Some(caller)) => {
            request.extensions_mut().insert(caller);
            next.run(request).await
        }
        Ok(None) => reject(&request),
        // The key can't be checked: an error, never a login.
        Err(error) => error.into_response(),
    }
}

/// Whether `request` could log in: it presents the bootstrap token, or a
/// token shaped like an admin key (which only the database can check).
/// Anything else is refused by [`require_admin`] without a lookup, so it
/// needs no in-flight slot and can't take one from a caller who can log in.
pub(super) fn may_log_in(state: &AdminState, request: &Request) -> bool {
    presented(request)
        .is_some_and(|token| state.token.matches(token) || admin::is_admin_key_shaped(token))
}

/// Who `presented` belongs to: the bootstrap admin, an active admin key, or
/// no one.
async fn identify(
    state: &AdminState,
    presented: Option<&str>,
) -> Result<Option<AdminCaller>, ApiError> {
    let Some(presented) = presented else {
        return Ok(None);
    };
    if state.token.matches(presented) {
        return Ok(Some(AdminCaller::Bootstrap));
    }
    // Any other shape is refused before taking a database connection.
    if !admin::is_admin_key_shaped(presented) {
        return Ok(None);
    }
    let mut conn = state.conn().await?;
    let key = admin::find_active_admin_key(&mut conn, presented).await?;
    Ok(key.map(|key| AdminCaller::AdminKey { name: key.name }))
}

/// The 401 for a request without a valid token, logged at most once a second.
fn reject(request: &Request) -> Response {
    if let Some(suppressed) = REJECTION_LOG.allow() {
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip().to_string());
        tracing::warn!(
            peer,
            path = loggable_path(request.uri().path()).as_str(),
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
