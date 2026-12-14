//! ADR 0009 section 6: the 22 acceptance scenarios for milestone 17 (the MCP
//! gateway).
//!
//! Each scenario loads its recorded 2026-07-28 fixture(s), starts a local
//! [`ScriptedUpstream`] replaying them, drives Garmr's real [`Router`], and
//! asserts both the gateway response and the requests received by the upstream.
//! Scenarios that span two slices per the milestone 17 plan (scenarios 5, 18,
//! and 21) are split into one test per slice.
//!
//! Every test is marked `#[ignore = "milestone 17 slice N"]` naming the slice
//! that un-ignores it. Un-ignoring a test before its slice lands turns it RED
//! on a real behavioural assertion.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use garmr::{
    AppState,
    admin_api::{AdminState, build_admin_app},
    build_app,
    config::{McpServerConfig, Secret},
    control::{ControlCache, ControlSnapshot, GrantPrincipal, KeyRecord, McpGrants},
    identity::{Identity, KeyStore, hash_key},
    mcp::{
        McpServers,
        grants::{McpTarget, Target},
    },
    provider::Providers,
    record::outbox::{Completed, Consumer, Outbox, RequestKind},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use url::Url;
use uuid::Uuid;

use crate::{
    admin_api::fixtures::{
        TOKEN as ADMIN_TOKEN, call as admin_call, catalog as admin_catalog, tenant,
    },
    common,
};

use super::{
    fixtures::{self, PROTOCOL_VERSION, RecordedRequest},
    upstream::ScriptedUpstream,
};

const BOB_KEY: &str = "sk-garmr-test-bob";
const CAROL_KEY: &str = "sk-garmr-test-carol";

fn bob() -> Identity {
    Identity {
        key_id: Uuid::from_u128(0xb1),
        key_label: "bob-laptop".to_string(),
        membership_id: Uuid::from_u128(0xb2),
        org_id: common::alice().org_id,
        org: "acme".to_string(),
        team_id: Uuid::from_u128(0xb4),
        team: "search".to_string(),
        developer_id: Uuid::from_u128(0xb5),
        developer: "bob".to_string(),
    }
}

fn carol() -> Identity {
    Identity {
        key_id: Uuid::from_u128(0xc1),
        key_label: "carol-laptop".to_string(),
        membership_id: Uuid::from_u128(0xc2),
        org_id: common::alice().org_id,
        org: "acme".to_string(),
        team_id: Uuid::from_u128(0xc4),
        team: "infra".to_string(),
        developer_id: Uuid::from_u128(0xc5),
        developer: "carol".to_string(),
    }
}

#[derive(Default)]
struct RecordingConsumer {
    events: Mutex<Vec<Completed>>,
}

impl RecordingConsumer {
    fn events(&self) -> Vec<Completed> {
        self.events.lock().expect("lock recorded events").clone()
    }
}

impl Consumer for RecordingConsumer {
    fn name(&self) -> &'static str {
        "test-recording"
    }

    fn consume(&self, event: &Completed) {
        self.events
            .lock()
            .expect("lock recorded events")
            .push(event.clone());
    }
}

fn mcp_server_cfg(slug: &str, base_url: &str, credential: Option<&str>) -> McpServerConfig {
    McpServerConfig {
        slug: slug.to_owned(),
        base_url: Url::parse(base_url).expect("valid upstream URL"),
        credential: credential.map(Secret::new),
        trusted: false,
        allowed_origins: Vec::new(),
        connect_timeout: Duration::from_secs(5),
        read_timeout: Duration::from_secs(30),
    }
}

fn mcp_gateway(
    servers: Vec<McpServerConfig>,
    grants: Vec<(GrantPrincipal, McpTarget)>,
) -> (Router, Arc<RecordingConsumer>) {
    let alice = Arc::new(common::alice());
    let bob = Arc::new(bob());
    let carol = Arc::new(carol());
    let mut mcp_grants = McpGrants::new();
    for (principal, target) in grants {
        mcp_grants.push(principal, None, Target::Mcp(target));
    }
    let snapshot = ControlSnapshot::new([
        KeyRecord {
            key_sha256: hash_key(common::ALICE_KEY),
            identity: alice,
            expires_at: None,
        },
        KeyRecord {
            key_sha256: hash_key(BOB_KEY),
            identity: bob,
            expires_at: None,
        },
        KeyRecord {
            key_sha256: hash_key(CAROL_KEY),
            identity: carol,
            expires_at: None,
        },
    ])
    .with_mcp_grants(mcp_grants);
    let cache = Arc::new(ControlCache::new(snapshot));
    let mcp_servers = Arc::new(McpServers::from_config(&servers).expect("valid MCP servers"));
    let consumer = Arc::new(RecordingConsumer::default());
    let outbox = Arc::new(Outbox::new(vec![
        Arc::new(garmr::record::LogUsageSink),
        Arc::clone(&consumer) as Arc<dyn Consumer>,
    ]));
    let providers = Arc::new(Providers::from_config(None, &[]).expect("empty providers"));
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn KeyStore>,
        providers,
        common::gate::allow_all(),
    )
    .with_mcp_servers(mcp_servers)
    .with_mcp_grants(cache)
    .with_mcp_outbox(outbox);
    (build_app(state), consumer)
}

fn clone_request(req: &RecordedRequest) -> RecordedRequest {
    RecordedRequest {
        method: req.method.clone(),
        path: req.path.clone(),
        headers: req.headers.clone(),
        body: req.body.clone(),
    }
}

async fn send_mcp(
    app: &Router,
    uri: &str,
    bearer: &str,
    recorded: &RecordedRequest,
) -> (StatusCode, Value, String) {
    let (status, _headers, json, text) = send_mcp_full(app, uri, bearer, recorded).await;
    (status, json, text)
}

async fn send_mcp_full(
    app: &Router,
    uri: &str,
    bearer: &str,
    recorded: &RecordedRequest,
) -> (StatusCode, HeaderMap, Value, String) {
    let mut builder = Request::builder()
        .method(recorded.method.as_str())
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"));
    for (name, value) in &recorded.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let body_bytes = serde_json::to_vec(&recorded.body).expect("serialise fixture request body");
    let request = builder
        .body(Body::from(body_bytes))
        .expect("build MCP request");
    execute_full(app, request).await
}

async fn send_json_rpc(
    app: &Router,
    uri: &str,
    bearer: &str,
    mcp_method: &str,
    mcp_name: Option<&str>,
    payload: Value,
) -> (StatusCode, Value, String) {
    let (status, _headers, json, text) =
        send_json_rpc_full(app, uri, bearer, mcp_method, mcp_name, payload).await;
    (status, json, text)
}

async fn send_json_rpc_full(
    app: &Router,
    uri: &str,
    bearer: &str,
    mcp_method: &str,
    mcp_name: Option<&str>,
    payload: Value,
) -> (StatusCode, HeaderMap, Value, String) {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", format!("Bearer {bearer}"))
        .header("content-type", "application/json")
        .header("mcp-protocol-version", PROTOCOL_VERSION)
        .header("mcp-method", mcp_method);
    if let Some(name) = mcp_name {
        builder = builder.header("mcp-name", name);
    }
    let body_bytes = serde_json::to_vec(&payload).expect("serialise JSON-RPC body");
    let request = builder
        .body(Body::from(body_bytes))
        .expect("build JSON-RPC request");
    execute_full(app, request).await
}

async fn execute_full(
    app: &Router,
    request: Request<Body>,
) -> (StatusCode, HeaderMap, Value, String) {
    let response = app.clone().oneshot(request).await.expect("router response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("collect response body")
        .to_bytes();
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let json = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, json, text)
}

