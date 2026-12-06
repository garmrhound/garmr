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

use std::sync::Arc;

use axum::{
    Router,
    extract::State,
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE},
    },
    response::{IntoResponse, Response},
    routing::get,
};

use crate::{
    admin_api::AdminToken,
    config::Secret,
    control::ControlCache,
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
        .with_state(state)
}

async fn scrape(State(state): State<MetricsState>, headers: HeaderMap) -> Response {
    if let Some(token) = &state.token
        && !bearer(&headers).is_some_and(|presented| token.matches(presented))
    {
        return (
            StatusCode::UNAUTHORIZED,
            [(WWW_AUTHENTICATE, "Bearer")],
            "a valid metrics token is required\n",
        )
            .into_response();
    }
    let text = metrics::render(&state.metrics, &gauges(&state));
    ([(CONTENT_TYPE, metrics::CONTENT_TYPE)], text).into_response()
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
