//! The admin HTTP API (`/admin/v1`), on its own listener (or, with
//! `server.single_port`, mounted whole on the gateway's: `single_port`). Every change goes
//! through the admin service (`admin`), so it is validated by the schema
//! and audited, naming the caller (see `AdminCaller`) and the request's ID.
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
//! - **Paths:** an id or a name (`admin::lookup`): an org, team or member
//!   slug, a key label, an admin key name; a membership by id only. The old
//!   `/developers` paths are aliases of the `/members` ones until Garmr 1.0
//!   (`deprecated`).
//! - **Names out:** responses and the audit log use the public vocabulary
//!   (`views`); the stored rows keep the schema's.
//! - **Money out:** every `*_micros` field has a decimal `*_usd` twin
//!   (`money`).
//!
//! Every route is in `docs/admin-api.openapi.yaml`; a test keeps the two in
//! step through [`routes`].

mod admin_keys;
mod auth;
mod catalog;
mod deprecated;
mod directory;
mod error;
mod extract;
mod keys;
mod limits;
#[cfg(feature = "mcp")]
mod mcp;
mod money;
mod reads;
mod requests;
mod views;

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{
        HeaderValue, Method, StatusCode,
        header::{CACHE_CONTROL, X_CONTENT_TYPE_OPTIONS},
    },
    middleware::{Next, from_fn, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::{MethodRouter, delete, get, patch, post},
};
use sqlx::{PgPool, Postgres, pool::PoolConnection};
use tokio::sync::Semaphore;

pub use auth::{ADMIN_CALLER, ADMIN_KEY_CALLER_PREFIX, AdminToken};
pub use error::ApiError;

#[cfg(feature = "mcp")]
use crate::mcp::McpServers;
use crate::{
    admin::ChangeContext,
    alias::{MEMBER_PATH, ORG_MEMBERS_PATH, Rename},
    config::Secret,
    control::ControlCache,
    framing,
    pricing::Catalogs,
    request_id::{RequestId, assign_request_id},
};
use deprecated::alias_route;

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
    /// Declared MCP servers, for `GET /admin/v1/mcp/servers`.
    #[cfg(feature = "mcp")]
    mcp_servers: Arc<McpServers>,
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
            #[cfg(feature = "mcp")]
            mcp_servers: Arc::new(McpServers::default()),
        }
    }

    /// Attaches the declared MCP servers for `GET /admin/v1/mcp/servers`.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn with_mcp_servers(mut self, servers: impl Into<Arc<McpServers>>) -> Self {
        self.mcp_servers = servers.into();
        self
    }

    async fn conn(&self) -> Result<PoolConnection<Postgres>, ApiError> {
        Ok(self.pool.acquire().await?)
    }
}

/// Who is calling the admin API (not a gateway request's actor type,
/// milestone 6a). The login middleware sets it on every request it lets in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdminCaller {
    /// The bootstrap admin token. Audited as [`ADMIN_CALLER`].
    Bootstrap,
    /// An admin key. Audited as `admin-key:<name>`.
    AdminKey { name: String },
}

impl AdminCaller {
    /// The name the audit log records.
    fn audit_name(&self) -> String {
        match self {
            Self::Bootstrap => ADMIN_CALLER.to_owned(),
            Self::AdminKey { name } => format!("{ADMIN_KEY_CALLER_PREFIX}{name}"),
        }
    }
}

/// Who made a change: the caller, and this request's ID.
fn change(caller: &AdminCaller, request_id: &RequestId) -> ChangeContext {
    ChangeContext::new(caller.audit_name(), Some(request_id))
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
            "/orgs/{id}/members",
            get(directory::list_developers),
        ),
        (
            Method::POST,
            "/orgs/{id}/members",
            post(directory::create_developer),
        ),
        (
            Method::PATCH,
            "/members/{id}",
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
        (
            Method::GET,
            "/orgs/{id}/rate-limits",
            get(limits::list_rate_limits),
        ),
        (
            Method::POST,
            "/orgs/{id}/rate-limits",
            post(limits::create_rate_limit),
        ),
        (
            Method::POST,
            "/orgs/{id}/rate-limits/disable",
            post(limits::disable_rate_limit),
        ),
        (Method::GET, "/orgs/{id}/spend", get(reads::org_spend)),
        (Method::GET, "/catalog", get(catalog::catalog)),
        (Method::GET, "/audit", get(reads::audit)),
        (
            Method::GET,
            "/requests/{id}",
            get(requests::request_decisions),
        ),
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
        #[cfg(feature = "mcp")]
        (Method::GET, "/mcp/servers", get(mcp::list_servers)),
        #[cfg(feature = "mcp")]
        (Method::GET, "/mcp/grants", get(mcp::list_grants)),
        #[cfg(feature = "mcp")]
        (Method::POST, "/mcp/grants", post(mcp::create_grant)),
        #[cfg(feature = "mcp")]
        (
            Method::DELETE,
            "/mcp/grants/{id}",
            delete(mcp::revoke_grant),
        ),
    ]
}