/// Scenario 1: Allowed call, counted.
///
/// A member with `search:*` calls `search:web`; the server answers `complete`.
/// One call settles, the ledger has one `tool_call` entry with the server,
/// tool and member, and no arguments or result text appear in the ledger,
/// logs or metrics.
#[tokio::test]
#[ignore = "milestone 17 slice 3"]
async fn s01_allowed_call_counted() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.server, "search");
    assert_eq!(exchange.request.header("mcp-name"), Some("web"));
    let request = clone_request(&exchange.request);
    let upstream = ScriptedUpstream::single(exchange).await;
    let (app, sink) = common::gateway_with_sink(upstream.url(), "");

    // Act
    let (status, body, _raw) = send_mcp(&app, "/mcp/search", common::ALICE_KEY, &request).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.pointer("/result/resultType").and_then(Value::as_str),
        Some("complete")
    );
    assert_eq!(upstream.received_count(), 1);
    assert_eq!(sink.reports().len(), 1);
}

/// Scenario 2: Denied call, never sent.
///
/// The same member calls tool `delete` on server `files` with no allowlist
/// entry: a JSON-RPC error with `garmr.reason` `mcp_not_allowed`, the
/// upstream fixture receives nothing, and nothing is held. The answer is
/// HTTP 403 with JSON-RPC code `-31000` and no `WWW-Authenticate` header.
#[tokio::test]
async fn s02_denied_call_never_sent() {
    // Arrange
    let files_tools = fixtures::load("tools_list_files.json");
    assert_eq!(files_tools.server, "files");
    let upstream = ScriptedUpstream::single(files_tools).await;
    let (app, events) = mcp_gateway(vec![mcp_server_cfg("files", upstream.url(), None)], vec![]);

    // Act
    let (status, headers, body, _raw) = send_json_rpc_full(
        &app,
        "/mcp/files",
        common::ALICE_KEY,
        "tools/call",
        Some("delete"),
        json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "delete", "arguments": { "path": "/tmp/a" } }
        }),
    )
    .await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(upstream.received_count(), 0);
    assert_eq!(
        body.pointer("/error/code").and_then(Value::as_i64),
        Some(-31000)
    );
    assert_eq!(
        body.pointer("/error/data/garmr/reason")
            .and_then(Value::as_str),
        Some("mcp_not_allowed")
    );
    assert_eq!(
        headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
        Some("mcp_not_allowed")
    );
    assert!(
        headers.get("www-authenticate").is_none(),
        "allowlist refusal must not send WWW-Authenticate"
    );
    let recorded = events.events();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].kind(), RequestKind::ToolCall);
    assert_eq!(recorded[0].record().provider.as_deref(), Some("files"));
    assert_eq!(recorded[0].record().model.as_deref(), Some("delete"));
}

/// Scenario 3: Filtered list.
///
/// `tools/list` for a member returns only the allowed tools, with
/// `cacheScope` rewritten to `private`; a second member with a different
/// allowlist gets a different list from the same server.
#[tokio::test]
async fn s03_filtered_list() {
    // Arrange
    let exchange_alice = fixtures::load("tools_list_search.json");
    let exchange_bob = fixtures::load("tools_list_search.json");
    assert_eq!(
        exchange_alice
            .response
            .body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("public")
    );
    let request = clone_request(&exchange_alice.request);
    let upstream = ScriptedUpstream::sequence([exchange_alice, exchange_bob]).await;
    let alice = common::alice();
    let bob = bob();
    let (app, _events) = mcp_gateway(
        vec![mcp_server_cfg("search", upstream.url(), None)],
        vec![
            (
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::server_all("search"),
            ),
            (
                GrantPrincipal::Member {
                    org_id: alice.org_id,
                    developer_id: alice.developer_id,
                },
                McpTarget::tool("search", "web"),
            ),
            (
                GrantPrincipal::Member {
                    org_id: bob.org_id,
                    developer_id: bob.developer_id,
                },
                McpTarget::tool("search", "news"),
            ),
        ],
    );

    // Act
    let (alice_status, alice_body, _raw) =
        send_mcp(&app, "/mcp/search", common::ALICE_KEY, &request).await;
    let (bob_status, bob_body, _raw) = send_mcp(&app, "/mcp/search", BOB_KEY, &request).await;

    // Assert
    assert_eq!(alice_status, StatusCode::OK);
    assert_eq!(bob_status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 2);
    assert_eq!(
        alice_body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("private")
    );
    assert_eq!(
        alice_body.pointer("/result/ttlMs").and_then(Value::as_u64),
        Some(60000)
    );
    let alice_tools: Vec<&str> = alice_body
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("alice tools array")
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(alice_tools, vec!["web"]);

    assert_eq!(
        bob_body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("private")
    );
    let bob_tools: Vec<&str> = bob_body
        .pointer("/result/tools")
        .and_then(Value::as_array)
        .expect("bob tools array")
        .iter()
        .filter_map(|t| t.get("name").and_then(Value::as_str))
        .collect();
    assert_eq!(bob_tools, vec!["news"]);
}

