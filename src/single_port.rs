//! Single-port mode (`server.single_port = true`, off by default): the
//! admin API and metrics served on the gateway's listener, for platforms
//! that route one port to a container.
//!
//! Each router is mounted whole, so each keeps its own login, limits,
//! error shape and request ID: the admin API its bearer token (bootstrap
//! token or admin key), metrics their optional token, the gateway its
//! gateway keys. Nothing crosses: a gateway key never opens `/admin/v1` or
//! `/metrics`, and neither token opens the gateway, because each router
//! only ever checks its own credential. Paths are matched exactly as sent
//! (no normalisation), so anything else goes to the gateway and its 404.

use axum::{Router, body::Body};

/// The admin API's paths: everything under `/admin/`, so even an unknown
/// admin path gets the admin API's own 404.
const ADMIN_PATHS: &str = "/admin/{*rest}";
/// The one metrics path.
const METRICS_PATH: &str = "/metrics";

/// `gateway`, with `admin` (if any) under `/admin/` and `metrics` (if any)
/// at `/metrics`. Without one of them its paths stay the gateway's 404.
pub fn mount(gateway: Router, admin: Option<Router>, metrics: Option<Router>) -> Router {
    let router = Router::new();
    let router = match admin {
        Some(admin) => router.route_service(ADMIN_PATHS, admin.into_service::<Body>()),
        None => router,
    };
    let router = match metrics {
        Some(metrics) => router.route_service(METRICS_PATH, metrics.into_service::<Body>()),
        None => router,
    };
    router.fallback_service(gateway)
}