/// The renamed routes' old paths, served until Garmr 1.0: method, path under
/// [`ADMIN_PREFIX`], the same handler as the new route, and the rename (whose
/// `old` is the full path). Each is wrapped by `deprecated::alias_route`.
fn aliases() -> Vec<(Method, &'static str, MethodRouter<AdminState>, Rename)> {
    vec![
        (
            Method::GET,
            "/orgs/{id}/developers",
            get(directory::list_developers),
            ORG_MEMBERS_PATH,
        ),
        (
            Method::POST,
            "/orgs/{id}/developers",
            post(directory::create_developer),
            ORG_MEMBERS_PATH,
        ),
        (
            Method::PATCH,
            "/developers/{id}",
            patch(directory::update_developer),
            MEMBER_PATH,
        ),
    ]
}

fn full_path(path: &str) -> String {
    format!("{ADMIN_PREFIX}{path}")
}

/// Every admin route as (method, full path), old paths included, for
/// checking the OpenAPI spec.
#[must_use]
pub fn routes() -> Vec<(Method, String)> {
    let canonical = table()
        .into_iter()
        .map(|(method, path, _)| (method, full_path(path)));
    canonical.chain(deprecated_routes()).collect()
}

/// The routes that are only aliases of another, as (method, full path): the
/// spec marks exactly these deprecated.
#[must_use]
pub fn deprecated_routes() -> Vec<(Method, String)> {
    aliases()
        .into_iter()
        .map(|(method, path, _, _)| (method, full_path(path)))
        .collect()
}

/// Builds the admin router. `main` serves it on `[admin] listen_addr`, or
/// mounts it on the gateway's listener in single-port mode.
pub fn build_admin_app(state: AdminState) -> Router {
    let token = from_fn_with_state(state.clone(), auth::require_admin);
    let canonical = table()
        .into_iter()
        .fold(Router::new(), |router, (_, path, handler)| {
            router.route(path, handler)
        });
    let api = aliases()
        .into_iter()
        .fold(canonical, |router, (_, path, handler, rename)| {
            router.route(path, alias_route(handler, rename))
        })
        .method_not_allowed_fallback(|| async { ApiError::method_not_allowed() })
        // A declared body over 64 KiB is refused from its headers before the
        // handler reads any body bytes.
        .route_layer(from_fn(check_body_length))
        // Only matched routes need the token, so an unknown path is a 404;
        // runs before framing so unauthenticated requests still get 401.
        .route_layer(token)
        .layer(DefaultBodyLimit::max(MAX_ADMIN_BODY_BYTES));
    Router::new()
        .nest(ADMIN_PREFIX, api)
        .fallback(|| async { ApiError::no_route() })
        // Every request is bounded in time, and every one that could log in
        // in number.
        .layer(from_fn_with_state(state.clone(), bounded))
        // Outermost, so every response carries an ID and security headers.
        .layer(from_fn(assign_request_id))
        .layer(from_fn(add_security_headers))
        .with_state(state)
}

/// Sets `X-Content-Type-Options: nosniff` and `Cache-Control: no-store` if
/// absent, so every admin response (2xx, 4xx, 5xx) carries each once.
async fn add_security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers
        .entry(X_CONTENT_TYPE_OPTIONS)
        .or_insert_with(|| HeaderValue::from_static("nosniff"));
    headers
        .entry(CACHE_CONTROL)
        .or_insert_with(|| HeaderValue::from_static("no-store"));
    response
}

