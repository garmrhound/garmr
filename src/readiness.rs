//! Readiness: whether this gateway should be sent traffic. `/healthz` says
//! the process is alive; `/readyz` says it is ready: the key snapshot has
//! loaded and the gateway isn't draining for shutdown.
//!
//! A store outage doesn't make the gateway unready: admission then follows
//! `on_store_unavailable`, and taking every instance out of a load balancer
//! at once would refuse more than the policy does.

use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};

use axum::{extract::State, http::StatusCode};

use crate::AppState;

/// The three states, in the only order they move: starting, ready, draining.
const STARTING: u8 = 0;
const READY: u8 = 1;
const DRAINING: u8 = 2;

/// A shared readiness flag. Clones share one state; it only moves forward,
/// so a gateway that started draining never becomes ready again.
#[derive(Debug, Clone)]
pub struct Readiness(Arc<AtomicU8>);

impl Readiness {
    /// Not ready yet: `main` marks it ready once the snapshot has loaded
    /// and the listeners are bound.
    #[must_use]
    pub fn starting() -> Self {
        Self(Arc::new(AtomicU8::new(STARTING)))
    }

    /// Ready from the start: the default for a gateway built with its key
    /// store in hand (the tests', and `AppState::new`'s).
    #[must_use]
    pub fn ready() -> Self {
        Self(Arc::new(AtomicU8::new(READY)))
    }

    /// Starting becomes ready; draining stays draining.
    pub fn mark_ready(&self) {
        let _ = self
            .0
            .compare_exchange(STARTING, READY, Ordering::AcqRel, Ordering::Acquire);
    }

    /// Shutdown has begun: never ready again.
    pub fn mark_draining(&self) {
        self.0.store(DRAINING, Ordering::Release);
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.0.load(Ordering::Acquire) == READY
    }

    /// The word `/readyz` answers with.
    fn state(&self) -> &'static str {
        match self.0.load(Ordering::Acquire) {
            READY => "ready",
            DRAINING => "draining",
            _ => "starting",
        }
    }
}

impl Default for Readiness {
    fn default() -> Self {
        Self::ready()
    }
}

/// `GET /readyz`: 200 `ready`, else 503 `starting` or `draining`. No key
/// needed, like `/healthz`.
pub async fn readyz(State(state): State<AppState>) -> (StatusCode, &'static str) {
    let readiness = state.readiness();
    let status = if readiness.is_ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (status, readiness.state())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_moves_forward_only() {
        // Arrange
        let readiness = Readiness::starting();
        let shared = readiness.clone();

        // Act + Assert
        assert!(!readiness.is_ready());
        assert_eq!(readiness.state(), "starting");
        shared.mark_ready();
        assert!(readiness.is_ready());
        assert_eq!(readiness.state(), "ready");
        shared.mark_draining();
        readiness.mark_ready();
        assert!(!readiness.is_ready());
        assert_eq!(readiness.state(), "draining");
    }

    #[test]
    fn the_default_is_ready() {
        assert!(Readiness::default().is_ready());
    }
}
