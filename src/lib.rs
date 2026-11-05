//! Garmr: a lean LLM gateway with per-developer and per-team budgets.

pub mod admin;
pub mod admin_api;
pub mod auth;
pub mod budget;
pub mod cli;
pub mod config;
pub mod control;
pub mod error;
pub mod identity;
pub mod keygen;
pub mod logging;
pub mod metering;
pub mod model_name;
pub mod money;
pub mod period;
pub mod policy;
pub mod pricing;
pub mod provider;
pub mod proxy;
pub mod record;
pub mod request_id;
pub mod store;
pub mod toml_error;
pub mod usage;

use std::sync::Arc;

use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware::{from_fn, from_fn_with_state},
    routing::{get, post},
};

use crate::{
    budget::BudgetGate,
    identity::KeyStore,
    proxy::Upstream,
    record::{LogUsageSink, UsageSink},
};

/// Shared state handed to every request handler.
#[derive(Clone)]
pub struct AppState {
    /// Resolves gateway keys to identities.
    pub keys: Arc<dyn KeyStore>,
    /// The Anthropic API, with the operator's key.
    pub upstream: Arc<Upstream>,
    /// Receives one usage record per authenticated request.
    pub usage_sink: Arc<dyn UsageSink>,
    /// Admits (or refuses) each request before it is sent.
    pub budget: Arc<dyn BudgetGate>,
}

impl AppState {
    /// `budget` is required, so the gateway can't run without a budget gate
    /// by accident; `budget::AllowAll` admits everything, deliberately.
    pub fn new(
        keys: Arc<dyn KeyStore>,
        upstream: Arc<Upstream>,
        budget: Arc<dyn BudgetGate>,
    ) -> Self {
        Self {
            keys,
            upstream,
            usage_sink: Arc::new(LogUsageSink),
            budget,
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
        // Outermost, so every response (auth errors, 404, 405) carries an ID.
        .layer(from_fn(request_id::assign_request_id))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}