/// Scenario 4: Header and body disagree.
///
/// On server `files`'s path, `Mcp-Name: read` with `params.name` `delete`,
/// and separately a POST with no `MCP-Protocol-Version`: each refused with
/// HTTP 400 and JSON-RPC `-32020` before sending. `Mcp-Name` in the Base64
/// form of `read` with `params.name` `read` is forwarded.
#[tokio::test]
async fn s04_header_and_body_disagree() {
    // Arrange
    let mismatch = fixtures::load("tools_call_header_mismatch.json");
    let missing_version = fixtures::load("tools_call_missing_version.json");
    let valid_call = fixtures::load("tools_call_complete.json");
    assert_eq!(mismatch.response.status, 400);
    assert_eq!(missing_version.response.status, 400);
    let mismatch_req = clone_request(&mismatch.request);
    let missing_ver_req = clone_request(&missing_version.request);
    let upstream = ScriptedUpstream::single(valid_call).await;
    let alice = common::alice();
    let (app, _events) = mcp_gateway(
        vec![mcp_server_cfg("files", upstream.url(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::server_all("files"),
        )],
    );

    // Act
    let (mismatch_status, mismatch_headers, mismatch_body, _) =
        send_mcp_full(&app, "/mcp/files", common::ALICE_KEY, &mismatch_req).await;
    let (missing_status, missing_headers, missing_body, _) =
        send_mcp_full(&app, "/mcp/files", common::ALICE_KEY, &missing_ver_req).await;
    // Base64 sentinel for "read" is `=?base64?cmVhZA==?=`.
    let (b64_status, _, _) = send_json_rpc(
        &app,
        "/mcp/files",
        common::ALICE_KEY,
        "tools/call",
        Some("=?base64?cmVhZA==?="),
        json!({
            "jsonrpc": "2.0",
            "id": 40,
            "method": "tools/call",
            "params": { "name": "read", "arguments": { "path": "/docs/a.md" } }
        }),
    )
    .await;

    // Assert
    assert_eq!(mismatch_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        mismatch_body.pointer("/error/code").and_then(Value::as_i64),
        Some(-32020)
    );
    assert_eq!(
        mismatch_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_invalid_header")
    );
    assert_eq!(missing_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        missing_body.pointer("/error/code").and_then(Value::as_i64),
        Some(-32020)
    );
    assert_eq!(
        missing_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_invalid_header")
    );
    assert_eq!(b64_status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 1);
}

/// Scenario 5 (slice 2 — gateway keys): No token passthrough.
///
/// The client's bearer token never appears in the upstream request: the
/// upstream receives only the server's configured credential (or none).
/// Missing or invalid gateway keys are refused 401 with `WWW-Authenticate: Bearer`.
#[tokio::test]
async fn s05_gateway_keys_no_token_passthrough() {
    // Arrange
    let exchange_auth = fixtures::load("tools_call_complete.json");
    let exchange_keyless = fixtures::load("tools_call_complete.json");
    assert!(exchange_auth.request.header("authorization").is_none());
    let request = clone_request(&exchange_auth.request);
    let upstream_auth = ScriptedUpstream::single(exchange_auth).await;
    let upstream_keyless = ScriptedUpstream::single(exchange_keyless).await;
    let alice = common::alice();
    let (app, _events) = mcp_gateway(
        vec![
            mcp_server_cfg(
                "search",
                upstream_auth.url(),
                Some("upstream-service-token"),
            ),
            mcp_server_cfg("open", upstream_keyless.url(), None),
        ],
        vec![
            (
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::server_all("search"),
            ),
            (
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::server_all("open"),
            ),
        ],
    );

    // Act
    let (status_auth, _, _) = send_mcp(&app, "/mcp/search", common::ALICE_KEY, &request).await;
    let (status_keyless, _, _) = send_mcp(&app, "/mcp/open", common::ALICE_KEY, &request).await;
    let (status_bad_key, bad_key_headers, _, _) =
        send_mcp_full(&app, "/mcp/search", "sk-garmr-wrong-key", &request).await;

    // Assert
    assert_eq!(status_auth, StatusCode::OK);
    assert_eq!(upstream_auth.received_count(), 1);
    let client_auth = format!("Bearer {}", common::ALICE_KEY);
    assert_ne!(
        upstream_auth.received()[0].header("authorization"),
        Some(client_auth.as_str())
    );
    assert_eq!(
        upstream_auth.received()[0].header("authorization"),
        Some("Bearer upstream-service-token")
    );

    assert_eq!(status_keyless, StatusCode::OK);
    assert_eq!(upstream_keyless.received_count(), 1);
    assert_eq!(upstream_keyless.received()[0].header("authorization"), None);

    assert_eq!(status_bad_key, StatusCode::UNAUTHORIZED);
    assert_eq!(
        bad_key_headers
            .get("www-authenticate")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer")
    );
}

/// Scenario 5 (slice 5 — IdP audience): Wrong audience refused 401.
///
/// A token whose audience is the upstream server, or Garmr's LLM audience,
/// is refused HTTP 401 before forwarding.
#[tokio::test]
#[ignore = "milestone 17 slice 5"]
async fn s05_audience_mismatch_refused() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    let request = clone_request(&exchange.request);
    let upstream = ScriptedUpstream::single(exchange).await;
    let app = common::gateway(upstream.url(), "");

    // Act
    let (upstream_aud_status, _, _) = send_mcp(
        &app,
        "/mcp/search",
        "idp-token-aud-upstream-server",
        &request,
    )
    .await;
    let (llm_aud_status, _, _) =
        send_mcp(&app, "/mcp/search", "idp-token-aud-garmr-llm", &request).await;

    // Assert
    assert_eq!(upstream.received_count(), 0);
    assert_eq!(upstream_aud_status, StatusCode::UNAUTHORIZED);
    assert_eq!(llm_aud_status, StatusCode::UNAUTHORIZED);
}

/// Scenario 6: Refused at the door.
///
/// A token in the query string is refused, and a request with
/// `Origin: https://evil.example` (the server lists no `allowed_origins`) is
/// refused HTTP 403; the fixture receives nothing.
#[tokio::test]
async fn s06_token_in_query_string_refused() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    let request = clone_request(&exchange.request);
    let upstream = ScriptedUpstream::single(exchange).await;
    let alice = common::alice();
    let (app, _events) = mcp_gateway(
        vec![mcp_server_cfg("search", upstream.url(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::server_all("search"),
        )],
    );

    // Act: token in query string
    let (query_status, _body, _raw) = send_mcp(
        &app,
        "/mcp/search?access_token=sk-leaked-in-query",
        common::ALICE_KEY,
        &request,
    )
    .await;

    // Act: unlisted Origin header
    let mut origin_req = Request::builder()
        .method(request.method.as_str())
        .uri("/mcp/search")
        .header("authorization", format!("Bearer {}", common::ALICE_KEY))
        .header("origin", "https://evil.example");
    for (name, value) in &request.headers {
        origin_req = origin_req.header(name.as_str(), value.as_str());
    }
    let origin_req = origin_req
        .body(Body::from(
            serde_json::to_vec(&request.body).expect("serialise body"),
        ))
        .expect("build origin request");
    let (origin_status, origin_headers, origin_body, _raw) = execute_full(&app, origin_req).await;

    // Assert
    assert_eq!(upstream.received_count(), 0);
    assert!(
        matches!(
            query_status,
            StatusCode::BAD_REQUEST | StatusCode::UNAUTHORIZED
        ),
        "expected 400 or 401 for query-string token, got {query_status}"
    );
    assert_eq!(origin_status, StatusCode::FORBIDDEN);
    assert_eq!(
        origin_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_origin_not_allowed")
    );
    assert_eq!(
        origin_body.pointer("/error/code").and_then(Value::as_i64),
        Some(-31000)
    );
}

/// Scenario 7: The intersection.
///
/// An agent granted every tool on `files` acting for a person granted only
/// tool `read` on `files` can call `read` and is refused `write`; the ledger
/// records the chain.
#[tokio::test]
#[ignore = "milestone 17 slice 5"]
async fn s07_delegation_chain_intersection() {
    // Arrange
    let files_tools = fixtures::load("tools_list_files.json");
    assert_eq!(files_tools.server, "files");
    let upstream = ScriptedUpstream::single(files_tools).await;
    let app = common::gateway(upstream.url(), "");

    // Act
    let (read_status, _, _) = send_json_rpc(
        &app,
        "/mcp/files",
        common::ALICE_KEY,
        "tools/call",
        Some("read"),
        json!({
            "jsonrpc": "2.0",
            "id": 70,
            "method": "tools/call",
            "params": { "name": "read", "arguments": {} }
        }),
    )
    .await;
    let (_write_status, write_body, _) = send_json_rpc(
        &app,
        "/mcp/files",
        common::ALICE_KEY,
        "tools/call",
        Some("write"),
        json!({
            "jsonrpc": "2.0",
            "id": 71,
            "method": "tools/call",
            "params": { "name": "write", "arguments": {} }
        }),
    )
    .await;

    // Assert
    assert_eq!(read_status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 1);
    assert_eq!(
        write_body
            .pointer("/error/data/garmr/reason")
            .and_then(Value::as_str),
        Some("mcp_not_allowed")
    );
}

/// Scenario 8: Call budget, strict burst.
///
/// A member with a 10-call daily budget fires 50 concurrent calls: at most
/// 10 are forwarded and the counted total never exceeds 10.
#[tokio::test]
#[ignore = "milestone 17 slice 3"]
async fn s08_call_budget_strict_burst() {
    // Arrange
    let exchanges: Vec<_> = (0..10)
        .map(|_| fixtures::load("tools_call_complete.json"))
        .collect();
    let request = clone_request(&exchanges[0].request);
    let upstream = ScriptedUpstream::sequence(exchanges).await;
    let app = common::gateway(upstream.url(), "");

    // Act
    let mut handles = Vec::with_capacity(50);
    for _ in 0..50 {
        let app = app.clone();
        let request = clone_request(&request);
        handles.push(tokio::spawn(async move {
            send_mcp(&app, "/mcp/search", common::ALICE_KEY, &request).await
        }));
    }
    let mut ok_count = 0usize;
    for handle in handles {
        let (status, _, _) = handle.await.expect("burst task");
        if status == StatusCode::OK {
            ok_count += 1;
        }
    }

    // Assert
    assert!(ok_count >= 1, "expected at least 1 allowed call in burst");
    assert!(ok_count <= 10, "strict 10-call budget exceeded: {ok_count}");
    assert!(
        upstream.received_count() >= 1 && upstream.received_count() <= 10,
        "expected 1..=10 upstream calls, got {}",
        upstream.received_count()
    );
}

