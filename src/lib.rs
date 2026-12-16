//! Garmr: a lean LLM gateway with per-member and per-team budgets.

#![forbid(unsafe_code)]

pub mod accept;
pub mod admin;
pub mod admin_api;
pub mod alias;
pub mod auth;
pub mod banner;
pub mod body_deadline;
pub mod budget;
pub mod callout;
pub mod cli;
pub mod config;
pub mod control;
pub mod error;
pub mod framing;
pub mod identity;
pub mod keygen;
pub mod logging;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod metering;
pub mod metrics;
pub mod metrics_api;
pub mod model_name;
pub mod models;
pub mod money;
pub mod my_budget;
pub mod period;
pub mod policy;
pub mod pricing;
pub mod provider;
pub mod proxy;
pub mod rate_limit;
pub mod readiness;
pub mod record;
pub mod request_id;
pub mod shutdown;
pub mod single_port;
pub mod store;
pub mod store_mode;
pub mod toml_error;
pub mod usage;

use std::sync::Arc;

use tokio::sync::Semaphore;

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request},
    http::{HeaderValue, Method, Uri, header::X_CONTENT_TYPE_OPTIONS},
    middleware::{Next, from_fn, from_fn_with_state},
    response::Response,
    routing::{get, post},
};

use crate::{
    budget::BudgetGate,
    error::{ErrorShape, GatewayError},
    identity::KeyStore,
    logging::LogThrottle,
    metrics::Metrics,
    provider::{Providers, ProvidersError, Upstream},
    readiness::Readiness,
    record::{LogUsageSink, UsageSink},
    store_mode::StoreMode,
};

/// Shared state handed to every request handler.
#[derive(Clone)]
pub struct AppState {
    /// Resolves gateway keys to identities.
    pub keys: Arc<dyn KeyStore>,
    /// Every provider, with the operator's keys. `/v1/messages` goes to
    /// `anthropic`; `/v1/chat/completions` routes by model.
    pub providers: Arc<Providers>,
    /// Receives one usage record per authenticated request.
    pub usage_sink: Arc<dyn UsageSink>,
    /// Admits (or refuses) each request before it is sent.
    pub budget: Arc<dyn BudgetGate>,
    /// Bounds the "my budget" endpoint ([`my_budget::MAX_CONCURRENT_BUDGET_READS`]).
    budget_reads: Arc<Semaphore>,
    /// Counts admissions; `main` shares it with the metrics listener.
    pub metrics: Arc<Metrics>,
    /// Bounds the large bodies parsed or rewritten at once, both routes
    /// ([`proxy::MAX_CONCURRENT_LARGE_BODIES`]).
    large_bodies: proxy::LargeBodies,
    /// What `/readyz` answers; ready unless `main` says otherwise.
    readiness: Readiness,
    /// Ephemeral mode marks every response ([`store_mode::STORE_MODE_HEADER`]).
    store_mode: StoreMode,
    /// How long the gateway's routes give a request's body
    /// ([`body_deadline`]).
    body_deadline: std::time::Duration,
    /// The `policy` callouts (5c), called after prepare and before the
    /// budget gate; none by default, and then the slot does nothing.
    callouts: Arc<callout::policy::PolicyCallouts>,
    /// Per-instance sliding-window rate limiter (milestone 5b slice 1).
    pub(crate) rate_limiter: Arc<rate_limit::RateLimiter>,
    /// Control-plane cache providing live org rules (rate limits) to the kernel.
    pub(crate) rules_cache: Option<Arc<control::ControlCache>>,
    /// Declared remote MCP servers, indexed by slug (milestone 17).
    #[cfg(feature = "mcp")]
    pub(crate) mcp_servers: Arc<mcp::McpServers>,
    /// Control-plane cache providing active MCP allowlist grants.
    #[cfg(feature = "mcp")]
    pub(crate) mcp_grants: Option<Arc<control::ControlCache>>,
    /// Outbox for `Completed::tool_call` events (metrics, log, decisions).
    #[cfg(feature = "mcp")]
    pub(crate) mcp_outbox: Arc<record::outbox::Outbox>,
}

