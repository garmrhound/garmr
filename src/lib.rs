//! Garmr: a lean LLM gateway with per-developer and per-team budgets.

pub mod auth;
pub mod config;
pub mod error;
pub mod identity;

use std::sync::Arc;

use axum::{Router, routing::get};

use crate::identity::KeyStore;

/// Shared state handed to every request handler.
#[derive(Clone)]
pub struct AppState {
    /// Resolves gateway keys to identities.
    pub keys: Arc<dyn KeyStore>,
}

impl AppState {
    pub fn new(keys: Arc<dyn KeyStore>) -> Self {
        Self { keys }
    }
}

/// Builds the HTTP router. `main` and the integration tests both use this.
pub fn build_app(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .with_state(state)
}

async fn healthz() -> &'static str {
    "ok"
}
