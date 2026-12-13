//! Ephemeral mode: no database. The dev key (or a seed loaded into memory)
//! authenticates, `MemoryBudgetGate` admits against a daily cap in memory,
//! and `MemorySink` settles each request there. Against a fake Anthropic
//! and a fake OpenAI; then the real binary, to check where a generated key
//! goes (stderr, once) and where it never goes (stdout's JSON log).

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
    http::{Request, StatusCode, header},
};
use garmr::{
    AppState,
    admin::seed::Seed,
    build_app,
    config::{ALLOW_EPHEMERAL_ENV, ANTHROPIC_API_KEY_ENV, Config},
    control::{
        ControlCache, ControlSnapshot,
        dev::{
            DEV_DAILY_USD_ENV, DEV_KEY_ENV, DevKey, EphemeralSource, SEED_FILE_ENV, dev_snapshot,
        },
    },
    identity::hash_key,
    provider::Providers,
    store::memory_store,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header as has_header, method, path},
};

use crate::common::coverage;

/// A pinned dev key, in `garmr keygen`'s shape.
pub(crate) const DEV_KEY: &str =
    "sk-garmr-1111111111111111111111111111111111111111111111111111111111111111";
const WRONG_KEY: &str = "sk-garmr-2222222222222222222222222222222222222222222222222222222222222222";
pub(crate) const ANTHROPIC_KEY: &str = "sk-ant-real-operator-key";
pub(crate) const OPENAI_KEY: &str = "sk-openai-real-operator-key";
const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";
const BUDGET: &str = "/garmr/v1/budget";

/// Anthropic and OpenAI at the two fakes, from a config file run without a
/// database (`GARMR_ALLOW_EPHEMERAL=1`).
pub(crate) fn providers(anthropic: &str, openai: &str) -> Arc<Providers> {
    let source = format!(
        r#"
[upstream]
base_url = "{anthropic}"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{openai}/v1"
api_key_env = "{OPENAI_KEY_ENV}"
catalog = "openai"
"#
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some(ANTHROPIC_KEY.to_owned()),
        OPENAI_KEY_ENV => Some(OPENAI_KEY.to_owned()),
        ALLOW_EPHEMERAL_ENV => Some("1".to_owned()),
        _ => None,
    })
    .expect("valid config");
    assert!(config.database().is_none(), "ephemeral mode");
    Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    )
}

/// The gateway as `main` builds it in ephemeral mode, from `snapshot`.
fn gateway(providers: Arc<Providers>, snapshot: ControlSnapshot) -> Router {
    gateway_counted(
        providers,
        snapshot,
        Arc::new(garmr::metrics::Metrics::new(false)),
    )
}

/// [`gateway`], counting into `metrics`, as the listener `main` binds
/// would serve them.
fn gateway_counted(
    providers: Arc<Providers>,
    snapshot: ControlSnapshot,
    metrics: Arc<garmr::metrics::Metrics>,
) -> Router {
    let cache = Arc::new(ControlCache::new(snapshot));
    let (gate, sink) = memory_store(Arc::clone(&cache), 10);
    build_app(
        AppState::from_providers(cache, providers, Arc::new(gate))
            .with_usage_sink(Arc::new(garmr::record::outbox::Outbox::gateway(
                None,
                Arc::new(sink),
            )))
            .with_metrics(metrics),
    )
}

/// The dev identity with `vars` as its environment.
pub(crate) fn dev_gateway(providers: Arc<Providers>, vars: &[(&str, &str)]) -> Router {
    dev_gateway_counted(
        providers,
        vars,
        Arc::new(garmr::metrics::Metrics::new(false)),
    )
}

/// [`dev_gateway`], counting into `metrics`.
pub(crate) fn dev_gateway_counted(
    providers: Arc<Providers>,
    vars: &[(&str, &str)],
    metrics: Arc<garmr::metrics::Metrics>,
) -> Router {
    let lookup = |name: &str| {
        vars.iter()
            .find(|(var, _)| *var == name)
            .map(|(_, value)| (*value).to_owned())
    };
    let EphemeralSource::Dev(settings) = EphemeralSource::from_env(lookup).expect("valid") else {
        panic!("the dev identity");
    };
    let key = DevKey::resolve(settings.key).expect("key");
    let snapshot = dev_snapshot(key.sha256(), settings.daily_limit, &providers.catalogs());
    gateway_counted(providers, snapshot, metrics)
}