impl AppState {
    /// Anthropic at `upstream`, the only provider.
    ///
    /// `budget` is required, so the gateway can't run without a budget gate
    /// by accident; `budget::AllowAll` admits everything, deliberately.
    ///
    /// # Errors
    /// `upstream` isn't in the Anthropic Messages format.
    pub fn new(
        keys: Arc<dyn KeyStore>,
        upstream: Upstream,
        budget: Arc<dyn BudgetGate>,
    ) -> Result<Self, ProvidersError> {
        let providers = Providers::anthropic_only(upstream)?;
        Ok(Self::from_providers(keys, Arc::new(providers), budget))
    }

    /// Every configured provider, as `main` builds them.
    pub fn from_providers(
        keys: Arc<dyn KeyStore>,
        providers: Arc<Providers>,
        budget: Arc<dyn BudgetGate>,
    ) -> Self {
        Self {
            keys,
            providers,
            usage_sink: Arc::new(LogUsageSink),
            budget,
            budget_reads: Arc::new(Semaphore::new(my_budget::MAX_CONCURRENT_BUDGET_READS)),
            metrics: Arc::new(Metrics::new(false)),
            large_bodies: proxy::LargeBodies::default(),
            readiness: Readiness::default(),
            body_deadline: accept::BODY_DEADLINE,
            rate_limiter: rate_limit::RateLimiter::new(),
            rules_cache: None,
            store_mode: StoreMode::default(),
            #[cfg(feature = "mcp")]
            mcp_servers: Arc::new(mcp::McpServers::default()),
            #[cfg(feature = "mcp")]
            mcp_grants: None,
            #[cfg(feature = "mcp")]
            mcp_outbox: Arc::new(record::outbox::Outbox::new(vec![Arc::new(LogUsageSink)])),
            callouts: Arc::default(),
        }
    }

    /// Calls `callouts` for every proxied and estimated request, after
    /// prepare and before the budget gate (5c).
    #[must_use]
    pub fn with_callouts(self, callouts: callout::policy::PolicyCallouts) -> Self {
        Self {
            callouts: Arc::new(callouts),
            ..self
        }
    }

    /// Allows `permits` large bodies to be parsed or rewritten at once.
    #[must_use]
    pub fn with_large_bodies(self, permits: usize) -> Self {
        Self {
            large_bodies: proxy::LargeBodies::new(permits),
            ..self
        }
    }

    /// Allows `reads` "my budget" reads at once (see [`my_budget::budget_reads_for`]).
    #[must_use]
    pub fn with_budget_reads(self, reads: usize) -> Self {
        Self {
            budget_reads: Arc::new(Semaphore::new(reads.max(1))),
            ..self
        }
    }

    /// Counts into `metrics`, the instance the metrics listener serves.
    #[must_use]
    pub fn with_metrics(self, metrics: Arc<Metrics>) -> Self {
        Self { metrics, ..self }
    }

    /// Answers `/readyz` from `readiness`, which `main` marks ready once
    /// the snapshot has loaded and draining at shutdown.
    #[must_use]
    pub fn with_readiness(self, readiness: Readiness) -> Self {
        Self { readiness, ..self }
    }

    /// The gateway's whole-body deadline (`server.body_deadline_ms`);
    /// [`accept::BODY_DEADLINE`] unless set.
    #[must_use]
    pub fn with_body_deadline(self, body_deadline: std::time::Duration) -> Self {
        Self {
            body_deadline,
            ..self
        }
    }

    /// Attaches the control-plane cache so the request kernel can read live
    /// rate-limit rules from the snapshot (milestone 5b slice 1).
    #[must_use]
    pub fn with_rules_cache(self, cache: Arc<control::ControlCache>) -> Self {
        Self {
            rules_cache: Some(cache),
            ..self
        }
    }

    /// Replaces the rate limiter (tests inspecting or sharing one).
    #[must_use]
    pub fn with_rate_limiter(self, rate_limiter: Arc<rate_limit::RateLimiter>) -> Self {
        Self {
            rate_limiter,
            ..self
        }
    }

    /// Sets the store mode (durable by default).
    #[must_use]
    pub fn with_store_mode(self, store_mode: StoreMode) -> Self {
        Self { store_mode, ..self }
    }

    /// The readiness flag `/readyz` reads.
    #[must_use]
    pub fn readiness(&self) -> &Readiness {
        &self.readiness
    }

    /// Replaces the default log sink, e.g. with a recording sink in tests.
    #[must_use]
    pub fn with_usage_sink(self, usage_sink: Arc<dyn UsageSink>) -> Self {
        Self { usage_sink, ..self }
    }