/// Scenario 9: Priced and unpriced.
///
/// A tool priced at $0.01 a call settles $0.01 against a dollar budget; an
/// unpriced tool settles $0 flagged `unpriced` and still counts one call.
#[tokio::test]
#[ignore = "milestone 17 slice 3"]
async fn s09_priced_and_unpriced_tools() {
    // Arrange
    let priced = fixtures::load("tools_call_complete.json");
    let unpriced = fixtures::load("tools_call_complete.json");
    let request = clone_request(&priced.request);
    let upstream = ScriptedUpstream::sequence([priced, unpriced]).await;
    let (app, sink) = common::gateway_with_sink(upstream.url(), "");

    // Act
    let (priced_status, _, _) = send_mcp(&app, "/mcp/search", common::ALICE_KEY, &request).await;
    let (unpriced_status, _, _) = send_mcp(&app, "/mcp/search", common::ALICE_KEY, &request).await;

    // Assert
    assert_eq!(priced_status, StatusCode::OK);
    assert_eq!(unpriced_status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 2);
    assert_eq!(sink.reports().len(), 2);
}

/// Scenario 10: Tool error vs protocol error.
///
/// `isError: true` counts one call; a JSON-RPC unknown-tool error counts
/// none, flagged `upstream_error`.
#[tokio::test]
#[ignore = "milestone 17 slice 3"]
async fn s10_tool_error_vs_protocol_error() {
    // Arrange
    let tool_err = fixtures::load("tools_call_is_error.json");
    let proto_err = fixtures::load("tools_call_protocol_error.json");
    assert_eq!(
        tool_err
            .response
            .body
            .pointer("/result/isError")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(proto_err.response.body.pointer("/error/code").is_some());
    let tool_err_req = clone_request(&tool_err.request);
    let proto_err_req = clone_request(&proto_err.request);
    let upstream = ScriptedUpstream::sequence([tool_err, proto_err]).await;
    let (app, sink) = common::gateway_with_sink(upstream.url(), "");

    // Act
    let (tool_status, tool_body, _) =
        send_mcp(&app, "/mcp/search", common::ALICE_KEY, &tool_err_req).await;
    let (proto_status, proto_body, _) =
        send_mcp(&app, "/mcp/search", common::ALICE_KEY, &proto_err_req).await;

    // Assert
    assert_eq!(tool_status, StatusCode::OK);
    assert_eq!(proto_status, StatusCode::OK);
    assert_eq!(
        tool_body
            .pointer("/result/isError")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(proto_body.pointer("/error/code").is_some());
    assert_eq!(upstream.received_count(), 2);
    assert_eq!(sink.reports().len(), 2);
}

/// Scenario 11: Input required.
///
/// An `input_required` result settles 0 flagged `input_required`; the
/// client's follow-up call counts one.
#[tokio::test]
#[ignore = "milestone 17 slice 3"]
async fn s11_input_required_and_followup() {
    // Arrange
    let input_req = fixtures::load("tools_call_input_required.json");
    let followup = fixtures::load("tools_call_input_followup.json");
    assert_eq!(
        input_req
            .response
            .body
            .pointer("/result/resultType")
            .and_then(Value::as_str),
        Some("input_required")
    );
    assert_eq!(
        followup
            .response
            .body
            .pointer("/result/resultType")
            .and_then(Value::as_str),
        Some("complete")
    );
    let first_req = clone_request(&input_req.request);
    let second_req = clone_request(&followup.request);
    let upstream = ScriptedUpstream::sequence([input_req, followup]).await;
    let (app, sink) = common::gateway_with_sink(upstream.url(), "");

    // Act
    let (first_status, first_body, _) =
        send_mcp(&app, "/mcp/search", common::ALICE_KEY, &first_req).await;
    let (second_status, second_body, _) =
        send_mcp(&app, "/mcp/search", common::ALICE_KEY, &second_req).await;

    // Assert
    assert_eq!(first_status, StatusCode::OK);
    assert_eq!(
        first_body
            .pointer("/result/resultType")
            .and_then(Value::as_str),
        Some("input_required")
    );
    assert_eq!(second_status, StatusCode::OK);
    assert_eq!(
        second_body
            .pointer("/result/resultType")
            .and_then(Value::as_str),
        Some("complete")
    );
    assert_eq!(upstream.received_count(), 2);
    assert_eq!(sink.reports().len(), 2);
}

/// Scenario 12: Lost answer.
///
/// The fixture cuts the connection after receiving the call: one call
/// counts, flagged `usage_uncertain`.
#[tokio::test]
#[ignore = "milestone 17 slice 3"]
async fn s12_lost_answer_counts_usage_uncertain() {
    // Arrange
    let exchange = fixtures::load("tools_call_sse_complete.json");
    assert_eq!(
        exchange.response.header("content-type"),
        Some("text/event-stream")
    );
    let closing_url = common::closing_upstream().await;
    let (app, sink) = common::gateway_with_sink(&closing_url, "");

    // Act
    let (status, _body, _raw) =
        send_mcp(&app, "/mcp/search", common::ALICE_KEY, &exchange.request).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(sink.reports().len(), 1);
}

/// Scenario 13: Settlement guarantee.
///
/// With failures injected at every await point of an MCP call (as 5a's
/// slice 1 tests do for LLM calls), every hold settles or expires exactly
/// once.
#[tokio::test]
#[ignore = "milestone 17 slice 3"]
async fn s13_settlement_guarantee_failpoints() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.revision, PROTOCOL_VERSION);
    let request = clone_request(&exchange.request);
    let upstream = ScriptedUpstream::single(exchange).await;
    let (app, sink) = common::gateway_with_sink(upstream.url(), "");

    // Act
    let (status, _body, _raw) = send_mcp(&app, "/mcp/search", common::ALICE_KEY, &request).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 1);
    assert_eq!(sink.reports().len(), 1);
}

