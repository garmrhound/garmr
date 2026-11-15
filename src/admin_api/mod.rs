//! The admin HTTP API (`/admin/v1`), on its own listener (or, with
//! `server.single_port`, mounted whole on the gateway's: `single_port`). Every change goes
//! through the admin service (`admin`), so it is validated by the schema
//! and audited, with the caller as actor (see `Actor`) and the request's
//! ID.
//!
//! - **Login:** the bootstrap admin token or an admin key, as a bearer
//!   token (`auth`). An admin key may do everything the bootstrap token
//!   may, except issue admin keys (403). Gateway keys never work here, and
//!   admin routes don't exist on the gateway port unless single-port mode
//!   mounts this router there.
//! - **Bodies:** JSON, at most 64 KiB, unknown fields refused.
//! - **Errors:** one shape with a stable `type` (`error`); database text is
//!   never echoed.
//! - **Lists:** `{"data": [...], "next_after": <cursor or null>}`, paged
//!   with `after` and `limit` (1 to 500, default 100).
//! - **Paths:** an id or a name (`admin::lookup`): an org, team or developer
//!   slug, a key label, an admin key name; a membership by id only.
//! - **Money out:** every `*_micros` field has a decimal `*_usd` twin
//!   (`money`).
//!
//! Every route is in `docs/admin-api.openapi.yaml`; a test keeps the two in
//! step through [`routes`].

mod admin_keys;
mod auth;
mod catalog;
mod directory;
mod error;
mod extract;
mod keys;
mod limits;
mod money;
mod reads;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{DefaultBodyLimit, Request, State},
    http::Method,
    middleware::{Next, from_fn, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{MethodRouter, delete, get, patch, post},
};
use sqlx::{PgPool, Postgres, pool::PoolConnection};
use tokio::sync::Semaphore;

pub use auth::{ADMIN_ACTOR, ADMIN_KEY_ACTOR_PREFIX, AdminToken};
pub use error::ApiError;

use crate::{
    admin::ChangeContext,
    config::Secret,
    control::ControlCache,
    pricing::Catalogs,
    request_id::{RequestId, assign_request_id},
};

/// Where every admin route lives.
pub const ADMIN_PREFIX: &str = "/admin/v1";
/// Largest admin request body.
pub const MAX_ADMIN_BODY_BYTES: usize = 64 * 1024;
/// Longest an admin request may take, body included; then 503.
pub const ADMIN_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Admin requests handled at once; more get 503 `busy` straight away.
pub const MAX_CONCURRENT_ADMIN_REQUESTS: usize = 8;

/// What admin handlers share.
#[derive(Clone)]
pub struct AdminState {
    /// The admin API's own pool (`PgStore::admin_pool`), not the gateway's.
    pool: PgPool,
    token: Arc<AdminToken>,
    in_flight: Arc<Semaphore>,
    /// The gateway's snapshot, for the policies in effect.
    cache: Arc<ControlCache>,
    /// Every configured provider's base prices, by slug: the catalog view,
    /// and the provider (and its format) a price override names.
    catalogs: Arc<Catalogs>,
}

impl AdminState {
    /// `catalogs` holds every configured provider's prices
    /// (`Providers::catalogs`).
    #[must_use]
    pub fn new(
        pool: PgPool,
        token: &Secret,
        cache: Arc<ControlCache>,
        catalogs: impl Into<Catalogs>,
    ) -> Self {
        Self {
            pool,
            token: Arc::new(AdminToken::new(token)),
            in_flight: Arc::new(Semaphore::new(MAX_CONCURRENT_ADMIN_REQUESTS)),
            cache,
            catalogs: Arc::new(catalogs.into()),
        }
    }

    async fn conn(&self) -> Result<PoolConnection<Postgres>, ApiError> {
        Ok(self.pool.acquire().await?)
    }
}

/// Who is calling. The login middleware sets it on every request it lets
/// in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Actor {
    /// The bootstrap admin token. Audited as [`ADMIN_ACTOR`].
    Bootstrap,
    /// An admin key. Audited as `admin-key:<name>`.
    AdminKey { name: String },
}

impl Actor {
    /// The name the audit log records.
    fn audit_name(&self) -> String {
        match self {
            Self::Bootstrap => ADMIN_ACTOR.to_owned(),
            Self::AdminKey { name } => format!("{ADMIN_KEY_ACTOR_PREFIX}{name}"),
        }
    }
}

/// Who made a change: the caller, and this request's ID.
fn change(actor: &Actor, request_id: &RequestId) -> ChangeContext {
    ChangeContext::new(actor.audit_name(), Some(request_id))
}