    /// Attaches the declared remote MCP servers (milestone 17).
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn with_mcp_servers(self, mcp_servers: Arc<mcp::McpServers>) -> Self {
        Self {
            mcp_servers,
            ..self
        }
    }

    /// Attaches the control cache supplying active MCP allowlist grants.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn with_mcp_grants(self, mcp_grants: Arc<control::ControlCache>) -> Self {
        Self {
            mcp_grants: Some(mcp_grants),
            ..self
        }
    }

    /// Attaches the outbox receiving `Completed::tool_call` events.
    ///
    /// [`AppState::new`] and [`AppState::from_providers`] default to a log-only
    /// MCP outbox, so tests that replace the LLM sink with
    /// [`Self::with_usage_sink`] must also call `with_mcp_outbox` to observe
    /// MCP tool calls.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn with_mcp_outbox(self, mcp_outbox: Arc<record::outbox::Outbox>) -> Self {
        Self { mcp_outbox, ..self }
    }

    /// Replaces the large-body semaphore with an already-exhausted pool (0 permits).
    #[cfg(feature = "mcp")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_exhausted_large_bodies(self) -> Self {
        Self {
            large_bodies: proxy::LargeBodies::zero_for_test(),
            ..self
        }
    }
}

/// Builds the HTTP router. `main` and the integration tests both use this.
pub fn build_app(state: AppState) -> Router {
    // Everything under `/v1` and `/garmr/v1` needs a gateway key; `/healthz` and
    // `/readyz` do not. Each route's errors, authentication's included, are in its
    // clients' shape: OpenAI's on `/v1/chat/completions`, either on
    // `/v1/models` (by `anthropic-version`), else Anthropic's.
    let anthropic_shaped = Router::new()
        .route("/v1/messages", post(proxy::messages))
        .route("/garmr/v1/budget", get(my_budget::my_budget))
        .route(
            "/garmr/v1/estimate/messages",
            post(proxy::estimate_messages),
        )
        .route_layer(from_fn_with_state(state.clone(), auth::require_identity))
        // Added last, so it runs first: framing is checked before the key.
        .route_layer(from_fn_with_state(
            framing::Shape::Fixed(ErrorShape::Anthropic),
            framing::check,
        ));
    let openai_shaped = Router::new()
        .route("/v1/chat/completions", post(proxy::chat_completions))
        .route(
            "/garmr/v1/estimate/chat/completions",
            post(proxy::estimate_chat_completions),
        )
        .route_layer(from_fn_with_state(
            state.clone(),
            auth::require_identity_openai,
        ))
        .route_layer(from_fn_with_state(
            framing::Shape::Fixed(ErrorShape::OpenAi),
            framing::check,
        ));
    // Both kinds of client list models: the shape follows the request.
    let either_shaped = Router::new()
        .route("/v1/models", get(models::list_models))
        .route_layer(from_fn_with_state(
            state.clone(),
            auth::require_identity_by_client,
        ))
        .route_layer(from_fn_with_state(framing::Shape::ByClient, framing::check));
    let api = anthropic_shaped.merge(openai_shaped).merge(either_shaped);
    #[cfg(feature = "mcp")]
    let api = api.route("/mcp/{slug}", axum::routing::any(mcp::endpoint::handle));
    let api = api
        .layer(DefaultBodyLimit::max(proxy::MAX_REQUEST_BODY_BYTES))
        // Outermost on the API, so the clock starts as the headers arrive,
        // before authentication.
        .layer(from_fn_with_state(
            state.body_deadline,
            body_deadline::enforce,
        ));

    let store_mode = state.store_mode;
    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readiness::readyz))
        .merge(api)
        .fallback(no_such_route)
        // Outermost, so every response (auth errors, 404, 405) carries an ID.
        .layer(from_fn(request_id::assign_request_id))
        .with_state(state);
    with_store_mode_header(app, store_mode).layer(from_fn(add_nosniff))
}

/// Sets `X-Content-Type-Options: nosniff` if absent, so every gateway response
/// carries it once (including errors, health checks, and `/mcp/{slug}`).
async fn add_nosniff(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .entry(X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    response
}

/// In ephemeral mode, every response (refusals and 404s too) says so.
fn with_store_mode_header(app: Router, store_mode: StoreMode) -> Router {
    match store_mode {
        StoreMode::Ephemeral => app.layer(from_fn(store_mode::mark_ephemeral)),
        StoreMode::Durable => app,
    }
}

async fn healthz() -> &'static str {
    "ok"
}