async fn anthropic(calls: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(has_header("x-api-key", ANTHROPIC_KEY))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-haiku-5-5",
            "usage": {"input_tokens": 1000, "output_tokens": 500},
        })))
        .expect(calls)
        .mount(&server)
        .await;
    server
}

async fn openai(calls: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(has_header("authorization", format!("Bearer {OPENAI_KEY}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(
                    std::fs::read_to_string("tests/fixtures/openai_chat_completion.json")
                        .expect("fixture"),
                ),
        )
        .expect(calls)
        .mount(&server)
        .await;
    server
}

fn messages(key: &str) -> Request<Body> {
    let body = json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 1000,
        "messages": [{"role": "user", "content": "hi"}],
    });
    Request::post("/v1/messages")
        .header("x-api-key", key)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn chat(key: &str) -> Request<Body> {
    let body = json!({
        "model": "gpt-6-astra",
        "max_completion_tokens": 100,
        "messages": [{"role": "user", "content": "hi"}],
    });
    Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

pub(crate) fn budget(key: &str) -> Request<Body> {
    Request::get(BUDGET)
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .body(Body::empty())
        .unwrap()
}

pub(crate) async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn the_dev_key_reaches_anthropic_and_openai_with_the_operator_s_keys() {
    // Arrange
    let (claude, gpt) = (anthropic(1).await, openai(1).await);
    let app = dev_gateway(
        providers(&claude.uri(), &gpt.uri()),
        &[(DEV_KEY_ENV, DEV_KEY)],
    );

    // Act
    let (messages_status, messages_body) = send(&app, messages(DEV_KEY)).await;
    let (chat_status, chat_body) = send(&app, chat(DEV_KEY)).await;

    // Assert: the mocks check the operator's keys, and run once each.
    assert_eq!(messages_status, StatusCode::OK, "{messages_body}");
    assert_eq!(chat_status, StatusCode::OK, "{chat_body}");
}

#[tokio::test]
async fn a_wrong_key_is_refused_in_each_route_s_shape() {
    // Arrange
    let (claude, gpt) = (anthropic(0).await, openai(0).await);
    let app = dev_gateway(
        providers(&claude.uri(), &gpt.uri()),
        &[(DEV_KEY_ENV, DEV_KEY)],
    );

    // Act
    let (messages_status, messages_body) = send(&app, messages(WRONG_KEY)).await;
    let (chat_status, chat_body) = send(&app, chat(WRONG_KEY)).await;

    // Assert
    assert_eq!(messages_status, StatusCode::UNAUTHORIZED);
    assert_eq!(messages_body["type"], "error", "{messages_body}");
    assert_eq!(chat_status, StatusCode::UNAUTHORIZED);
    assert_eq!(chat_body["error"]["code"], "invalid_api_key", "{chat_body}");
}

#[tokio::test]
async fn the_daily_cap_refuses_before_any_provider_is_called() {
    // Arrange: a cap smaller than any request's estimate.
    let (claude, gpt) = (anthropic(0).await, openai(0).await);
    let app = dev_gateway(
        providers(&claude.uri(), &gpt.uri()),
        &[(DEV_KEY_ENV, DEV_KEY), (DEV_DAILY_USD_ENV, "0.000001")],
    );

    // Act
    let (messages_status, messages_body) = send(&app, messages(DEV_KEY)).await;
    let (chat_status, chat_body) = send(&app, chat(DEV_KEY)).await;

    // Assert
    assert_eq!(messages_status, StatusCode::FORBIDDEN, "{messages_body}");
    assert_eq!(
        messages_body["error"]["message"],
        "daily budget exhausted for this member"
    );
    assert_eq!(chat_status, StatusCode::FORBIDDEN, "{chat_body}");
    assert_eq!(
        chat_body["error"]["code"], "insufficient_quota",
        "{chat_body}"
    );
}

#[tokio::test]
async fn the_dev_key_s_budget_starts_at_five_dollars_and_counts_what_requests_cost() {
    // Arrange
    let (claude, gpt) = (anthropic(1).await, openai(0).await);
    let app = dev_gateway(
        providers(&claude.uri(), &gpt.uri()),
        &[(DEV_KEY_ENV, DEV_KEY)],
    );
    let (_, before) = send(&app, budget(DEV_KEY)).await;

    // Act: Haiku, 1,000 tokens in and 500 out.
    let (status, _) = send(&app, messages(DEV_KEY)).await;
    let (_, after) = send(&app, budget(DEV_KEY)).await;

    // Assert: settled to what the response cost, not the estimate.
    assert_eq!(status, StatusCode::OK);
    assert_eq!(before["budgets"][0]["limit_usd"], "5.00", "{before}");
    assert_eq!(before["budgets"][0]["remaining_usd"], "5.00", "{before}");
    let left = after["budgets"][0]["remaining_usd"].as_str().expect("left");
    let cost = garmr::money::Micros::new(5_000_000)
        .checked_sub(garmr::money::Micros::parse_usd(left).expect("dollars"))
        .expect("in range");
    let book = garmr::pricing::PriceBook::new(
        Arc::new(garmr::pricing::Catalog::built_in().expect("catalog")),
        Vec::new(),
    );
    let usage = garmr::usage::Usage {
        input_tokens: 1000,
        output_tokens: 500,
        ..garmr::usage::Usage::ANTHROPIC_ZERO
    };
    let garmr::pricing::Priced::Cost { amount, .. } =
        book.price(Some("claude-haiku-5-5"), &usage, time::UtcDateTime::now())
    else {
        panic!("priced");
    };
    assert_eq!(cost, amount);
}

#[tokio::test]
async fn a_seed_loaded_into_memory_authenticates_its_own_keys() {
    // Arrange
    let (claude, gpt) = (anthropic(1).await, openai(0).await);
    let providers = providers(&claude.uri(), &gpt.uri());
    let seed = Seed::parse(&format!(
        r#"
[[orgs]]
slug = "acme"
name = "Acme"
[[teams]]
org = "acme"
slug = "payments"
name = "Payments"
[[members]]
org = "acme"
slug = "alice"
display_name = "Alice"
[[memberships]]
org = "acme"
team = "payments"
member = "alice"
[[keys]]
org = "acme"
team = "payments"
member = "alice"
label = "laptop"
key_sha256 = "{}"
[[budgets]]
org = "acme"
scope = "member"
team = "payments"
member = "alice"
period = "daily"
limit_usd = "2.50"
"#,
        hex::encode(hash_key(DEV_KEY))
    ))
    .expect("seed");
    let snapshot = seed
        .snapshot(&providers.catalogs(), time::UtcDateTime::now())
        .expect("snapshot");
    let app = gateway(providers, snapshot);

    // Act
    let (status, body) = send(&app, messages(DEV_KEY)).await;
    let (_, view) = send(&app, budget(DEV_KEY)).await;
    let (wrong, _) = send(&app, messages(WRONG_KEY)).await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(view["budgets"][0]["limit_usd"], "2.50", "{view}");
    assert_eq!(wrong, StatusCode::UNAUTHORIZED);
}

// ---- The real binary ----

/// `garmr` in an empty directory (no config file), with only `vars` set.
struct Gateway {
    child: Child,
    port: u16,
    stdout: Option<JoinHandle<String>>,
    stderr: Option<JoinHandle<String>>,
}

impl Gateway {
    fn start(vars: &[(&str, &str)]) -> Self {
        let port = free_port();
        let dir = empty_dir();
        let mut command = Command::new(env!("CARGO_BIN_EXE_garmr"));
        command
            .current_dir(&dir)
            .env_clear()
            .envs(coverage::llvm_profile_file())
            .env("GARMR_LISTEN_ADDR", format!("127.0.0.1:{port}"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (name, value) in vars {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("garmr starts");
        let stdout = child.stdout.take().map(read_all);
        let stderr = child.stderr.take().map(read_all);
        Self {
            child,
            port,
            stdout,
            stderr,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Waits until `/healthz` answers, or the process exits.
    async fn ready(&mut self) {
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait().expect("wait") {
                panic!("garmr exited early: {status}: {}", self.stop().1);
            }
            if client.get(self.url("/healthz")).send().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("garmr never became ready");
    }

    /// Stops the process; returns everything it wrote to stdout and stderr.
    fn stop(&mut self) -> (String, String) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let take = |handle: Option<JoinHandle<String>>| {
            handle
                .map(|h| h.join().expect("reader"))
                .unwrap_or_default()
        };
        (take(self.stdout.take()), take(self.stderr.take()))
    }

    /// Runs to the end; returns its exit status and stderr.
    fn exit(mut self) -> (bool, String, String) {
        let status = self.child.wait().expect("exits");
        let (stdout, stderr) = self.stop();
        (status.success(), stdout, stderr)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

fn read_all(mut pipe: impl Read + Send + 'static) -> JoinHandle<String> {
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = pipe.read_to_string(&mut text);
        text
    })
}

fn free_port() -> u16 {
    StdListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .expect("a free port")
}

fn empty_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("garmr-ephemeral-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Every gateway key in `text`.
fn keys_in(text: &str) -> Vec<String> {
    text.match_indices("sk-garmr-")
        .map(|(at, _)| {
            text[at..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn a_generated_key_is_printed_once_to_stderr_and_never_to_the_log() {
    // Arrange
    let mut gateway = Gateway::start(&[]);
    gateway.ready().await;
    let client = reqwest::Client::new();

    // Act
    let answer = client
        .get(gateway.url(BUDGET))
        .header("authorization", format!("Bearer {WRONG_KEY}"))
        .send()
        .await
        .expect("answers")
        .status();
    let (stdout, stderr) = gateway.stop();
    let printed = keys_in(&stderr);

    // Assert
    assert_eq!(answer, reqwest::StatusCode::UNAUTHORIZED);
    assert_eq!(printed.len(), 1, "exactly one key, once: {stderr}");
    let key = &printed[0];
    assert_eq!(key.len(), "sk-garmr-".len() + 64, "{stderr}");
    assert!(!stdout.contains(key.as_str()), "the key reached stdout");
    assert!(
        !stdout.contains(&key["sk-garmr-".len()..]),
        "part of the key reached stdout"
    );
    assert!(keys_in(&stdout).is_empty(), "{stdout}");
    for line in stdout.lines() {
        let entry: Value = serde_json::from_str(line).unwrap_or_else(|_| panic!("{line}"));
        assert!(entry.is_object(), "{line}");
    }
    assert!(stdout.contains("stderr"), "the log says where the key went");
}

#[tokio::test]
async fn the_binary_is_ready_says_ephemeral_and_prints_a_banner_to_stderr() {
    // Arrange
    let mut gateway = Gateway::start(&[]);
    gateway.ready().await;
    let client = reqwest::Client::new();

    // Act
    let readyz = client
        .get(gateway.url("/readyz"))
        .send()
        .await
        .expect("answers");
    let status = readyz.status();
    let store = readyz
        .headers()
        .get("x-garmr-store")
        .map(|value| value.to_str().unwrap_or_default().to_owned());
    let (stdout, stderr) = gateway.stop();

    // Assert
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(store.as_deref(), Some("ephemeral"));
    let banner = &stderr[stderr.find("garmr ").unwrap_or(0)..];
    for expected in [
        &format!("http://127.0.0.1:{}", gateway.port),
        "ephemeral",
        "lost on restart",
        "providers",
        "dev key",
        "stderr",
    ] {
        assert!(banner.contains(expected), "missing {expected:?}: {stderr}");
    }
    assert!(
        !stdout.contains("listening on http"),
        "the banner never reaches the JSON log: {stdout}"
    );
    assert_eq!(
        keys_in(&stderr).len(),
        1,
        "the banner holds no key: {stderr}"
    );
}

#[tokio::test]
async fn the_generated_key_works_with_a_five_dollar_daily_cap() {
    // Arrange: read the key from stderr while the process runs.
    let port = free_port();
    let dir = empty_dir();
    let mut child = Command::new(env!("CARGO_BIN_EXE_garmr"))
        .current_dir(&dir)
        .env_clear()
        .envs(coverage::llvm_profile_file())
        .env("GARMR_LISTEN_ADDR", format!("127.0.0.1:{port}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("garmr starts");
    let mut stderr = child.stderr.take().expect("stderr");
    let key = tokio::task::spawn_blocking(move || {
        let mut seen = Vec::new();
        let mut byte = [0u8; 1];
        while stderr.read(&mut byte).unwrap_or(0) == 1 {
            seen.push(byte[0]);
            let text = String::from_utf8_lossy(&seen);
            if let Some(key) = keys_in(&text)
                .into_iter()
                .find(|key| key.len() == "sk-garmr-".len() + 64)
            {
                return Some(key);
            }
        }
        None
    })
    .await
    .expect("reader")
    .expect("a key on stderr");
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}{BUDGET}");

    // Act
    let mut body = Value::Null;
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Ok(response) = client
            .get(&url)
            .header("authorization", format!("Bearer {key}"))
            .send()
            .await
        {
            assert_eq!(response.status(), reqwest::StatusCode::OK);
            body = response.json().await.expect("json");
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let _ = child.kill();
    let _ = child.wait();

    // Assert
    assert_eq!(body["budgets"][0]["limit_usd"], "5.00", "{body}");
    assert_eq!(body["budgets"][0]["period"], "daily", "{body}");
}

#[tokio::test]
async fn a_pinned_key_is_never_printed_and_works() {
    // Arrange
    let mut gateway = Gateway::start(&[(DEV_KEY_ENV, DEV_KEY), (DEV_DAILY_USD_ENV, "1.25")]);
    gateway.ready().await;

    // Act
    let response = reqwest::Client::new()
        .get(gateway.url(BUDGET))
        .header("authorization", format!("Bearer {DEV_KEY}"))
        .send()
        .await
        .expect("answers");
    let status = response.status();
    let body: Value = response.json().await.expect("json");
    let (stdout, stderr) = gateway.stop();

    // Assert
    assert_eq!(status, reqwest::StatusCode::OK);
    assert_eq!(body["budgets"][0]["limit_usd"], "1.25", "{body}");
    assert!(!stdout.contains(DEV_KEY) && !stderr.contains(DEV_KEY));
}

#[tokio::test]
async fn a_seed_file_without_the_opt_in_is_refused_with_a_pointer() {
    // Arrange
    let gateway = Gateway::start(&[(SEED_FILE_ENV, "seed.toml")]);

    // Act
    let (success, stdout, stderr) = gateway.exit();

    // Assert
    assert!(!success, "must not start");
    let output = format!("{stdout}{stderr}");
    assert!(output.contains(ALLOW_EPHEMERAL_ENV), "{output}");
    assert!(output.contains("seed_file"), "{output}");
}

#[tokio::test]
async fn the_banner_shows_the_metrics_port_really_bound_not_the_configured_zero() {
    // Arrange: a config file asking for any free metrics port.
    let dir = empty_dir();
    let file = dir.join("gateway.toml");
    std::fs::write(&file, "[metrics]\nlisten_addr = \"127.0.0.1:0\"\n").expect("config");
    let file = file.display().to_string();
    let mut gateway = Gateway::start(&[("GARMR_CONFIG", &file), (ALLOW_EPHEMERAL_ENV, "1")]);
    gateway.ready().await;

    // Act
    let (_, stderr) = gateway.stop();

    // Assert
    let metrics_url = stderr
        .lines()
        .find_map(|line| line.trim().strip_prefix("metrics"))
        .map(|rest| rest.trim().to_owned())
        .unwrap_or_else(|| panic!("a metrics line: {stderr}"));
    let port = metrics_url
        .strip_prefix("http://127.0.0.1:")
        .and_then(|rest| rest.strip_suffix("/metrics"))
        .and_then(|port| port.parse::<u16>().ok());
    assert!(
        port.is_some_and(|port| port != 0),
        "the bound port, not the configured 0: {stderr}"
    );
}

/// A listener that counts the connections made to it and answers none, so a
/// request sent through it would fail.
async fn counting_proxy() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("proxy binds");
    let url = format!("http://{}", listener.local_addr().expect("address"));
    let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            drop(socket);
        }
    });
    (url, seen)
}

#[tokio::test]
async fn the_proxy_environment_variables_are_ignored_so_no_proxy_sees_the_operator_s_key() {
    // Arrange: every proxy variable reqwest reads points at a listener that
    // counts connections; the provider is a fake on loopback.
    let upstream = anthropic(1).await;
    let (proxy, seen) = counting_proxy().await;
    let dir = empty_dir();
    let file = dir.join("gateway.toml");
    std::fs::write(
        &file,
        format!(
            "[[providers]]\nslug = \"anthropic\"\nformat = \"anthropic_messages\"\n\
             base_url = \"{}\"\napi_key_env = \"ANTHROPIC_API_KEY\"\ncatalog = \"anthropic\"\n",
            upstream.uri()
        ),
    )
    .expect("config");
    let file = file.display().to_string();
    let mut vars = vec![
        ("GARMR_CONFIG", file.as_str()),
        (ALLOW_EPHEMERAL_ENV, "1"),
        (ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY),
        (DEV_KEY_ENV, DEV_KEY),
    ];
    for name in [
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        vars.push((name, proxy.as_str()));
    }
    let mut gateway = Gateway::start(&vars);
    gateway.ready().await;
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client");

    // Act
    let response = client
        .post(gateway.url("/v1/messages"))
        .header("x-api-key", DEV_KEY)
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-haiku-5-5",
            "max_tokens": 1000,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .expect("response");
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    let (_, stderr) = gateway.stop();

    // Assert: the request reached the provider directly (the fake's
    // `expect(1)` is checked when it drops) and the proxy saw nothing.
    assert_eq!(status, reqwest::StatusCode::OK, "{body}\n{stderr}");
    assert_eq!(
        seen.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no connection reaches the proxy"
    );
}
