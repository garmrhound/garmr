//! The metrics listener: `GET /metrics`, in the Prometheus text format, on
//! its own port (`[metrics] listen_addr`), never the gateway's or the admin
//! API's unless `server.single_port` mounts it on the gateway's
//! (`single_port`). It reads only memory (counters, the outage state, the
//! snapshot's age) and never the database, so a scrape works while
//! Postgres is down.
//!
//! With `GARMR_METRICS_TOKEN` set, a scrape needs it as a bearer token,
//! compared as a SHA-256 digest in constant time; without it, scrapes need
//! no token, as Prometheus expects, so keep the port private.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Router,
    extract::{ConnectInfo, Request, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{
            AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, WWW_AUTHENTICATE, X_CONTENT_TYPE_OPTIONS,
        },
    },
    middleware::{Next, from_fn},
    response::{IntoResponse, Response},
    routing::get,
};

use crate::{
    admin_api::AdminToken,
    config::Secret,
    control::ControlCache,
    logging::LogThrottle,
    metrics::{self, FarZoneGauges, Gauges, Metrics},
    store::{Health, Outage, TwoZone},
    store_mode::StoreMode,
};

/// What a scrape reads.
#[derive(Clone)]
pub struct MetricsState {
    metrics: Arc<Metrics>,
    /// `None` when the gateway has no spend store (tests).
    outage: Option<Arc<Outage>>,
    cache: Arc<ControlCache>,
    /// Kept only as a digest; `None` means no token is needed.
    token: Option<Arc<AdminToken>>,
    /// Reported as `garmr_store_mode`; `None` leaves the series out.
    store_mode: Option<StoreMode>,
    /// Strict's far zone, when `[database] two_zone_strict` is on.
    two_zone: Option<Arc<TwoZone>>,
    /// At most one "rejected metrics scrape" line per second.
    rejection_log: Arc<LogThrottle>,
}

impl MetricsState {
    #[must_use]
    pub fn new(
        metrics: Arc<Metrics>,
        outage: Option<Arc<Outage>>,
        cache: Arc<ControlCache>,
        token: Option<&Secret>,
    ) -> Self {
        Self {
            metrics,
            outage,
            cache,
            token: token.map(|token| Arc::new(AdminToken::new(token))),
            store_mode: None,
            two_zone: None,
            rejection_log: Arc::new(LogThrottle::new()),
        }
    }

    /// Reports `two_zone`'s far zone (`garmr_far_zone_*`).
    #[must_use]
    pub fn with_two_zone(self, two_zone: Arc<TwoZone>) -> Self {
        Self {
            two_zone: Some(two_zone),
            ..self
        }
    }

    /// Reports `mode` as `garmr_store_mode{mode="…"} 1`.
    #[must_use]
    pub fn with_store_mode(self, mode: StoreMode) -> Self {
        Self {
            store_mode: Some(mode),
            ..self
        }
    }
}

/// Builds the metrics router. `main` serves it on `[metrics] listen_addr`,
/// or mounts it on the gateway's listener in single-port mode.
pub fn build_metrics_app(state: MetricsState) -> Router {
    Router::new()
        .route("/metrics", get(scrape))
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found\n") })
        .layer(from_fn(add_security_headers))
        .with_state(state)
}

/// Sets `X-Content-Type-Options: nosniff` and `Cache-Control: no-store` if
/// absent, so every metrics response (200, 401, 404) carries each once.
async fn add_security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers
        .entry(X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static("no-store"));
    response
}

async fn scrape(State(state): State<MetricsState>, request: Request) -> Response {
    if let Some(token) = &state.token
        && !bearer(request.headers()).is_some_and(|presented| token.matches(presented))
    {
        return reject(&state.rejection_log, &request);
    }
    let text = metrics::render(&state.metrics, &gauges(&state));
    ([(CONTENT_TYPE, metrics::CONTENT_TYPE)], text).into_response()
}

/// The 401 for a scrape without a valid token, logged at most once a second.
fn reject(throttle: &LogThrottle, request: &Request) -> Response {
    if let Some(suppressed) = throttle.allow() {
        let peer = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ConnectInfo(addr)| addr.ip().to_string());
        tracing::warn!(
            peer,
            suppressed,
            "rejected metrics scrape without a valid metrics token"
        );
    }
    (
        StatusCode::UNAUTHORIZED,
        [(WWW_AUTHENTICATE, "Bearer")],
        "a valid metrics token is required\n",
    )
        .into_response()
}