/// At most one "no such route" line per second, so a scan can't flood the
/// log.
static NO_SUCH_ROUTE_LOG: LogThrottle = LogThrottle::new();
/// The most of a path logged.
const LOGGED_PATH_BYTES: usize = 128;
/// A path segment longer than this is logged as `<redacted>`: real routes
/// have short segments, and a long one may be a key or a token.
const LOGGED_SEGMENT_BYTES: usize = 32;

/// Any other path: an Anthropic-style 404, logged so an operator can see
/// what clients ask for (a client needing an endpoint Garmr doesn't serve
/// yet). The method and path only: a query can carry secrets, so it is
/// never logged. Not authenticated: it serves nothing.
async fn no_such_route(method: Method, uri: Uri) -> GatewayError {
    if let Some(suppressed) = NO_SUCH_ROUTE_LOG.allow() {
        tracing::info!(
            %method,
            path = loggable_path(uri.path()).as_str(),
            suppressed,
            "no such route"
        );
    }
    GatewayError::NotFound
}

/// `path` as logged: any segment that looks like a key (`sk-…`, as a
/// client that put its key in the URL would send) or is longer than
/// [`LOGGED_SEGMENT_BYTES`] (unless it is a 36-byte hyphenated UUID) is
/// `<redacted>`, then the whole is cut to [`LOGGED_PATH_BYTES`] at a
/// character boundary.
pub(crate) fn loggable_path(path: &str) -> String {
    let redacted = path
        .split('/')
        .map(|segment| {
            if segment.starts_with("sk-")
                || (segment.len() > LOGGED_SEGMENT_BYTES && !is_hyphenated_uuid(segment))
            {
                "<redacted>"
            } else {
                segment
            }
        })
        .collect::<Vec<_>>()
        .join("/");
    let end = (0..=LOGGED_PATH_BYTES.min(redacted.len()))
        .rev()
        .find(|&i| redacted.is_char_boundary(i))
        .unwrap_or(0);
    redacted[..end].to_owned()
}

fn is_hyphenated_uuid(segment: &str) -> bool {
    segment.len() == 36 && uuid::Uuid::parse_str(segment).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_shaped_or_long_path_segment_is_never_logged() {
        // Arrange: a client that put its key in the URL.
        let with_key = "/sk-ant-api03-abcdef/v1/messages";
        let short_key = "/admin/v1/keys/sk-short/revoke";
        let long = format!("/v1/{}/x", "b".repeat(40));
        let thirty_three = format!("/v1/{}/x", "c".repeat(33));

        // Act + Assert
        assert_eq!(loggable_path(with_key), "/<redacted>/v1/messages");
        assert_eq!(loggable_path(short_key), "/admin/v1/keys/<redacted>/revoke");
        assert_eq!(loggable_path(&long), "/v1/<redacted>/x");
        assert_eq!(loggable_path(&thirty_three), "/v1/<redacted>/x");
        assert_eq!(loggable_path("/v1/models"), "/v1/models");
    }

    #[test]
    fn a_hyphenated_uuid_path_segment_is_preserved() {
        // Arrange: admin routes carry 36-byte hyphenated UUIDs; a 36-byte
        // non-UUID segment is still redacted.
        let uuid = "550e8400-e29b-41d4-a716-446655440000";
        let with_uuid = format!("/admin/v1/memberships/{uuid}/keys");
        let non_uuid_36 = format!("/admin/v1/memberships/{}/keys", "a".repeat(36));

        // Act + Assert
        assert_eq!(loggable_path(&with_uuid), with_uuid);
        assert_eq!(
            loggable_path(&non_uuid_36),
            "/admin/v1/memberships/<redacted>/keys"
        );
    }

    #[test]
    fn a_logged_path_is_cut_at_128_bytes_on_a_character_boundary() {
        // Arrange
        let long = "/abcdefgh".repeat(25);
        let multibyte = "/éééééééééé".repeat(10);

        // Act + Assert
        assert_eq!(loggable_path("/v1/models"), "/v1/models");
        assert_eq!(loggable_path(&long).len(), LOGGED_PATH_BYTES);
        let cut = loggable_path(&multibyte);
        assert!(cut.len() <= LOGGED_PATH_BYTES && cut.len() >= LOGGED_PATH_BYTES - 1);
        assert!(multibyte.starts_with(cut.as_str()));
    }
}
