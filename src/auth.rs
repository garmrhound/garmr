//! Authentication: every protected request must carry a valid gateway key.
//!
//! Rules (strict on purpose, so behaviour is predictable behind any proxy):
//! - The key comes from `Authorization: Bearer <key>` or `x-api-key: <key>`.
//!   Anthropic's SDKs send `x-api-key`, so existing clients only need a new
//!   base URL.
//! - Each of those headers may appear at most once.
//! - If both are present they must carry the same key. A header that is
//!   present but malformed is an error; we never fall back to the other one.
//! - Keys must start with [`KEY_PREFIX`] and be at most [`MAX_KEY_LEN`] bytes;
//!   anything else is rejected before hashing.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{SystemTime, UNIX_EPOCH},
};

use axum::{
    extract::{ConnectInfo, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, header::AUTHORIZATION},
    middleware::Next,
    response::Response,
};

use crate::{
    AppState,
    error::{ErrorShape, GatewayError},
    identity::{Identity, KEY_PREFIX, MAX_KEY_LEN},
};

const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");

/// At most one "rejected unauthenticated request" line per second.
static REJECTION_LOG: LogThrottle = LogThrottle::new();

/// Lets one event through per wall-clock second and counts the rest.
pub(crate) struct LogThrottle {
    current_second: AtomicU64,
    suppressed: AtomicU64,
}

impl LogThrottle {
    pub(crate) const fn new() -> Self {
        Self {
            current_second: AtomicU64::new(u64::MAX),
            suppressed: AtomicU64::new(0),
        }
    }

    /// `Some(suppressed count)` if this event may be logged now.
    pub(crate) fn allow(&self) -> Option<u64> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_secs());
        self.allow_at(now)
    }

    fn allow_at(&self, second: u64) -> Option<u64> {
        if self.current_second.swap(second, Ordering::Relaxed) == second {
            self.suppressed.fetch_add(1, Ordering::Relaxed);
            None
        } else {
            Some(self.suppressed.swap(0, Ordering::Relaxed))
        }
    }
}

/// Extracts the gateway key from the request headers.
///
/// # Errors
/// - [`GatewayError::MissingKey`]: neither header is present.
/// - [`GatewayError::InvalidKey`]: a header is malformed, or the key has the
///   wrong prefix or length.
/// - [`GatewayError::BadRequest`]: a header is repeated, or the two headers
///   carry different keys.
pub fn presented_key(headers: &HeaderMap) -> Result<&str, GatewayError> {
    // A proxy in front of us might read a different copy of a repeated header.
    if is_repeated(headers, &AUTHORIZATION) || is_repeated(headers, &X_API_KEY) {
        return Err(GatewayError::BadRequest(
            "send each authentication header only once",
        ));
    }

    let bearer = headers.get(AUTHORIZATION).map(parse_bearer).transpose()?;
    let api_key = headers.get(X_API_KEY).map(parse_api_key).transpose()?;

    let key = match (bearer, api_key) {
        // Checked first: the next arm would otherwise silently pick Authorization.
        (Some(from_auth), Some(from_api_key)) if from_auth != from_api_key => {
            return Err(GatewayError::BadRequest(
                "send the key in Authorization or x-api-key, not both",
            ));
        }
        (Some(key), _) | (None, Some(key)) => key,
        (None, None) => return Err(GatewayError::MissingKey),
    };
    check_format(key)
}

fn is_repeated(headers: &HeaderMap, name: &HeaderName) -> bool {
    headers.get_all(name).iter().nth(1).is_some()
}

fn check_format(key: &str) -> Result<&str, GatewayError> {
    if key.starts_with(KEY_PREFIX) && key.len() <= MAX_KEY_LEN {
        Ok(key)
    } else {
        Err(GatewayError::InvalidKey)
    }
}

fn parse_bearer(value: &HeaderValue) -> Result<&str, GatewayError> {
    let value = value.to_str().map_err(|_| GatewayError::InvalidKey)?;
    let (scheme, token) = value.split_once(' ').ok_or(GatewayError::InvalidKey)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Err(GatewayError::InvalidKey);
    }
    non_empty(token.trim())
}

fn parse_api_key(value: &HeaderValue) -> Result<&str, GatewayError> {
    let value = value.to_str().map_err(|_| GatewayError::InvalidKey)?;
    non_empty(value.trim())
}

fn non_empty(key: &str) -> Result<&str, GatewayError> {
    if key.is_empty() {
        Err(GatewayError::InvalidKey)
    } else {
        Ok(key)
    }
}

