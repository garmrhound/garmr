//! AI gateway: a lean LLM proxy with per-developer and per-team budgets.

pub mod config;
pub mod error;

use axum::{Router, routing::get};

/// Shared state handed to every request handler.
#[derive(Clone, Default)]
pub struct AppState {}

/// Builds the HTTP router. `main` and the integration tests both use this.
pub fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}