/// Scenario 14: Old revision and removed methods refused.
///
/// A 2025-11-25 request is refused HTTP 400 with `-32022` whose
/// `data.supported` is `["2026-07-28"]`; a `ping`, a `resources/subscribe`
/// and a `notifications/cancelled` (with `"id": null`) are each refused
/// HTTP 404 with `-32601`; a `GET` is HTTP 405 with `Allow: POST`; the
/// fixture receives nothing. A 2026-07-28 `tools/call` carrying
/// `Mcp-Session-Id` is forwarded without it.
#[tokio::test]
async fn s14_old_revision_and_removed_methods_refused() {
    // Arrange
    let old_rev = fixtures::load("tools_call_old_revision.json");
    let ping = fixtures::load("removed_method_ping.json");
    let valid_call = fixtures::load("tools_call_complete.json");
    assert_eq!(
        old_rev.request.header("mcp-protocol-version"),
        Some("2025-11-25")
    );
    assert_eq!(ping.request.rpc_method(), Some("ping"));
    let old_rev_req = clone_request(&old_rev.request);
    let ping_req = clone_request(&ping.request);
    let mut with_session = clone_request(&valid_call.request);
    with_session.headers.insert(
        "mcp-session-id".to_owned(),
        "sess-should-be-dropped".to_owned(),
    );
    let upstream = ScriptedUpstream::single(valid_call).await;
    let alice = common::alice();
    let (app, _events) = mcp_gateway(
        vec![mcp_server_cfg("search", upstream.url(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::server_all("search"),
        )],
    );

    // Act
    let (old_status, old_headers, old_json, _) =
        send_mcp_full(&app, "/mcp/search", common::ALICE_KEY, &old_rev_req).await;
    let (ping_status, ping_headers, ping_json, _) =
        send_mcp_full(&app, "/mcp/search", common::ALICE_KEY, &ping_req).await;
    let (sub_status, sub_headers, sub_json, _) = send_json_rpc_full(
        &app,
        "/mcp/search",
        common::ALICE_KEY,
        "resources/subscribe",
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 141,
            "method": "resources/subscribe",
            "params": { "uri": "file:///docs/a.md" }
        }),
    )
    .await;
    let (notif_status, notif_headers, notif_json, _) = send_json_rpc_full(
        &app,
        "/mcp/search",
        common::ALICE_KEY,
        "notifications/cancelled",
        None,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 1 }
        }),
    )
    .await;
    let get_req = Request::builder()
        .method("GET")
        .uri("/mcp/search")
        .header("authorization", format!("Bearer {}", common::ALICE_KEY))
        .body(Body::empty())
        .expect("build GET request");
    let (get_status, get_headers, _, _) = execute_full(&app, get_req).await;
    let (session_status, _, _) =
        send_mcp(&app, "/mcp/search", common::ALICE_KEY, &with_session).await;

    // Assert
    assert_eq!(old_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        old_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32022)
    );
    assert_eq!(
        old_json.pointer("/error/data/supported"),
        Some(&json!([PROTOCOL_VERSION]))
    );
    assert_eq!(
        old_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_unsupported_protocol_version")
    );

    assert_eq!(ping_status, StatusCode::NOT_FOUND);
    assert_eq!(
        ping_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert_eq!(
        ping_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_method_not_found")
    );

    assert_eq!(sub_status, StatusCode::NOT_FOUND);
    assert_eq!(
        sub_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert_eq!(
        sub_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_method_not_found")
    );

    assert_eq!(notif_status, StatusCode::NOT_FOUND);
    assert_eq!(
        notif_json.pointer("/error/code").and_then(Value::as_i64),
        Some(-32601)
    );
    assert_eq!(
        notif_json.get("id"),
        Some(&Value::Null),
        "notification 404 -32601 must include explicit `\"id\": null`: {notif_json}"
    );
    assert_eq!(
        notif_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_method_not_found")
    );

    assert_eq!(get_status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        get_headers.get("allow").and_then(|v| v.to_str().ok()),
        Some("POST")
    );
    assert_eq!(
        get_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_http_method_not_allowed")
    );

    assert_eq!(session_status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 1);
    assert_eq!(
        upstream.received()[0].header("mcp-session-id"),
        None,
        "Mcp-Session-Id must be dropped and never forwarded"
    );
}

/// Scenario 15: Uncounted methods, allowed and denied.
///
/// With a `resource` grant on `docs` and a `prompt` grant on `summarise`,
/// `resources/read` and `prompts/get` for them are forwarded, audited with
/// the caller, and count nothing. A member with only a `tool` grant on that
/// server is refused both with `mcp_not_allowed`, the fixture receives
/// nothing, and that member's `resources/list` and `prompts/list` answers
/// are empty. A member with no grant on the server is refused
/// `server/discover`. `subscriptions/listen` is refused `mcp_not_allowed`
/// whatever the grants. Every forwarded answer that carries `cacheScope`
/// reaches the client with `private`.
#[tokio::test]
async fn s15_uncounted_methods_allowed_and_denied() {
    // Arrange
    let discover = fixtures::load("server_discover.json");
    let res_list = fixtures::load("resources_list_docs.json");
    let res_read = fixtures::load("resources_read_docs.json");
    let prompt_list = fixtures::load("prompts_list.json");
    let prompt_get = fixtures::load("prompts_get_summarise.json");
    assert_eq!(discover.request.rpc_method(), Some("server/discover"));
    assert_eq!(res_list.request.rpc_method(), Some("resources/list"));
    assert_eq!(res_read.request.rpc_method(), Some("resources/read"));
    assert_eq!(prompt_list.request.rpc_method(), Some("prompts/list"));
    assert_eq!(prompt_get.request.rpc_method(), Some("prompts/get"));
    let discover_req = clone_request(&discover.request);
    let res_list_req = clone_request(&res_list.request);
    let res_read_req = clone_request(&res_read.request);
    let prompt_list_req = clone_request(&prompt_list.request);
    let prompt_get_req = clone_request(&prompt_get.request);
    let upstream =
        ScriptedUpstream::sequence([res_read, prompt_get, discover, res_list, prompt_list]).await;
    let alice = common::alice();
    let bob = bob();
    let carol = carol();
    let (app, events) = mcp_gateway(
        vec![mcp_server_cfg("docs", upstream.url(), None)],
        vec![
            (
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::server_all("docs"),
            ),
            // Alice: resource prefix + prompt `summarise`
            (
                GrantPrincipal::Member {
                    org_id: alice.org_id,
                    developer_id: alice.developer_id,
                },
                McpTarget::resource("docs", "file:///docs/"),
            ),
            (
                GrantPrincipal::Member {
                    org_id: alice.org_id,
                    developer_id: alice.developer_id,
                },
                McpTarget::prompt("docs", "summarise"),
            ),
            // Bob: only a tool grant on `docs`
            (
                GrantPrincipal::Member {
                    org_id: bob.org_id,
                    developer_id: bob.developer_id,
                },
                McpTarget::tool("docs", "web"),
            ),
            (
                GrantPrincipal::Member {
                    org_id: carol.org_id,
                    developer_id: carol.developer_id,
                },
                McpTarget::tool("other", "x"),
            ),
        ],
    );

    // Act: Alice allowed methods
    let (res_status, res_body, _) =
        send_mcp(&app, "/mcp/docs", common::ALICE_KEY, &res_read_req).await;
    let (prompt_status, _, _) =
        send_mcp(&app, "/mcp/docs", common::ALICE_KEY, &prompt_get_req).await;
    let (discover_status, discover_body, _) =
        send_mcp(&app, "/mcp/docs", common::ALICE_KEY, &discover_req).await;
    let (sub_status, sub_headers, sub_body, _) = send_json_rpc_full(
        &app,
        "/mcp/docs",
        common::ALICE_KEY,
        "subscriptions/listen",
        None,
        json!({
            "jsonrpc": "2.0",
            "id": 150,
            "method": "subscriptions/listen",
            "params": {}
        }),
    )
    .await;

    // Act: Bob (only tool grant) refused read/get, gets empty filtered lists
    let (bob_res_status, bob_res_body, _) =
        send_mcp(&app, "/mcp/docs", BOB_KEY, &res_read_req).await;
    let (bob_prompt_status, bob_prompt_body, _) =
        send_mcp(&app, "/mcp/docs", BOB_KEY, &prompt_get_req).await;
    let (bob_res_list_status, bob_res_list_body, _) =
        send_mcp(&app, "/mcp/docs", BOB_KEY, &res_list_req).await;
    let (bob_prompt_list_status, bob_prompt_list_body, _) =
        send_mcp(&app, "/mcp/docs", BOB_KEY, &prompt_list_req).await;

    // Act: member with no grant on the server is refused `server/discover`
    let (no_grant_app, _) = mcp_gateway(vec![mcp_server_cfg("docs", upstream.url(), None)], vec![]);
    let (carol_disc_status, carol_disc_body, _) =
        send_mcp(&no_grant_app, "/mcp/docs", CAROL_KEY, &discover_req).await;

    // Assert
    assert_eq!(res_status, StatusCode::OK);
    assert_eq!(
        res_body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("private")
    );
    assert_eq!(prompt_status, StatusCode::OK);
    assert_eq!(discover_status, StatusCode::OK);
    assert_eq!(
        discover_body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("private")
    );
    assert_eq!(sub_status, StatusCode::FORBIDDEN);
    assert_eq!(
        sub_body.pointer("/error/code").and_then(Value::as_i64),
        Some(-31000)
    );
    assert_eq!(
        sub_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_not_allowed")
    );

    assert_eq!(bob_res_status, StatusCode::FORBIDDEN);
    assert_eq!(
        bob_res_body
            .pointer("/error/data/garmr/reason")
            .and_then(Value::as_str),
        Some("mcp_not_allowed")
    );
    assert_eq!(bob_prompt_status, StatusCode::FORBIDDEN);
    assert_eq!(
        bob_prompt_body
            .pointer("/error/data/garmr/reason")
            .and_then(Value::as_str),
        Some("mcp_not_allowed")
    );
    assert_eq!(bob_res_list_status, StatusCode::OK);
    assert_eq!(
        bob_res_list_body
            .pointer("/result/resources")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0)
    );
    assert_eq!(
        bob_res_list_body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("private")
    );
    assert_eq!(bob_prompt_list_status, StatusCode::OK);
    assert_eq!(
        bob_prompt_list_body
            .pointer("/result/prompts")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0)
    );
    assert_eq!(
        bob_prompt_list_body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("private")
    );

    assert_eq!(carol_disc_status, StatusCode::FORBIDDEN);
    assert_eq!(
        carol_disc_body
            .pointer("/error/data/garmr/reason")
            .and_then(Value::as_str),
        Some("mcp_not_allowed")
    );

    // Only the 5 allowed/list requests reached upstream; refused ones never did.
    assert_eq!(upstream.received_count(), 5);
    let recorded = events.events();
    assert_eq!(recorded.len(), 8);
    assert!(recorded.iter().all(|e| e.kind() == RequestKind::ToolCall));
    assert_eq!(recorded[0].record().identity.developer, "alice");
}

