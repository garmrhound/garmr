//! Garmr: a lean LLM gateway with per-developer and per-team budgets.

pub mod auth;
pub mod config;
pub mod error;
pub mod identity;
pub mod metering;
pub mod proxy;
pub mod usage;

use std::sync::Arc;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware::from_fn_with_state,
    routing::{get, post},
};

use crate::{
    identity::KeyStore,
    metering::{LogUsageSink, UsageSink},
    proxy::Upstream,
};

/// Shared state handed to every request handler.
#[derive(Clone)]
pub struct AppState {
    /// Resolves gateway keys to identities.
    pub keys: Arc<dyn KeyStore>,
    /// The Anthropic API, with the operator's key.
    pub upstream: Arc<Upstream>,
    /// Receives one usage report per proxied request.
    pub usage_sink: Arc<dyn UsageSink>,
}

impl AppState {
    pub fn new(keys: Arc<dyn KeyStore>, upstream: Arc<Upstream>) -> Self {
        Self {
            keys,
            upstream,
            usage_sink: Arc::new(LogUsageSink),
        }
    }

    /// Replaces the default log sink, e.g. with a recording sink in tests.
    #[must_use]
    pub fn with_usage_sink(self, usage_sink: Arc<dyn UsageSink>) -> Self {
        Self { usage_sink, ..self }
    }
}

/// Builds the HTTP router. `main` and the integration tests both use this.
pub fn build_app(state: AppState) -> Router {
    // Everything under `/v1` needs a gateway key; `/healthz` does not.
    let api = Router::new()
        .route("/v1/messages", post(proxy::messages))
        .layer(DefaultBodyLimit::max(proxy::MAX_REQUEST_BODY_BYTES))
        .route_layer(from_fn_with_state(state.clone(), auth::require_identity));

    Router::new()
        .route("/healthz", get(healthz))
        .merge(api)
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}
