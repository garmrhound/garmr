//! Where keys, budgets and spend live: Postgres (durable) or memory
//! (ephemeral). Ephemeral mode says so on every response, in
//! [`STORE_MODE_HEADER`], so a client or a proxy log shows spend that a
//! restart will lose. Durable mode sends no header.

use axum::{extract::Request, http::HeaderValue, middleware::Next, response::Response};

/// `x-garmr-store`, on every response in ephemeral mode.
pub const STORE_MODE_HEADER: &str = "x-garmr-store";

/// The store mode, as `main` chose it from the configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StoreMode {
    /// Keys, budgets and spend in memory, lost on restart.
    Ephemeral,
    /// Keys, budgets and spend in Postgres.
    #[default]
    Durable,
}

impl StoreMode {
    /// The stable name: the header's value and the metric's `mode` label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ephemeral => "ephemeral",
            Self::Durable => "durable",
        }
    }
}

/// Marks every response `x-garmr-store: ephemeral`, replacing any value an
/// upstream sent. Layered only in ephemeral mode.
pub async fn mark_ephemeral(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response.headers_mut().insert(
        STORE_MODE_HEADER,
        HeaderValue::from_static(StoreMode::Ephemeral.as_str()),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durable_is_the_default() {
        assert_eq!(StoreMode::default(), StoreMode::Durable);
    }
}