/// A declared body over [`MAX_ADMIN_BODY_BYTES`] is a 413 before it is read.
async fn check_body_length(request: Request, next: Next) -> Response {
    if framing::declares_body_over(request.headers(), MAX_ADMIN_BODY_BYTES) {
        tracing::debug!("refused an admin request from its framing headers");
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(serde_json::json!({
                "error": {
                    "type": "request_too_large",
                    "message": "the request body is over 64 KiB",
                }
            })),
        )
            .into_response();
    }
    next.run(request).await
}

/// At most [`MAX_CONCURRENT_ADMIN_REQUESTS`] at once, each within
/// [`ADMIN_REQUEST_TIMEOUT`] (reading the body included), so no admin client
/// can hold the API, or its database connections, indefinitely. A request
/// that can't log in ([`auth::may_log_in`]: no bearer token, or one that is
/// neither the bootstrap token nor shaped like an admin key) takes no slot:
/// it is refused before its body is read or the database asked, so a flood
/// of them can't turn away a caller who can log in.
async fn bounded(State(state): State<AdminState>, request: Request, next: Next) -> Response {
    let _permit = if auth::may_log_in(&state, &request) {
        let Ok(permit) = state.in_flight.try_acquire() else {
            return ApiError::busy().into_response();
        };
        Some(permit)
    } else {
        None
    };
    match tokio::time::timeout(ADMIN_REQUEST_TIMEOUT, next.run(request)).await {
        Ok(response) => response,
        Err(_) => {
            tracing::warn!(timeout = ?ADMIN_REQUEST_TIMEOUT, "admin request timed out");
            ApiError::timed_out().into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn full_paths(routes: Vec<(Method, String)>) -> BTreeSet<(String, String)> {
        routes
            .into_iter()
            .map(|(method, path)| (method.to_string(), path))
            .collect()
    }

    #[test]
    fn every_route_is_listed_once() {
        // Act
        let routes = routes();

        // Assert
        assert_eq!(full_paths(routes.clone()).len(), routes.len());
    }

    #[test]
    fn the_old_member_paths_are_aliases_of_the_member_routes() {
        // Act
        let deprecated = deprecated_routes();

        // Assert
        let mut paths: Vec<_> = deprecated
            .iter()
            .map(|(method, path)| format!("{method} {path}"))
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                "GET /admin/v1/orgs/{id}/developers",
                "PATCH /admin/v1/developers/{id}",
                "POST /admin/v1/orgs/{id}/developers",
            ]
        );
    }

    #[test]
    fn each_alias_is_its_rename_s_old_path_beside_a_canonical_route() {
        // Arrange
        let canonical = full_paths(
            table()
                .into_iter()
                .map(|(method, path, _)| (method, format!("{ADMIN_PREFIX}{path}")))
                .collect(),
        );

        for (method, path, _, rename) in aliases() {
            // Assert
            assert_eq!(format!("{ADMIN_PREFIX}{path}"), rename.old);
            assert!(
                canonical.contains(&(method.to_string(), rename.new.to_owned())),
                "{method} {}",
                rename.new
            );
            assert!(!canonical.contains(&(method.to_string(), rename.old.to_owned())));
        }
    }

    #[test]
    fn the_canonical_routes_use_the_new_names_only() {
        // Act
        let canonical = table();

        // Assert
        assert!(
            canonical
                .iter()
                .all(|(_, path, _)| !path.contains("developer")),
            "an old path is canonical"
        );
        let members: Vec<_> = canonical
            .iter()
            .filter(|(_, path, _)| path.split('/').any(|segment| segment == "members"))
            .map(|(method, path, _)| format!("{method} {path}"))
            .collect();
        assert_eq!(
            members,
            [
                "GET /orgs/{id}/members",
                "POST /orgs/{id}/members",
                "PATCH /members/{id}"
            ]
        );
    }

    #[test]
    fn the_routes_are_the_canonical_ones_then_the_aliases() {
        // Act
        let all = full_paths(routes());
        let deprecated = full_paths(deprecated_routes());

        // Assert
        assert!(deprecated.is_subset(&all));
        assert_eq!(all.len(), table().len() + deprecated.len());
    }
}