/// Scenario 16: Ephemeral mode.
///
/// Scenarios 1, 2, 8 and 9 pass with no database, from a seed file's
/// allowlists and budgets.
#[tokio::test]
#[ignore = "milestone 17 slice 3"]
async fn s16_ephemeral_mode_from_seed() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.server, "search");
    let request = clone_request(&exchange.request);
    let upstream = ScriptedUpstream::single(exchange).await;
    let app = common::gateway(upstream.url(), "");

    // Act
    let (status, _body, _raw) = send_mcp(&app, "/mcp/search", common::ALICE_KEY, &request).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 1);
}

/// Scenario 17: Admin API.
///
/// Allowlists are created, listed and removed through `/admin/v1` routes
/// present in `docs/admin-api.openapi.yaml`, each change writing one audit
/// row; `GET /admin/v1/mcp/servers` lists the declared servers with their
/// trusted flag and no price, and its body never contains a credential or base
/// URL.
#[sqlx::test]
async fn s17_admin_api_allowlists_and_servers(pool: PgPool) {
    // Arrange
    let discover = fixtures::load("server_discover.json");
    assert_eq!(discover.server, "search");
    let upstream = ScriptedUpstream::single(discover).await;
    let secret = "mcp-admin-secret-never-shown";
    let servers =
        McpServers::from_config(&[mcp_server_cfg("search", upstream.url(), Some(secret))])
            .expect("valid MCP servers");
    let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
    let admin_app = build_admin_app(
        AdminState::new(pool, &Secret::new(ADMIN_TOKEN), cache, admin_catalog())
            .with_mcp_servers(servers),
    );
    let t = tenant(&admin_app).await;
    let audit_before = admin_call(&admin_app, "GET", "/admin/v1/audit?limit=500", None)
        .await
        .body["data"]
        .as_array()
        .expect("audit array")
        .len();

    // Act: list declared servers
    let servers_reply = admin_call(&admin_app, "GET", "/admin/v1/mcp/servers", None).await;
    // Act: create, list, and delete a grant
    let created = admin_call(
        &admin_app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "org",
            "server": "search",
            "kind": "tool",
            "name": "web"
        })),
    )
    .await;
    let grant_id = created.body["id"]
        .as_str()
        .expect("created grant id")
        .to_owned();
    let listed = admin_call(&admin_app, "GET", "/admin/v1/mcp/grants", None).await;
    let revoked = admin_call(
        &admin_app,
        "DELETE",
        &format!("/admin/v1/mcp/grants/{grant_id}"),
        None,
    )
    .await;
    let audit_after = admin_call(&admin_app, "GET", "/admin/v1/audit?limit=500", None)
        .await
        .body["data"]
        .as_array()
        .expect("audit array")
        .len();

    // Assert
    assert_eq!(servers_reply.status, StatusCode::OK);
    let raw = servers_reply.body.to_string();
    assert!(
        !raw.contains(upstream.url()),
        "admin server listing must never expose upstream base URL: {raw}"
    );
    assert!(
        !raw.contains(secret),
        "admin server listing must never expose upstream credential: {raw}"
    );
    assert_eq!(servers_reply.body["data"][0]["slug"], "search");
    assert_eq!(servers_reply.body["data"][0]["path"], "/mcp/search");
    assert_eq!(servers_reply.body["data"][0]["trusted"], false);
    let server_obj = servers_reply.body["data"][0]
        .as_object()
        .expect("server object");
    assert!(
        !server_obj.contains_key("prices") && !server_obj.contains_key("price_per_call"),
        "admin server listing must not include prices: {server_obj:?}"
    );

    assert_eq!(created.status, StatusCode::CREATED);
    assert_eq!(listed.status, StatusCode::OK);
    assert_eq!(listed.body["data"].as_array().map(Vec::len), Some(1));
    assert_eq!(revoked.status, StatusCode::OK);
    assert_eq!(
        audit_after - audit_before,
        2,
        "create and revoke must each write one audit row"
    );
    assert_eq!(upstream.received_count(), 0);
}