/// The live gauges, read now.
fn gauges(state: &MetricsState) -> Gauges {
    let snapshot_age_seconds = state.cache.snapshot().age().as_secs_f64();
    let Some(outage) = &state.outage else {
        return Gauges {
            store_mode: state.store_mode,
            snapshot_age_seconds,
            ..Gauges::default()
        };
    };
    let stats = outage.stats();
    let count = |value: usize| u64::try_from(value).unwrap_or(u64::MAX);
    Gauges {
        store_mode: state.store_mode,
        store_health: Some(match stats.health {
            Health::Up => 0,
            Health::Recovering => 1,
            Health::Down => 2,
        }),
        store_unhealthy_seconds: stats.unhealthy_for.map_or(0.0, |for_| for_.as_secs_f64()),
        outage_buffered: count(stats.buffered),
        outage_buffer_used: count(stats.buffer_used),
        outage_buffer_capacity: count(stats.buffer_capacity),
        outage_buffer_full: stats.buffer_full,
        settle_queued: count(stats.settle_queued),
        settle_in_flight: count(stats.settle_in_flight),
        settle_high_water: count(stats.settle_high_water),
        snapshot_age_seconds,
        spend_resync_age_seconds: stats.resync_age.map(|age| age.as_secs_f64()),
        far_zone: state.two_zone.as_ref().map(|two_zone| {
            let far = two_zone.stats();
            FarZoneGauges {
                open: far.open,
                claims: count(far.claims),
                unsettled_requests: count(far.unsettled_requests),
                admitted_total: far.admitted_total,
                near_admitted_total: far.near_admitted_total,
                claim_failures_total: far.claim_failures_total,
                renewals_in_flight: count(far.renewals_in_flight),
                release_failures_total: far.release_failures_total,
            }
        }),
    }
}

/// The token in exactly one `Authorization: Bearer` header.
fn bearer(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let value = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let (scheme, token) = value.to_str().ok()?.split_once(' ')?;
    (scheme.eq_ignore_ascii_case("bearer") && !token.is_empty()).then_some(token)
}

#[cfg(test)]
mod tests {
    use std::{io, sync::Mutex};

    use axum::body::Body;
    use tower::ServiceExt;
    use tracing_subscriber::fmt::MakeWriter;

    use super::*;
    use crate::control::ControlSnapshot;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("not poisoned")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Captured {
        type Writer = Self;

        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    #[tokio::test]
    async fn refused_scrapes_emit_a_throttled_warning_without_the_token() {
        // Arrange
        let captured = Captured::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(captured.clone())
            .finish();
        let _guard = tracing::subscriber::set_default(subscriber);

        let secret = Secret::new("expected-metrics-token-0123456789abcdef");
        let wrong = "presented-wrong-token-abcdef0123456789";
        let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
        let app = build_metrics_app(MetricsState::new(
            Arc::new(Metrics::new(false)),
            None,
            cache,
            Some(&secret),
        ));
        let peer: SocketAddr = "127.0.0.1:41234".parse().unwrap();
        let make_req = |auth: Option<&str>| {
            let mut builder = Request::get("/metrics?token=query-secret");
            if let Some(token) = auth {
                builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
            }
            let mut req = builder.body(Body::empty()).unwrap();
            req.extensions_mut().insert(ConnectInfo(peer));
            req
        };

        // Act
        let first = app.clone().oneshot(make_req(None)).await.unwrap();
        let second = app.clone().oneshot(make_req(Some(wrong))).await.unwrap();

        // Assert
        assert_eq!(first.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(second.status(), StatusCode::UNAUTHORIZED);

        let bytes = captured.0.lock().expect("not poisoned").clone();
        let logged = String::from_utf8(bytes).expect("utf-8");
        assert_eq!(logged.lines().count(), 1, "{logged}");
        assert!(
            logged.contains("peer=\"127.0.0.1\"") || logged.contains("peer=127.0.0.1"),
            "{logged}"
        );
        assert!(logged.contains("suppressed=0"), "{logged}");
        assert!(!logged.contains(secret.expose()), "{logged}");
        assert!(!logged.contains(wrong), "{logged}");
        assert!(!logged.contains("query-secret"), "{logged}");
    }
}
