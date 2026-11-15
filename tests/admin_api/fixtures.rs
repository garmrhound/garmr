//! An admin app over a test database, and a client for it.

use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header::AUTHORIZATION},
};
use garmr::{
    admin_api::{AdminState, build_admin_app},
    config::Secret,
    control::{ControlCache, ControlSnapshot},
    pricing::Catalog,
    store::{PgStore, Refresher},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use tracing_subscriber::fmt::MakeWriter;

/// The admin token the test app accepts.
pub const TOKEN: &str = "test-admin-token-0123456789abcdef-0123";

pub fn catalog() -> Arc<Catalog> {
    Arc::new(Catalog::built_in().expect("catalog"))
}

/// The admin app with an empty gateway snapshot.
pub fn admin(pool: &PgPool) -> Router {
    let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
    admin_with_cache(pool, cache)
}

pub fn admin_with_cache(pool: &PgPool, cache: Arc<ControlCache>) -> Router {
    let state = AdminState::new(pool.clone(), &Secret::new(TOKEN), cache, catalog());
    build_admin_app(state)
}

/// The admin app plus the gateway's snapshot, kept current by a refresher
/// that is already listening for change notices.
pub async fn admin_with_refresher(pool: &PgPool) -> (Router, Arc<ControlCache>, Refresher) {
    let store = PgStore::from_pool(pool.clone());
    let snapshot = store.load_snapshot(&catalog()).await.expect("initial load");
    let cache = Arc::new(ControlCache::new(snapshot));
    let refresher = Refresher::spawn(
        store,
        Arc::clone(&cache),
        catalog(),
        Duration::from_secs(3600),
    );
    wait_for_listener(pool).await;
    (admin_with_cache(pool, Arc::clone(&cache)), cache, refresher)
}

async fn wait_for_listener(pool: &PgPool) {
    let listening = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM pg_stat_activity
             WHERE datname = current_database() AND query LIKE 'LISTEN %'",
        )
        .fetch_one(pool)
        .await
        .expect("pg_stat_activity")
            > 0
    };
    within(Duration::from_secs(5), listening)
        .await
        .expect("the refresher listens within 5 s");
}

/// Polls `condition` every 10 ms until it holds, or `None` after `limit`.
pub async fn within<F, Fut>(limit: Duration, condition: F) -> Option<Duration>
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
{
    let start = Instant::now();
    while start.elapsed() < limit {
        if condition().await {
            return Some(start.elapsed());
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    None
}

/// A response: status, headers and the body as JSON (`Null` if empty).
#[derive(Debug)]
pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
}

impl Reply {
    /// The error `type`, for an error reply.
    pub fn kind(&self) -> &str {
        self.body["error"]["type"].as_str().unwrap_or("")
    }

    pub fn message(&self) -> &str {
        self.body["error"]["message"].as_str().unwrap_or("")
    }

    pub fn id(&self) -> String {
        self.body["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no id in {self:?}"))
            .to_owned()
    }
}

/// A request with `authorization` (if any) and a raw JSON body (if any).
pub fn request(
    method: &str,
    path: &str,
    authorization: Option<&str>,
    body: Option<String>,
) -> Request<Body> {
    let builder = Request::builder().method(method).uri(path);
    let builder = match authorization {
        Some(value) => builder.header(AUTHORIZATION, value),
        None => builder,
    };
    match body {
        Some(body) => builder
            .header("content-type", "application/json")
            .body(Body::from(body)),
        None => builder.body(Body::empty()),
    }
    .expect("request")
}

pub async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("a JSON body")
    };
    Reply {
        status,
        headers,
        body,
    }
}

/// An authorized call with the bootstrap token; `body` is sent as JSON.
pub async fn call(app: &Router, method: &str, path: &str, body: Option<Value>) -> Reply {
    call_as(app, TOKEN, method, path, body).await
}

/// A call with `token` as the bearer token; `body` is sent as JSON.
pub async fn call_as(
    app: &Router,
    token: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Reply {
    let bearer = format!("Bearer {token}");
    let body = body.map(|body| body.to_string());
    send(app, request(method, path, Some(&bearer), body)).await
}

/// Ids made by [`tenant`].
pub struct Tenant {
    pub org: String,
    pub team: String,
    pub membership: String,
}

/// An org with one team, one member and their membership, made through the
/// API.
pub async fn tenant(app: &Router) -> Tenant {
    let created = |reply: Reply| {
        assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
        reply.id()
    };
    let org = created(
        call(
            app,
            "POST",
            "/admin/v1/orgs",
            Some(json!({"slug": "acme", "name": "Acme"})),
        )
        .await,
    );
    let team = created(
        call(
            app,
            "POST",
            &format!("/admin/v1/orgs/{org}/teams"),
            Some(json!({"slug": "payments", "name": "Payments"})),
        )
        .await,
    );
    let member = created(
        call(
            app,
            "POST",
            &format!("/admin/v1/orgs/{org}/members"),
            Some(json!({"slug": "alice", "display_name": "Alice"})),
        )
        .await,
    );
    let membership = created(
        call(
            app,
            "POST",
            &format!("/admin/v1/teams/{team}/memberships"),
            Some(json!({"developer_id": member})),
        )
        .await,
    );
    Tenant {
        org,
        team,
        membership,
    }
}

/// What a `tracing` subscriber wrote, for tests that read the log.
#[derive(Clone, Default)]
pub struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    /// Everything written so far.
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}