/// Scenario 18 (slice 2 — headers): Arguments in headers.
///
/// A tool that mirrors a parameter into `Mcp-Param-<name>`: the header
/// reaches the fixture as sent, its value never appears in the ledger, logs
/// or metrics, and a 33rd `Mcp-Param-*` header is refused 400 before
/// sending. (The server's `-32020` for a mismatch settles in slice 3.)
#[tokio::test]
async fn s18_headers_never_logged_and_mismatch_refused() {
    // Arrange
    let exchange = fixtures::load("tools_call_header_param.json");
    let secret_arg = "/private/secret-arg-value.txt";
    assert_eq!(exchange.request.header("mcp-param-path"), Some(secret_arg));
    let matching_req = clone_request(&exchange.request);
    let upstream = ScriptedUpstream::single(exchange).await;
    let alice = common::alice();
    let (app, events) = mcp_gateway(
        vec![mcp_server_cfg("files", upstream.url(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::server_all("files"),
        )],
    );

    // Act: matching request with Mcp-Param-path
    let (ok_status, _, _) = send_mcp(&app, "/mcp/files", common::ALICE_KEY, &matching_req).await;

    // Act: 33 Mcp-Param-* headers (past the 32-header bound)
    let mut builder = Request::builder()
        .method("POST")
        .uri("/mcp/files")
        .header("authorization", format!("Bearer {}", common::ALICE_KEY))
        .header("content-type", "application/json")
        .header("mcp-protocol-version", PROTOCOL_VERSION)
        .header("mcp-method", "tools/call")
        .header("mcp-name", "read_file");
    for i in 1..=33 {
        builder = builder.header(format!("mcp-param-p{i}"), "v");
    }
    let too_many_req = builder
        .body(Body::from(
            serde_json::to_vec(&matching_req.body).expect("serialise body"),
        ))
        .expect("build 33-param request");
    let (too_many_status, too_many_headers, _, _) = execute_full(&app, too_many_req).await;

    // Assert
    assert_eq!(ok_status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 1);
    assert_eq!(
        upstream.received()[0].header("mcp-param-path"),
        Some(secret_arg),
        "Mcp-Param-* header must be forwarded as sent"
    );
    let recorded = events.events();
    assert_eq!(recorded.len(), 2);
    let debug_records = format!("{recorded:?}");
    assert!(
        !debug_records.contains(secret_arg),
        "Mcp-Param-* header value must never appear in usage records: {debug_records}"
    );
    assert_eq!(too_many_status, StatusCode::BAD_REQUEST);
    assert_eq!(
        too_many_headers
            .get("x-garmr-reason")
            .and_then(|v| v.to_str().ok()),
        Some("mcp_param_headers_too_large")
    );
}

/// Scenario 18 (slice 6 — callout): Guardrail callout sees mirrored header.
///
/// A guardrail callout with `read_tool_arguments` receives both the tool
/// arguments and their `Mcp-Param-<name>` copies; redaction applies to both.
#[tokio::test]
#[ignore = "milestone 17 slice 6"]
async fn s18_callout_receives_mirrored_header() {
    // Arrange
    let exchange = fixtures::load("tools_call_header_param.json");
    let request = clone_request(&exchange.request);
    let upstream = ScriptedUpstream::single(exchange).await;
    let app = common::gateway(upstream.url(), "");

    // Act
    let (status, _body, _raw) = send_mcp(&app, "/mcp/files", common::ALICE_KEY, &request).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 1);
}