/// Every admin route: method, path under [`ADMIN_PREFIX`], handler.
fn table() -> Vec<(Method, &'static str, MethodRouter<AdminState>)> {
    vec![
        (Method::GET, "/orgs", get(directory::list_orgs)),
        (Method::POST, "/orgs", post(directory::create_org)),
        (Method::PATCH, "/orgs/{id}", patch(directory::update_org)),
        (Method::GET, "/orgs/{id}/teams", get(directory::list_teams)),
        (
            Method::POST,
            "/orgs/{id}/teams",
            post(directory::create_team),
        ),
        (Method::PATCH, "/teams/{id}", patch(directory::update_team)),
        (
            Method::GET,
            "/orgs/{id}/developers",
            get(directory::list_developers),
        ),
        (
            Method::POST,
            "/orgs/{id}/developers",
            post(directory::create_developer),
        ),
        (
            Method::PATCH,
            "/developers/{id}",
            patch(directory::update_developer),
        ),
        (
            Method::GET,
            "/teams/{id}/memberships",
            get(directory::list_memberships),
        ),
        (
            Method::POST,
            "/teams/{id}/memberships",
            post(directory::add_membership),
        ),
        (
            Method::DELETE,
            "/memberships/{id}",
            delete(directory::remove_membership),
        ),
        (Method::GET, "/memberships/{id}/keys", get(keys::list_keys)),
        (
            Method::POST,
            "/memberships/{id}/keys",
            post(keys::create_key),
        ),
        (Method::PATCH, "/keys/{id}", patch(keys::update_key)),
        (Method::POST, "/keys/{id}/revoke", post(keys::revoke_key)),
        (Method::GET, "/orgs/{id}/budgets", get(limits::list_budgets)),
        (
            Method::POST,
            "/orgs/{id}/budgets",
            post(limits::create_budget),
        ),
        (
            Method::POST,
            "/orgs/{id}/budgets/disable",
            post(limits::disable_budget),
        ),
        (
            Method::GET,
            "/orgs/{id}/policies",
            get(limits::list_policies),
        ),
        (
            Method::POST,
            "/orgs/{id}/policies",
            post(limits::set_policy),
        ),
        (Method::GET, "/orgs/{id}/policy", get(reads::org_policy)),
        (Method::GET, "/teams/{id}/policy", get(reads::team_policy)),
        (
            Method::GET,
            "/orgs/{id}/price-overrides",
            get(limits::list_price_overrides),
        ),
        (
            Method::POST,
            "/orgs/{id}/price-overrides",
            post(limits::create_price_override),
        ),
        (Method::GET, "/orgs/{id}/spend", get(reads::org_spend)),
        (Method::GET, "/catalog", get(catalog::catalog)),
        (Method::GET, "/audit", get(reads::audit)),
        (Method::GET, "/admin-keys", get(admin_keys::list_admin_keys)),
        (
            Method::POST,
            "/admin-keys",
            post(admin_keys::create_admin_key),
        ),
        (
            Method::POST,
            "/admin-keys/{id}/revoke",
            post(admin_keys::revoke_admin_key),
        ),
    ]
}

/// Every admin route as (method, full path), for checking the OpenAPI spec.
#[must_use]
pub fn routes() -> Vec<(Method, String)> {
    table()
        .into_iter()
        .map(|(method, path, _)| (method, format!("{ADMIN_PREFIX}{path}")))
        .collect()
}

/// Builds the admin router. `main` serves it on `[admin] listen_addr`, or
/// mounts it on the gateway's listener in single-port mode.
pub fn build_admin_app(state: AdminState) -> Router {
    let token = from_fn_with_state(state.clone(), auth::require_admin);
    let api = table()
        .into_iter()
        .fold(Router::new(), |router, (_, path, handler)| {
            router.route(path, handler)
        })
        .method_not_allowed_fallback(|| async { ApiError::method_not_allowed() })
        // Only matched routes need the token, so an unknown path is a 404.
        .route_layer(token)
        .layer(DefaultBodyLimit::max(MAX_ADMIN_BODY_BYTES));
    Router::new()
        .nest(ADMIN_PREFIX, api)
        .fallback(|| async { ApiError::no_route() })
        // Every request, authenticated or not, is bounded in number and time.
        .layer(from_fn_with_state(Arc::clone(&state.in_flight), bounded))
        // Outermost, so every response carries an ID.
        .layer(from_fn(assign_request_id))
        .with_state(state)
}

/// At most [`MAX_CONCURRENT_ADMIN_REQUESTS`] at once, each within
/// [`ADMIN_REQUEST_TIMEOUT`] (reading the body included), so no admin client
/// can hold the API, or its database connections, indefinitely.
async fn bounded(
    State(in_flight): State<Arc<Semaphore>>,
    request: Request,
    next: Next,
) -> Response {
    let Ok(_permit) = in_flight.try_acquire() else {
        return ApiError::busy().into_response();
    };
    match tokio::time::timeout(ADMIN_REQUEST_TIMEOUT, next.run(request)).await {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(timeout = ?ADMIN_REQUEST_TIMEOUT, "admin request timed out");
            ApiError::timed_out().into_response()
        }
    }
}
