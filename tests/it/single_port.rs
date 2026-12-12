//! Single-port mode (`server.single_port = true`): the admin API and
//! metrics on the gateway's listener, each behind its own token. A gateway
//! key never opens either, and neither token opens the gateway.
//!
//! The admin tests use a `#[sqlx::test]` database (the compose Postgres).

use crate::common;

use std::{
    io::Read,
    net::TcpListener as StdListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::Arc,
    thread::JoinHandle,
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use common::ALICE_KEY;
use garmr::{
    admin_api::{AdminState, build_admin_app},
    config::Secret,
    control::{ControlCache, ControlSnapshot},
    metrics::Metrics,
    metrics_api::{MetricsState, build_metrics_app},
    pricing::Catalog,
    single_port,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;

const ADMIN_TOKEN: &str = "test-admin-token-0123456789abcdef-0123";
const METRICS_TOKEN: &str = "metrics-token-0123456789abcdef-0123456789";
/// Nothing listens here: no test may reach an upstream.
const NO_UPSTREAM: &str = "http://127.0.0.1:9";

fn admin_app(pool: &PgPool) -> Router {
    let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
    let catalog = Arc::new(Catalog::built_in().expect("catalog"));
    build_admin_app(AdminState::new(
        pool.clone(),
        &Secret::new(ADMIN_TOKEN),
        cache,
        catalog,
    ))
}

fn metrics_app(token: Option<&str>) -> Router {
    let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
    let token = token.map(Secret::new);
    build_metrics_app(MetricsState::new(
        Arc::new(Metrics::new(false)),
        None,
        cache,
        token.as_ref(),
    ))
}

/// The gateway with the admin API (if a pool is given) and tokened metrics
/// mounted on it.
fn mounted(pool: Option<&PgPool>) -> Router {
    single_port::mount(
        common::gateway(NO_UPSTREAM, ""),
        pool.map(admin_app),
        Some(metrics_app(Some(METRICS_TOKEN))),
    )
}

/// How a credential is presented.
#[derive(Clone, Copy, Debug)]
enum Credential<'a> {
    Bearer(&'a str),
    XApiKey(&'a str),
}

fn request(method: &str, path: &str, credential: Option<Credential<'_>>) -> Request<Body> {
    let builder = Request::builder().method(method).uri(path);
    let builder = match credential {
        Some(Credential::Bearer(token)) => builder.header(AUTHORIZATION, format!("Bearer {token}")),
        Some(Credential::XApiKey(key)) => builder.header("x-api-key", key),
        None => builder,
    };
    let body = match method {
        "POST" => Body::from(r#"{"model":"claude-fable-5-1","max_tokens":1,"messages":[]}"#),
        _ => Body::empty(),
    };
    builder
        .header("content-type", "application/json")
        .body(body)
        .expect("request")
}

/// Status and body (JSON, else the text as a JSON string).
async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// Issues an admin key with the bootstrap token, through the mounted app.
async fn issue_admin_key(app: &Router) -> String {
    let request = Request::post("/admin/v1/admin-keys")
        .header(AUTHORIZATION, format!("Bearer {ADMIN_TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from(json!({"name": "ci"}).to_string()))
        .unwrap();
    let (status, body) = send(app, request).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["secret"].as_str().expect("secret").to_owned()
}

const GATEWAY_ROUTES: [(&str, &str); 4] = [
    ("POST", "/v1/messages"),
    ("POST", "/v1/chat/completions"),
    ("GET", "/v1/models"),
    ("GET", "/garmr/v1/budget"),
];

#[sqlx::test]
async fn the_admin_api_and_metrics_open_with_their_own_tokens(pool: PgPool) {
    // Arrange
    let app = mounted(Some(&pool));

    // Act
    let (admin, admin_body) = send(
        &app,
        request(
            "GET",
            "/admin/v1/orgs",
            Some(Credential::Bearer(ADMIN_TOKEN)),
        ),
    )
    .await;
    let (metrics, metrics_body) = send(
        &app,
        request("GET", "/metrics", Some(Credential::Bearer(METRICS_TOKEN))),
    )
    .await;
    let (health, _) = send(&app, request("GET", "/healthz", None)).await;

    // Assert
    assert_eq!(admin, StatusCode::OK, "{admin_body}");
    assert_eq!(admin_body["data"], json!([]));
    assert_eq!(metrics, StatusCode::OK);
    assert!(
        metrics_body.as_str().unwrap().contains("# TYPE"),
        "{metrics_body}"
    );
    assert_eq!(health, StatusCode::OK);
}

#[sqlx::test]
async fn a_gateway_key_never_opens_the_admin_api_or_metrics(pool: PgPool) {
    // Arrange
    let app = mounted(Some(&pool));
    let credentials = [
        None,
        Some(Credential::Bearer(ALICE_KEY)),
        Some(Credential::XApiKey(ALICE_KEY)),
    ];

    for credential in credentials {
        // Act
        let (admin, admin_body) = send(&app, request("GET", "/admin/v1/orgs", credential)).await;
        let (metrics, _) = send(&app, request("GET", "/metrics", credential)).await;

        // Assert
        assert_eq!(admin, StatusCode::UNAUTHORIZED, "{credential:?}");
        assert_eq!(
            admin_body["error"]["type"], "authentication_error",
            "{credential:?}: the admin API's own login answered"
        );
        assert_eq!(metrics, StatusCode::UNAUTHORIZED, "{credential:?}");
    }
}

#[sqlx::test]
async fn admin_tokens_and_keys_never_open_the_gateway(pool: PgPool) {
    // Arrange: the bootstrap token and an issued admin key.
    let app = mounted(Some(&pool));
    let admin_key = issue_admin_key(&app).await;

    for token in [ADMIN_TOKEN, admin_key.as_str()] {
        for credential in [Credential::Bearer(token), Credential::XApiKey(token)] {
            for (method, path) in GATEWAY_ROUTES {
                // Act
                let (status, body) = send(&app, request(method, path, Some(credential))).await;

                // Assert
                assert_eq!(
                    status,
                    StatusCode::UNAUTHORIZED,
                    "{method} {path} {credential:?}: {body}"
                );
            }
        }
    }
}

#[sqlx::test]
async fn the_admin_token_never_opens_metrics_and_the_metrics_token_never_opens_the_admin_api(
    pool: PgPool,
) {
    // Arrange
    let app = mounted(Some(&pool));

    // Act
    let (metrics, _) = send(
        &app,
        request("GET", "/metrics", Some(Credential::Bearer(ADMIN_TOKEN))),
    )
    .await;
    let (admin, _) = send(
        &app,
        request(
            "GET",
            "/admin/v1/orgs",
            Some(Credential::Bearer(METRICS_TOKEN)),
        ),
    )
    .await;

    // Assert
    assert_eq!(metrics, StatusCode::UNAUTHORIZED);
    assert_eq!(admin, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_metrics_token_never_opens_the_gateway() {
    // Arrange
    let app = mounted(None);

    for credential in [
        Credential::Bearer(METRICS_TOKEN),
        Credential::XApiKey(METRICS_TOKEN),
    ] {
        for (method, path) in GATEWAY_ROUTES {
            // Act
            let (status, _) = send(&app, request(method, path, Some(credential))).await;

            // Assert
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {path}");
        }
    }
}

#[tokio::test]
async fn a_gateway_key_still_reaches_the_gateway_routes() {
    // Arrange
    let app = mounted(None);

    // Act: a budget read needs no upstream.
    let (status, body) = send(
        &app,
        request(
            "GET",
            "/garmr/v1/budget",
            Some(Credential::XApiKey(ALICE_KEY)),
        ),
    )
    .await;

    // Assert: authenticated (the test gate holds no budgets for Alice).
    assert_ne!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_ne!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn without_an_admin_api_its_paths_are_the_gateway_s_404() {
    // Arrange: ephemeral mode has no admin API, only metrics.
    let app = mounted(None);

    // Act
    let (status, body) = send(
        &app,
        request(
            "GET",
            "/admin/v1/orgs",
            Some(Credential::Bearer(ADMIN_TOKEN)),
        ),
    )
    .await;

    // Assert
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"], "not_found_error", "{body}");
}

#[sqlx::test]
async fn an_unknown_admin_path_is_the_admin_api_s_own_404(pool: PgPool) {
    // Arrange
    let app = mounted(Some(&pool));

    // Act
    let (status, body) = send(&app, request("GET", "/admin/v1/nothing-here", None)).await;

    // Assert
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"], "not_found", "{body}");
}

/// An admin call with the bootstrap token and a JSON body (if any).
async fn admin_call(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder()
        .method(method)
        .uri(path)
        .header(AUTHORIZATION, format!("Bearer {ADMIN_TOKEN}"))
        .header("content-type", "application/json");
    let body = body.map_or_else(Body::empty, |body| Body::from(body.to_string()));
    send(app, builder.body(body).expect("request")).await
}

#[sqlx::test]
async fn admin_routes_with_a_path_parameter_work_on_the_gateway_s_port(pool: PgPool) {
    // Arrange: the admin router sits under the mount's `/admin/{*rest}`
    // route, so a request carries that capture beside its own `{id}`.
    let app = mounted(Some(&pool));
    let (created, org) = admin_call(
        &app,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": "Acme"})),
    )
    .await;
    assert_eq!(created, StatusCode::CREATED, "{org}");
    let id = org["id"].as_str().expect("org id");

    for name in ["acme", id] {
        // Act: a read and a change, by name and by id.
        let (listed, teams) =
            admin_call(&app, "GET", &format!("/admin/v1/orgs/{name}/teams"), None).await;
        let (renamed, org) = admin_call(
            &app,
            "PATCH",
            &format!("/admin/v1/orgs/{name}"),
            Some(json!({"name": format!("Acme via {name}")})),
        )
        .await;

        // Assert
        assert_eq!(listed, StatusCode::OK, "{name}: {teams}");
        assert_eq!(teams["data"], json!([]));
        assert_eq!(renamed, StatusCode::OK, "{name}: {org}");
        assert_eq!(org["id"], id);
    }
    // A path that isn't an id where one is required is still the client's error.
    let (status, body) =
        admin_call(&app, "GET", "/admin/v1/memberships/not-a-uuid/keys", None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[sqlx::test]
async fn the_decision_lookup_works_on_the_gateway_s_port(pool: PgPool) {
    // Arrange: one stored decision record, and the admin API mounted on the
    // gateway's router (5a slice 5's lookup, #71's review LOW 5).
    let id = "req_garmr_0123456789abcdef0123456789abcdef";
    let phases = json!([{"phase": "route", "outcome": "routed", "provider": "openai"}]);
    sqlx::query("INSERT INTO request_decisions (request_id, decisions) VALUES ($1, $2)")
        .bind(id)
        .bind(&phases)
        .execute(&pool)
        .await
        .expect("row");
    let app = mounted(Some(&pool));

    // Act
    let (held, found) = admin_call(&app, "GET", &format!("/admin/v1/requests/{id}"), None).await;
    let (missing, not_found) = admin_call(
        &app,
        "GET",
        "/admin/v1/requests/req_garmr_ffffffffffffffffffffffffffffffff",
        None,
    )
    .await;
    let (gateway_key, refused) = send(
        &app,
        request(
            "GET",
            &format!("/admin/v1/requests/{id}"),
            Some(Credential::Bearer(ALICE_KEY)),
        ),
    )
    .await;

    // Assert: the admin API's own answers, and a gateway key opens nothing.
    assert_eq!(held, StatusCode::OK, "{found}");
    assert_eq!(found["request_id"], id);
    assert_eq!(found["decisions"], phases);
    assert_eq!(missing, StatusCode::NOT_FOUND, "{not_found}");
    assert_eq!(not_found["error"]["type"], "not_found");
    assert_eq!(gateway_key, StatusCode::UNAUTHORIZED, "{refused}");
    assert!(!refused.to_string().contains("decisions"), "{refused}");
}

#[tokio::test]
async fn off_by_default_the_gateway_serves_no_admin_or_metrics_paths() {
    // Arrange: the gateway router alone, as `main` serves it by default.
    let app = common::gateway(NO_UPSTREAM, "");
    let credentials = [
        None,
        Some(Credential::Bearer(ADMIN_TOKEN)),
        Some(Credential::Bearer(METRICS_TOKEN)),
        Some(Credential::Bearer(ALICE_KEY)),
    ];

    for credential in credentials {
        for path in ["/admin/v1/orgs", "/admin/v1/admin-keys", "/metrics"] {
            // Act
            let (status, _) = send(&app, request("GET", path, credential)).await;

            // Assert
            assert_eq!(status, StatusCode::NOT_FOUND, "{path} {credential:?}");
        }
    }
}

// ---- The real binary ----

/// `garmr` with `config` as its file, the metrics token and `vars` set.
struct Gateway {
    child: Child,
    port: u16,
    stdout: Option<JoinHandle<String>>,
}

impl Gateway {
    fn start(config: &str, vars: &[(&str, &str)]) -> Self {
        let port = free_port();
        let dir = std::env::temp_dir().join(format!("garmr-single-port-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file: PathBuf = dir.join("garmr.toml");
        std::fs::write(&file, config).expect("config file");
        let mut command = Command::new(env!("CARGO_BIN_EXE_garmr"));
        command
            .current_dir(&dir)
            .env_clear()
            .envs(common::coverage::llvm_profile_file())
            .env("GARMR_CONFIG", &file)
            .env("GARMR_LISTEN_ADDR", format!("127.0.0.1:{port}"))
            .env("GARMR_METRICS_TOKEN", METRICS_TOKEN)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (name, value) in vars {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("garmr starts");
        let stdout = child.stdout.take().map(|mut pipe| {
            std::thread::spawn(move || {
                let mut text = String::new();
                let _ = pipe.read_to_string(&mut text);
                text
            })
        });
        Self {
            child,
            port,
            stdout,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    async fn ready(&mut self) {
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("wait") {
                panic!("garmr exited early: {status}");
            }
            if client.get(self.url("/healthz")).send().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("garmr never became ready");
    }

    /// Runs to the end; returns whether it succeeded and its log (stdout).
    fn exit(mut self) -> (bool, String) {
        let status = self.child.wait().expect("exits");
        let stdout = self
            .stdout
            .take()
            .map(|h| h.join().expect("reader"))
            .unwrap_or_default();
        (status.success(), stdout)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A config file with no database runs in memory only with this opt-in.
const EPHEMERAL: &[(&str, &str)] = &[("GARMR_ALLOW_EPHEMERAL", "1")];

/// The URL of the test database `pool` uses, on the server `DATABASE_URL`
/// names.
async fn url_of(pool: &PgPool) -> String {
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .expect("current_database");
    let base = std::env::var("DATABASE_URL").expect("DATABASE_URL must be set; see CLAUDE.md");
    let (without_query, query) = match base.split_once('?') {
        Some((url, query)) => (url, format!("?{query}")),
        None => (base.as_str(), String::new()),
    };
    let (server, _) = without_query.rsplit_once('/').expect("URL has a path");
    format!("{server}/{database}{query}")
}

fn free_port() -> u16 {
    StdListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .expect("a free port")
}

#[tokio::test]
async fn the_binary_serves_metrics_on_the_gateway_port_in_single_port_mode() {
    // Arrange
    let mut gateway = Gateway::start("[server]\nsingle_port = true\n\n[metrics]\n", EPHEMERAL);
    gateway.ready().await;
    let client = reqwest::Client::new();

    // Act
    let with_token = client
        .get(gateway.url("/metrics"))
        .bearer_auth(METRICS_TOKEN)
        .send()
        .await
        .expect("scrape");
    let without_token = client
        .get(gateway.url("/metrics"))
        .send()
        .await
        .expect("scrape");

    // Assert
    assert_eq!(with_token.status(), StatusCode::OK);
    assert!(with_token.text().await.unwrap().contains("# TYPE"));
    assert_eq!(without_token.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_binary_serves_no_metrics_on_the_gateway_port_by_default() {
    // Arrange: metrics on a port of their own.
    let metrics_port = free_port();
    let mut gateway = Gateway::start(
        &format!("[metrics]\nlisten_addr = \"127.0.0.1:{metrics_port}\"\n"),
        EPHEMERAL,
    );
    gateway.ready().await;
    let client = reqwest::Client::new();

    // Act
    let on_gateway = client
        .get(gateway.url("/metrics"))
        .bearer_auth(METRICS_TOKEN)
        .send()
        .await
        .expect("request");
    let on_own_port = client
        .get(format!("http://127.0.0.1:{metrics_port}/metrics"))
        .bearer_auth(METRICS_TOKEN)
        .send()
        .await
        .expect("scrape");

    // Assert
    assert_eq!(on_gateway.status(), StatusCode::NOT_FOUND);
    assert_eq!(on_own_port.status(), StatusCode::OK);
}

#[tokio::test]
async fn the_binary_refuses_single_port_with_a_separate_metrics_address() {
    // Arrange
    let gateway = Gateway::start(
        "[server]\nsingle_port = true\n\n[metrics]\nlisten_addr = \"127.0.0.1:9464\"\n",
        EPHEMERAL,
    );

    // Act
    let (succeeded, log) = gateway.exit();

    // Assert
    assert!(!succeeded, "{log}");
    assert!(
        log.contains("metrics.listen_addr can't be set with server.single_port = true"),
        "{log}"
    );
}

#[sqlx::test]
async fn the_binary_serves_the_admin_api_on_the_gateway_port_in_single_port_mode(pool: PgPool) {
    // Arrange: durable, with the admin API and metrics on the gateway's port.
    let url = url_of(&pool).await;
    let mut gateway = Gateway::start(
        "[server]\nsingle_port = true\n\n[admin]\n\n[metrics]\n\n[database]\n",
        &[("DATABASE_URL", &url), ("GARMR_ADMIN_TOKEN", ADMIN_TOKEN)],
    );
    gateway.ready().await;
    let client = reqwest::Client::new();

    // Act
    let admin = client
        .get(gateway.url("/admin/v1/orgs"))
        .bearer_auth(ADMIN_TOKEN)
        .send()
        .await
        .expect("admin call");
    let with_gateway_key = client
        .get(gateway.url("/admin/v1/orgs"))
        .bearer_auth(ALICE_KEY)
        .send()
        .await
        .expect("admin call");
    let metrics = client
        .get(gateway.url("/metrics"))
        .bearer_auth(METRICS_TOKEN)
        .send()
        .await
        .expect("scrape");

    // Assert
    assert_eq!(admin.status(), StatusCode::OK);
    assert_eq!(with_gateway_key.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(metrics.status(), StatusCode::OK);
}