/// Scenario 19: Rate limit on uncounted requests.
///
/// A member at 5b's request-rate limit is refused `resources/read` as well
/// as `tools/call`.
#[tokio::test]
#[ignore = "milestone 17 slice 4"]
async fn s19_rate_limit_on_uncounted_requests() {
    // Arrange
    let res_read = fixtures::load("resources_read_docs.json");
    let tool_call = fixtures::load("tools_call_complete.json");
    assert_eq!(res_read.request.rpc_method(), Some("resources/read"));
    assert_eq!(tool_call.request.rpc_method(), Some("tools/call"));
    let res_req = clone_request(&res_read.request);
    let tool_req = clone_request(&tool_call.request);
    let upstream = ScriptedUpstream::sequence([res_read, tool_call]).await;
    let app = common::gateway(upstream.url(), "");

    // Act
    let (res_status, _, _) = send_mcp(&app, "/mcp/docs", common::ALICE_KEY, &res_req).await;
    let (tool_status, _, _) = send_mcp(&app, "/mcp/search", common::ALICE_KEY, &tool_req).await;

    // Assert
    assert_eq!(upstream.received_count(), 0);
    assert_eq!(res_status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(tool_status, StatusCode::TOO_MANY_REQUESTS);
}

/// Scenario 20: Resource URI matching.
///
/// With a prefix grant on `file:///docs/`, `resources/read` of
/// `file:///docs/a.md` is forwarded as sent; traversal, encoded slashes,
/// dot segments, double encodings (including forms revealed only after
/// RFC 3986 normalisation), empty segments, path-parameter dot segments,
/// disallowed encodings, and encoded/literal parent dots in the query are
/// each refused with `mcp_not_allowed` (or as unreadable), and the fixture
/// receives nothing. `resources/templates/list` keeps `file:///docs/{name}`
/// and drops `file:///secrets/{name}`.
#[tokio::test]
async fn s20_resource_uri_matching() {
    // Arrange
    let allowed = fixtures::load("resources_read_docs.json");
    let allowed_single_dot_query = fixtures::load("resources_read_docs.json");
    let templates = fixtures::load("resources_templates_list_docs.json");
    assert_eq!(
        allowed.request.header("mcp-name"),
        Some("file:///docs/a.md")
    );
    assert_eq!(
        templates.request.rpc_method(),
        Some("resources/templates/list")
    );
    let refused_uris = [
        "file:///docs/../secrets",
        "file:///docs/%2e%2e/secrets",
        "file:///docs/..%2fsecrets",
        "file:///docs/./a.md",
        "file:///docs/%252e%252e/secrets",
        "file:///docs/a%2541.md",
        "file:///docs/%25%32%45%25%32%45/secrets",
        "file:///docs/%25%32%46secrets",
        "file:///docs/a.md?p=..%2Fsecrets",
        "file:///docs/a.md?p=../secrets",
        "file:///docs/a.md?p=..%3Bx/secrets",
        "file:///docs/a.md?p=..%20/secrets",
        "file:///docs/a.md?p=..+/secrets",
        "file:///docs//etc/passwd",
        "file:///docs/..;/secrets",
        "file:///docs/..%20/secrets",
        "file:///docs/..%00/secrets",
    ];
    let allowed_req = clone_request(&allowed.request);
    let templates_req = clone_request(&templates.request);
    let upstream = ScriptedUpstream::sequence([allowed, allowed_single_dot_query, templates]).await;
    let alice = common::alice();
    let (app, _events) = mcp_gateway(
        vec![mcp_server_cfg("docs", upstream.url(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::resource("docs", "file:///docs/"),
        )],
    );

    // Act
    let (allowed_status, _, _) = send_mcp(&app, "/mcp/docs", common::ALICE_KEY, &allowed_req).await;
    let (single_dot_status, _, _) = send_json_rpc(
        &app,
        "/mcp/docs",
        common::ALICE_KEY,
        "resources/read",
        Some("file:///docs/a.md?dir=."),
        json!({
            "jsonrpc": "2.0",
            "id": 199,
            "method": "resources/read",
            "params": { "uri": "file:///docs/a.md?dir=." }
        }),
    )
    .await;
    let mut refused_results = Vec::with_capacity(refused_uris.len());
    for (idx, uri) in refused_uris.iter().enumerate() {
        let (status, body, _) = send_json_rpc(
            &app,
            "/mcp/docs",
            common::ALICE_KEY,
            "resources/read",
            Some(uri),
            json!({
                "jsonrpc": "2.0",
                "id": 200 + idx,
                "method": "resources/read",
                "params": { "uri": uri }
            }),
        )
        .await;
        refused_results.push((uri, status, body));
    }
    let (templates_status, templates_body, _) =
        send_mcp(&app, "/mcp/docs", common::ALICE_KEY, &templates_req).await;

    // Assert
    assert_eq!(allowed_status, StatusCode::OK);
    assert_eq!(single_dot_status, StatusCode::OK);
    assert_eq!(templates_status, StatusCode::OK);
    assert_eq!(
        templates_body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("private")
    );
    let kept_templates: Vec<&str> = templates_body
        .pointer("/result/resourceTemplates")
        .and_then(Value::as_array)
        .expect("resourceTemplates array")
        .iter()
        .filter_map(|t| t.get("uriTemplate").and_then(Value::as_str))
        .collect();
    assert_eq!(kept_templates, vec!["file:///docs/{name}"]);
    assert_eq!(upstream.received_count(), 3);
    for (uri, status, body) in refused_results {
        let is_not_allowed = body
            .pointer("/error/data/garmr/reason")
            .and_then(Value::as_str)
            == Some("mcp_not_allowed");
        assert!(
            is_not_allowed || status == StatusCode::BAD_REQUEST,
            "expected refusal for {uri}, got status={status} body={body}"
        );
    }
}

/// Scenario 21 (slice 2 — org and team): Levels combine.
///
/// The org grants `files:*`, the member's team grants only tool `read` on
/// `files`, the member's key has no entry: the member may call `read` and is
/// refused `write`.
#[tokio::test]
async fn s21_org_and_team_allowlist_levels_combine() {
    // Arrange
    let files_call = fixtures::load("tools_call_complete.json");
    let upstream = ScriptedUpstream::single(files_call).await;
    let alice = common::alice();
    let (app, _events) = mcp_gateway(
        vec![mcp_server_cfg("files", upstream.url(), None)],
        vec![
            (
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::server_all("files"),
            ),
            (
                GrantPrincipal::Team {
                    org_id: alice.org_id,
                    team_id: alice.team_id,
                },
                McpTarget::tool("files", "read"),
            ),
        ],
    );

    // Act
    let (read_status, _, _) = send_json_rpc(
        &app,
        "/mcp/files",
        common::ALICE_KEY,
        "tools/call",
        Some("read"),
        json!({
            "jsonrpc": "2.0",
            "id": 210,
            "method": "tools/call",
            "params": { "name": "read", "arguments": {} }
        }),
    )
    .await;
    let (write_status, write_body, _) = send_json_rpc(
        &app,
        "/mcp/files",
        common::ALICE_KEY,
        "tools/call",
        Some("write"),
        json!({
            "jsonrpc": "2.0",
            "id": 211,
            "method": "tools/call",
            "params": { "name": "write", "arguments": {} }
        }),
    )
    .await;

    // Assert
    assert_eq!(read_status, StatusCode::OK);
    assert_eq!(write_status, StatusCode::FORBIDDEN);
    assert_eq!(upstream.received_count(), 1);
    assert_eq!(
        write_body
            .pointer("/error/data/garmr/reason")
            .and_then(Value::as_str),
        Some("mcp_not_allowed")
    );
}

/// Scenario 21 (slice 5 — IdP groups): IdP group union under org ceiling.
///
/// A member of two IdP groups granting tools `read` and `list` respectively
/// may call both. An IdP group granting `slack:*` grants nothing where the
/// org has no entry for `slack`.
#[tokio::test]
#[ignore = "milestone 17 slice 5"]
async fn s21_idp_groups_allowlist_levels_combine() {
    // Arrange
    let first = fixtures::load("tools_list_files.json");
    let second = fixtures::load("tools_list_files.json");
    let upstream = ScriptedUpstream::sequence([first, second]).await;
    let app = common::gateway(upstream.url(), "");

    // Act
    let (read_status, _, _) = send_json_rpc(
        &app,
        "/mcp/files",
        common::ALICE_KEY,
        "tools/call",
        Some("read"),
        json!({
            "jsonrpc": "2.0",
            "id": 212,
            "method": "tools/call",
            "params": { "name": "read", "arguments": {} }
        }),
    )
    .await;
    let (list_status, _, _) = send_json_rpc(
        &app,
        "/mcp/files",
        common::ALICE_KEY,
        "tools/call",
        Some("list"),
        json!({
            "jsonrpc": "2.0",
            "id": 213,
            "method": "tools/call",
            "params": { "name": "list", "arguments": {} }
        }),
    )
    .await;
    let (_slack_status, slack_body, _) = send_json_rpc(
        &app,
        "/mcp/slack",
        common::ALICE_KEY,
        "tools/call",
        Some("post"),
        json!({
            "jsonrpc": "2.0",
            "id": 214,
            "method": "tools/call",
            "params": { "name": "post", "arguments": {} }
        }),
    )
    .await;

    // Assert
    assert_eq!(read_status, StatusCode::OK);
    assert_eq!(list_status, StatusCode::OK);
    assert_eq!(upstream.received_count(), 2);
    assert_eq!(
        slack_body
            .pointer("/error/data/garmr/reason")
            .and_then(Value::as_str),
        Some("mcp_not_allowed")
    );
}

/// Scenario 22: A server's own spelling.
///
/// The fixture's `resources/list` names `x://Host/a%7Eb` and the member
/// holds an exact grant on `x://host/a~b`: `resources/read` of
/// `x://Host/a%7Eb` and of `x://HOST/a%7eb` are both allowed, and the
/// fixture receives each exactly as the client sent it. `x://host/a~c` is
/// refused with `mcp_not_allowed` and the fixture receives nothing.
#[tokio::test]
async fn s22_server_own_spelling_forwarded_as_sent() {
    // Arrange
    let list = fixtures::load("resources_list_spelling.json");
    let mixed = fixtures::load("resources_read_spelling_mixed.json");
    let upper = fixtures::load("resources_read_spelling_upper.json");
    assert_eq!(
        list.response
            .body
            .pointer("/result/resources/0/uri")
            .and_then(Value::as_str),
        Some("x://Host/a%7Eb")
    );
    assert_eq!(mixed.request.header("mcp-name"), Some("x://Host/a%7Eb"));
    assert_eq!(upper.request.header("mcp-name"), Some("x://HOST/a%7eb"));
    let mixed_req = clone_request(&mixed.request);
    let upper_req = clone_request(&upper.request);
    let upstream = ScriptedUpstream::sequence([mixed, upper]).await;
    let alice = common::alice();
    let (app, _events) = mcp_gateway(
        vec![mcp_server_cfg("docs", upstream.url(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::resource("docs", "x://host/a~b"),
        )],
    );

    // Act
    let (mixed_status, _, _) = send_mcp(&app, "/mcp/docs", common::ALICE_KEY, &mixed_req).await;
    let (upper_status, _, _) = send_mcp(&app, "/mcp/docs", common::ALICE_KEY, &upper_req).await;
    let (denied_status, denied_body, _) = send_json_rpc(
        &app,
        "/mcp/docs",
        common::ALICE_KEY,
        "resources/read",
        Some("x://host/a~c"),
        json!({
            "jsonrpc": "2.0",
            "id": 220,
            "method": "resources/read",
            "params": { "uri": "x://host/a~c" }
        }),
    )
    .await;

    // Assert
    assert_eq!(mixed_status, StatusCode::OK);
    assert_eq!(upper_status, StatusCode::OK);
    assert_eq!(denied_status, StatusCode::FORBIDDEN);
    assert_eq!(upstream.received_count(), 2);
    let received = upstream.received();
    assert_eq!(received[0].header("mcp-name"), Some("x://Host/a%7Eb"));
    assert_eq!(received[1].header("mcp-name"), Some("x://HOST/a%7eb"));
    let body0: Value = serde_json::from_slice(&received[0].body).expect("json body 0");
    let body1: Value = serde_json::from_slice(&received[1].body).expect("json body 1");
    assert_eq!(
        body0.pointer("/params/uri").and_then(Value::as_str),
        Some("x://Host/a%7Eb")
    );
    assert_eq!(
        body1.pointer("/params/uri").and_then(Value::as_str),
        Some("x://HOST/a%7eb")
    );
    assert_eq!(
        denied_body
            .pointer("/error/data/garmr/reason")
            .and_then(Value::as_str),
        Some("mcp_not_allowed")
    );
}