/// Resolves the caller from the request headers.
///
/// # Errors
/// Everything [`presented_key`] returns, plus [`GatewayError::InvalidKey`]
/// for an unknown key and [`GatewayError::AuthUnavailable`] when the key
/// store cannot decide.
pub async fn authenticate(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Arc<Identity>, GatewayError> {
    let key = presented_key(headers)?;
    match state.keys.resolve(key).await {
        Ok(Some(identity)) => Ok(identity),
        Ok(None) => Err(GatewayError::InvalidKey),
        Err(error) => {
            tracing::error!(%error, "key store could not authenticate request");
            Err(GatewayError::AuthUnavailable)
        }
    }
}

/// Marks credential headers sensitive so `Debug` output of the request
/// (e.g. trace logging) redacts them. Repeats were already rejected.
fn mark_credentials_sensitive(headers: &mut HeaderMap) {
    for name in [AUTHORIZATION, X_API_KEY] {
        if let Some(value) = headers.get_mut(name) {
            value.set_sensitive(true);
        }
    }
}

/// Middleware: authenticates the request, marks credential headers sensitive
/// (so debug output redacts them), and stores the [`Identity`] in the request
/// extensions for handlers further down. Refusals are in Anthropic's shape.
pub async fn require_identity(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    identify(&state, request, next, ErrorShape::Anthropic).await
}

/// [`require_identity`] for `/v1/chat/completions`: the same rules, with
/// refusals in OpenAI's shape, which its SDKs parse.
pub async fn require_identity_openai(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    identify(&state, request, next, ErrorShape::OpenAi).await
}

/// [`require_identity`] for a route both kinds of client call
/// (`GET /v1/models`): refusals in the shape [`ErrorShape::of_client`]
/// picks from the request's headers.
pub async fn require_identity_by_client(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    let shape = ErrorShape::of_client(request.headers());
    identify(&state, request, next, shape).await
}

async fn identify(
    state: &AppState,
    mut request: Request,
    next: Next,
    shape: ErrorShape,
) -> Response {
    let identity = match authenticate(state, request.headers()).await {
        Ok(identity) => identity,
        Err(error) => {
            // No usage record for unauthenticated requests: this line is the
            // only trace, with the peer address for spotting key guessing.
            let peer = request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(addr)| addr.ip());
            // Throttled: unauthenticated callers must not be able to flood logs.
            // Behind a load balancer `peer` is the balancer's address.
            if let Some(suppressed) = REJECTION_LOG.allow() {
                tracing::warn!(
                    peer = peer.map(|ip| ip.to_string()),
                    reason = %error,
                    suppressed_since_last = suppressed,
                    "rejected unauthenticated request"
                );
            }
            return error.into_response_as(shape);
        }
    };
    mark_credentials_sensitive(request.headers_mut());
    request.extensions_mut().insert(identity);
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use axum::{
        Extension, Router,
        body::Body,
        http::{Request as HttpRequest, StatusCode},
        middleware::from_fn_with_state,
        routing::get,
    };
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    use super::*;
    use crate::budget::test_support::allow_all;
    use crate::identity::test_support::{ALICE_KEY, FailingStore, alice_store};
    use crate::proxy::test_support::unused_upstream;

    const KEY_1: &str = "sk-garmr-1";
    const KEY_2: &str = "sk-garmr-2";

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    fn assert_rejected(pairs: &[(&'static str, &str)], expected: fn(&GatewayError) -> bool) {
        let map = headers(pairs);
        let result = presented_key(&map);
        assert!(
            result.as_ref().is_err_and(expected),
            "unexpected result: {result:?}"
        );
    }

    // ---- presented_key: accepted forms ----

    #[test]
    fn reads_bearer_token() {
        let h = headers(&[("authorization", "Bearer sk-garmr-1")]);

        assert_eq!(presented_key(&h).unwrap(), KEY_1);
    }

    #[test]
    fn reads_x_api_key() {
        let h = headers(&[("x-api-key", KEY_1)]);

        assert_eq!(presented_key(&h).unwrap(), KEY_1);
    }

    #[test]
    fn bearer_scheme_is_case_insensitive() {
        let h = headers(&[("authorization", "bearer sk-garmr-1")]);

        assert_eq!(presented_key(&h).unwrap(), KEY_1);
    }

    #[test]
    fn same_key_in_both_headers_is_accepted() {
        let h = headers(&[("authorization", "Bearer sk-garmr-1"), ("x-api-key", KEY_1)]);

        assert_eq!(presented_key(&h).unwrap(), KEY_1);
    }

    // ---- presented_key: rejections ----

    #[test]
    fn missing_key_is_rejected() {
        assert_rejected(&[], |e| matches!(e, GatewayError::MissingKey));
    }

    #[test]
    fn non_bearer_scheme_is_rejected() {
        assert_rejected(&[("authorization", "Basic dXNlcjpwYXNz")], |e| {
            matches!(e, GatewayError::InvalidKey)
        });
    }

    #[test]
    fn tab_between_scheme_and_token_is_rejected() {
        assert_rejected(&[("authorization", "Bearer\tsk-garmr-1")], |e| {
            matches!(e, GatewayError::InvalidKey)
        });
    }

    #[test]
    fn empty_bearer_token_is_rejected() {
        assert_rejected(&[("authorization", "Bearer   ")], |e| {
            matches!(e, GatewayError::InvalidKey)
        });
    }

    #[test]
    fn empty_x_api_key_is_rejected() {
        assert_rejected(&[("x-api-key", "")], |e| {
            matches!(e, GatewayError::InvalidKey)
        });
    }

    #[test]
    fn key_without_prefix_is_rejected() {
        assert_rejected(&[("x-api-key", "sk-ant-api03-xyz")], |e| {
            matches!(e, GatewayError::InvalidKey)
        });
    }

    #[test]
    fn overlong_key_is_rejected() {
        let long_key = format!("{KEY_PREFIX}{}", "a".repeat(MAX_KEY_LEN));

        assert_rejected(&[("x-api-key", &long_key)], |e| {
            matches!(e, GatewayError::InvalidKey)
        });
    }

    #[test]
    fn conflicting_keys_in_both_headers_are_rejected() {
        assert_rejected(
            &[("authorization", "Bearer sk-garmr-1"), ("x-api-key", KEY_2)],
            |e| matches!(e, GatewayError::BadRequest(_)),
        );
    }

    #[test]
    fn malformed_authorization_does_not_fall_back_to_x_api_key() {
        assert_rejected(
            &[
                ("authorization", "Basic dXNlcjpwYXNz"),
                ("x-api-key", KEY_1),
            ],
            |e| matches!(e, GatewayError::InvalidKey),
        );
    }

    #[test]
    fn repeated_authorization_header_is_rejected() {
        assert_rejected(
            &[
                ("authorization", "Bearer sk-garmr-1"),
                ("authorization", "Bearer sk-garmr-1"),
            ],
            |e| matches!(e, GatewayError::BadRequest(_)),
        );
    }

    #[test]
    fn repeated_x_api_key_header_is_rejected() {
        assert_rejected(&[("x-api-key", KEY_1), ("x-api-key", KEY_2)], |e| {
            matches!(e, GatewayError::BadRequest(_))
        });
    }

    // ---- middleware ----

    /// A router whose only route reports the resolved developer and whether
    /// the credential header was marked sensitive.
    fn protected_app(state: AppState) -> Router {
        Router::new()
            .route(
                "/whoami",
                get(
                    |Extension(identity): Extension<Arc<Identity>>, headers: HeaderMap| async move {
                        let sensitive = headers
                            .get(X_API_KEY)
                            .is_some_and(HeaderValue::is_sensitive);
                        format!("{} sensitive={sensitive}", identity.developer)
                    },
                ),
            )
            .layer(from_fn_with_state(state.clone(), require_identity))
            .with_state(state)
    }

    fn alice_app() -> Router {
        protected_app(
            AppState::new(Arc::new(alice_store()), unused_upstream(), allow_all())
                .expect("an Anthropic upstream"),
        )
    }

    async fn call(app: Router, header: Option<(&str, &str)>) -> (StatusCode, String) {
        let mut builder = HttpRequest::get("/whoami");
        if let Some((name, value)) = header {
            builder = builder.header(name, value);
        }
        let response = app
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }

    #[tokio::test]
    async fn valid_key_reaches_handler_with_identity_and_redacted_header() {
        let (status, body) = call(alice_app(), Some(("x-api-key", ALICE_KEY))).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, "alice sensitive=true");
    }

    #[tokio::test]
    async fn unknown_key_gets_401_authentication_error() {
        let (status, body) = call(alice_app(), Some(("x-api-key", "sk-garmr-test-mallory"))).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["error"]["type"], "authentication_error");
    }

    #[tokio::test]
    async fn the_openai_middleware_refuses_in_openai_s_shape() {
        // Arrange
        let state = AppState::new(Arc::new(alice_store()), unused_upstream(), allow_all())
            .expect("an Anthropic upstream");
        let app = Router::new()
            .route("/whoami", get(|| async { "ok" }))
            .layer(from_fn_with_state(state.clone(), require_identity_openai))
            .with_state(state);

        // Act
        let (missing, missing_body) = call(app.clone(), None).await;
        let bearer = format!("Bearer {ALICE_KEY}");
        let (valid, _) = call(app, Some(("authorization", &bearer))).await;

        // Assert
        assert_eq!(missing, StatusCode::UNAUTHORIZED);
        let json: serde_json::Value = serde_json::from_str(&missing_body).unwrap();
        assert_eq!(json["error"]["type"], "invalid_request_error");
        assert_eq!(json["error"]["code"], "invalid_api_key");
        assert!(json.get("type").is_none(), "not Anthropic's shape: {json}");
        assert_eq!(valid, StatusCode::OK);
    }

    #[tokio::test]
    async fn missing_key_gets_401() {
        let (status, _) = call(alice_app(), None).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn key_store_outage_gets_503_not_401() {
        let app = protected_app(
            AppState::new(Arc::new(FailingStore), unused_upstream(), allow_all())
                .expect("an Anthropic upstream"),
        );

        let (status, body) = call(app, Some(("x-api-key", ALICE_KEY))).await;

        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        let json: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(json["error"]["type"], "api_error");
    }

    #[test]
    fn rejection_log_throttle_allows_one_line_per_second_and_counts_the_rest() {
        let throttle = LogThrottle::new();

        assert_eq!(throttle.allow_at(10), Some(0));
        assert_eq!(throttle.allow_at(10), None);
        assert_eq!(throttle.allow_at(10), None);
        assert_eq!(
            throttle.allow_at(11),
            Some(2),
            "reports the 2 suppressed lines"
        );
        assert_eq!(throttle.allow_at(11), None);
    }
}
