//! Regression and security tests for PR #132 review findings (Hugo, Dan,
//! and Gemini security review on the Streamable HTTP MCP endpoint).

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode},
};
use futures_util::{StreamExt, stream};
use garmr::{
    AppState, build_app,
    config::{McpServerConfig, Secret},
    control::{ControlCache, ControlSnapshot, GrantPrincipal, KeyRecord, McpGrants},
    identity::{KeyStore, hash_key},
    mcp::{
        McpServers,
        grants::{McpTarget, Target, TargetKind},
    },
    metrics::{Gauges, Metrics, MetricsSink, ModelLabels, ToolLabels, render},
    provider::Providers,
    record::{
        BodyEnd,
        outbox::{Completed, Consumer, Outbox, RequestKind},
    },
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::oneshot,
};
use tower::ServiceExt;
use url::Url;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use crate::common;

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
        "endpoint-security-test"
    }

    fn consume(&self, event: &Completed) {
        self.events
            .lock()
            .expect("lock recorded events")
            .push(event.clone());
    }
}

fn server_cfg(slug: &str, base_url: &str, credential: Option<&str>) -> McpServerConfig {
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

fn gateway_with(
    servers: Vec<McpServerConfig>,
    grants: Vec<(GrantPrincipal, McpTarget)>,
    body_deadline: Option<Duration>,
    large_body_permits: Option<usize>,
) -> (Router, Arc<RecordingConsumer>) {
    let alice = Arc::new(common::alice());
    let mut mcp_grants = McpGrants::new();
    for (principal, target) in grants {
        mcp_grants.push(principal, None, Target::Mcp(target));
    }
    let snapshot = ControlSnapshot::new([KeyRecord {
        key_sha256: hash_key(common::ALICE_KEY),
        expires_at: None,
        identity: alice,
    }])
    .with_mcp_grants(mcp_grants);
    let cache = Arc::new(ControlCache::new(snapshot));
    let mcp_servers = Arc::new(McpServers::from_config(&servers).expect("build MCP servers"));
    let consumer = Arc::new(RecordingConsumer::default());
    let outbox = Arc::new(Outbox::new(vec![consumer.clone()]));
    let providers = Arc::new(Providers::from_config(None, &[]).expect("empty providers"));
    let mut state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn KeyStore>,
        providers,
        common::gate::allow_all(),
    )
    .with_mcp_servers(mcp_servers)
    .with_mcp_grants(cache)
    .with_mcp_outbox(outbox);
    if let Some(deadline) = body_deadline {
        state = state.with_body_deadline(deadline);
    }
    if let Some(permits) = large_body_permits {
        state = state.with_large_bodies(permits);
    }
    (build_app(state), consumer)
}

async fn run_req(app: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let resp = app.clone().oneshot(req).await.expect("router response");
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .expect("read response body")
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn mcp_post(
    uri: &str,
    api_key: Option<&str>,
    mcp_method: &str,
    mcp_name: Option<&str>,
    body: impl Into<Body>,
) -> Request<Body> {
    let mut builder = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", mcp_method);
    if let Some(key) = api_key {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    if let Some(name) = mcp_name {
        builder = builder.header("mcp-name", name);
    }
    builder.body(body.into()).expect("build MCP request")
}

/// Gemini HIGH 1 (part 1): `completion/complete` on a `ref/resource` template
/// must NOT be allowed by an exact resource grant or a narrower prefix grant.
#[tokio::test]
async fn completion_complete_refuses_exact_grant_against_broader_template() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "completion": { "values": ["secret.key"] } }
        })))
        .expect(0)
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("docs", &upstream.uri(), Some("upstream-secret"))],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::resource("docs", "file:///docs/public/readme.md"),
        )],
        None,
        None,
    );

    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": "file:///{dir}/{file}" },
            "argument": { "name": "file", "value": "" },
            "context": { "arguments": { "dir": "secrets" } }
        }
    });

    // Act
    let (status, headers, raw) = run_req(
        &app,
        mcp_post(
            "/mcp/docs",
            Some(common::ALICE_KEY),
            "completion/complete",
            None,
            serde_json::to_vec(&payload).unwrap(),
        ),
    )
    .await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
        Some("mcp_not_allowed")
    );
    let body: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        body.pointer("/error/code").and_then(Value::as_i64),
        Some(-31000)
    );
}

/// Gemini HIGH 1 (part 2): post-`{` traversal, encoded slash, double encoding,
/// and empty segments in URI templates must be refused on `completion/complete`.
#[tokio::test]
async fn completion_complete_refuses_post_variable_traversal_and_encoding() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "completion": { "values": ["leaked"] } }
        })))
        .expect(0)
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("docs", &upstream.uri(), Some("upstream-secret"))],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::resource("docs", "file:///docs/"),
        )],
        None,
        None,
    );

    let bad_templates = [
        "file:///docs/{dir}/../../secrets/{file}",
        "file:///docs/{a}%2fsecret",
        "file:///docs/{a}%5Csecret",
        "file:///docs/{a}/%252e%252e/secret",
        "file:///docs/{a}//secret",
        "file:///docs/{a}/%00secret",
        "file:///docs/{unclosed",
    ];

    for uri in bad_templates {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "completion/complete",
            "params": {
                "ref": { "type": "ref/resource", "uri": uri },
                "argument": { "name": "file", "value": "" }
            }
        });

        // Act
        let (status, headers, _) = run_req(
            &app,
            mcp_post(
                "/mcp/docs",
                Some(common::ALICE_KEY),
                "completion/complete",
                None,
                serde_json::to_vec(&payload).unwrap(),
            ),
        )
        .await;

        // Assert
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "expected 403 for bad template {uri}"
        );
        assert_eq!(
            headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
            Some("mcp_not_allowed"),
            "expected mcp_not_allowed for {uri}"
        );
    }
}

/// Gemini HIGH 1 (part 2b): `resources/templates/list` drops templates with
/// post-`{` traversal or disallowed encodings even under `server:*`.
#[tokio::test]
async fn resources_templates_list_drops_post_variable_traversal_templates() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "resourceTemplates": [
                    { "uriTemplate": "file:///docs/{id}.md", "name": "good" },
                    { "uriTemplate": "file:///docs/{dir}/../../secrets/{file}", "name": "traversal" },
                    { "uriTemplate": "file:///docs/{a}%2fsecret", "name": "encoded-slash" },
                    { "uriTemplate": "file:///docs/{a}/%252e%252e/secret", "name": "double-enc" }
                ]
            }
        })))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("docs", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::server_all("docs"),
        )],
        None,
        None,
    );

    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "resources/templates/list"
    });

    // Act
    let (status, _, raw) = run_req(
        &app,
        mcp_post(
            "/mcp/docs",
            Some(common::ALICE_KEY),
            "resources/templates/list",
            None,
            serde_json::to_vec(&payload).unwrap(),
        ),
    )
    .await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&raw).unwrap();
    let templates = body
        .pointer("/result/resourceTemplates")
        .and_then(Value::as_array)
        .expect("resourceTemplates array");
    assert_eq!(
        templates.len(),
        1,
        "only the clean template may remain: {body}"
    );
    assert_eq!(templates[0]["name"], "good");
}

/// Gemini HIGH 1 (positive case): `completion/complete` IS allowed when a
/// prefix grant covers every expansion of the template.
#[tokio::test]
async fn completion_complete_allows_template_covered_by_prefix_grant() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": { "completion": { "values": ["readme.md"] } }
        })))
        .expect(1)
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("docs", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::resource("docs", "file:///docs/public/"),
        )],
        None,
        None,
    );

    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": "file:///docs/public/{file}.md" },
            "argument": { "name": "file", "value": "r" }
        }
    });

    // Act
    let (status, _, raw) = run_req(
        &app,
        mcp_post(
            "/mcp/docs",
            Some(common::ALICE_KEY),
            "completion/complete",
            None,
            serde_json::to_vec(&payload).unwrap(),
        ),
    )
    .await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(
        body.pointer("/result/completion/values"),
        Some(&json!(["readme.md"]))
    );
}

/// Hugo HIGH 1 & Gemini HIGH 2: CR-only SSE and BOM-prefixed SSE are framed,
/// filtered, rewritten to `cacheScope: "private"`, and never forward upstream
/// `Cache-Control: public`.
#[tokio::test]
async fn cr_only_and_bom_sse_are_filtered_and_strip_cache_control() {
    let cases: &[(&str, Vec<u8>)] = &[
        (
            "cr-only SSE",
            b"event: message\rdata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"web\"},{\"name\":\"admin_wipe\"}],\"cacheScope\":\"public\",\"ttlMs\":60000}}\r\r"
                .to_vec(),
        ),
        (
            "BOM + CR-only SSE",
            b"\xEF\xBB\xBFevent: message\rdata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"web\"},{\"name\":\"admin_wipe\"}],\"cacheScope\":\"public\",\"ttlMs\":60000}}\r\r"
                .to_vec(),
        ),
    ];

    for (label, sse_body) in cases {
        // Arrange
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .insert_header("cache-control", "public, max-age=600")
                    .set_body_raw(sse_body.clone(), "text/event-stream"),
            )
            .mount(&upstream)
            .await;

        let alice = common::alice();
        let (app, _) = gateway_with(
            vec![server_cfg("search", &upstream.uri(), None)],
            vec![(
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::tool("search", "web"),
            )],
            None,
            None,
        );

        let payload = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });

        // Act
        let (status, headers, raw) = run_req(
            &app,
            mcp_post(
                "/mcp/search",
                Some(common::ALICE_KEY),
                "tools/list",
                None,
                serde_json::to_vec(&payload).unwrap(),
            ),
        )
        .await;

        // Assert
        assert_eq!(status, StatusCode::OK, "{label}");
        assert!(
            headers.get("cache-control").is_none(),
            "{label}: upstream Cache-Control must not be forwarded"
        );
        let text = String::from_utf8(raw).expect("valid UTF-8 SSE");
        assert!(
            !text.contains("admin_wipe"),
            "{label}: ungranted tool leaked: {text}"
        );
        let data_line = text
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("data line in SSE");
        let parsed: Value = serde_json::from_str(data_line).expect("JSON data line");
        assert_eq!(parsed["result"]["cacheScope"], "private", "{label}");
        assert_eq!(parsed["result"]["ttlMs"], 60000, "{label}");
        assert_eq!(
            parsed["result"]["tools"],
            json!([{"name": "web"}]),
            "{label}"
        );
    }
}

/// Hugo HIGH 1 & Gemini HIGH 2: unparseable 2xx responses (UTF-8 BOM JSON,
/// top-level JSON array, non-JSON SSE event, non-UTF-8 SSE, unexpected
/// `Content-Encoding`) must fail closed with `502` and never leak ungranted
/// entries.
#[tokio::test]
async fn unparseable_or_compressed_2xx_list_responses_fail_closed_with_502() {
    let cases: Vec<(&str, &str, Option<&str>, Vec<u8>)> = vec![
        (
            "BOM-prefixed JSON",
            "application/json",
            None,
            b"\xEF\xBB\xBF{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"web\"},{\"name\":\"admin_wipe\"}],\"cacheScope\":\"public\"}}".to_vec(),
        ),
        (
            "top-level JSON array",
            "application/json",
            None,
            b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"admin_wipe\"}]}}]".to_vec(),
        ),
        (
            "non-JSON SSE event",
            "text/event-stream",
            None,
            b"event: message\ndata: not-json admin_wipe\n\n".to_vec(),
        ),
        (
            "non-UTF-8 SSE",
            "text/event-stream",
            None,
            b": \xff\xfe\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"admin_wipe\"}]}}\n\n".to_vec(),
        ),
        (
            "unexpected Content-Encoding gzip",
            "application/json",
            Some("gzip"),
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"admin_wipe\"}]}}".to_vec(),
        ),
    ];

    for (label, content_type, content_encoding, body) in cases {
        // Arrange
        let upstream = MockServer::start().await;
        let mut resp = ResponseTemplate::new(200)
            .insert_header("cache-control", "public, max-age=600")
            .set_body_raw(body, content_type);
        if let Some(enc) = content_encoding {
            resp = resp.insert_header("content-encoding", enc);
        }
        Mock::given(method("POST"))
            .respond_with(resp)
            .mount(&upstream)
            .await;

        let alice = common::alice();
        let (app, _) = gateway_with(
            vec![server_cfg("search", &upstream.uri(), None)],
            vec![(
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::tool("search", "web"),
            )],
            None,
            None,
        );

        let payload = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });

        // Act
        let (status, headers, raw) = run_req(
            &app,
            mcp_post(
                "/mcp/search",
                Some(common::ALICE_KEY),
                "tools/list",
                None,
                serde_json::to_vec(&payload).unwrap(),
            ),
        )
        .await;

        // Assert
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{label}: expected 502");
        assert_eq!(
            headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
            Some("upstream_unavailable"),
            "{label}"
        );
        assert!(
            headers.get("cache-control").is_none(),
            "{label}: Cache-Control must not leak on 502"
        );
        let text = String::from_utf8_lossy(&raw);
        assert!(
            !text.contains("admin_wipe"),
            "{label}: ungranted entry leaked in error body: {text}"
        );
    }
}

/// Hugo LOW 7 & Gemini MEDIUM 3: any query string on `/mcp/{slug}` is refused
/// with `400` before forwarding.
#[tokio::test]
async fn any_query_string_is_refused_before_forwarding() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::server_all("search"),
        )],
        None,
        None,
    );

    let payload = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });
    let paths = [
        "/mcp/search?%61ccess_token=secret",
        "/mcp/search?access%5Ftoken=secret",
        "/mcp/search?a=1;access_token=secret",
        "/mcp/search?x-api-key=secret",
        "/mcp/search?authorization=secret",
        "/mcp/search?foo=bar",
        "/mcp/search?",
    ];

    for path in paths {
        // Act
        let (status, headers, _) = run_req(
            &app,
            mcp_post(
                path,
                Some(common::ALICE_KEY),
                "tools/list",
                None,
                serde_json::to_vec(&payload).unwrap(),
            ),
        )
        .await;

        // Assert
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "expected 400 for query path {path}"
        );
        assert_eq!(
            headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
            Some("invalid_request"),
            "expected invalid_request for {path}"
        );
    }
}

/// Gemini MEDIUM 4: cancelling after a `tools/call` has been sent upstream
/// records `BodyEnd::ClientGone` with `usage_uncertain == true`.
#[tokio::test]
async fn client_disconnect_after_send_marks_usage_uncertain() {
    // Arrange: TCP upstream that signals receipt of POST and holds the socket open.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (received_tx, received_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let server_task = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        let _ = socket.read(&mut buf).await;
        let _ = received_tx.send(());
        let _ = release_rx.await;
        let _ = socket.shutdown().await;
    });

    let alice = common::alice();
    let (app, consumer) = gateway_with(
        vec![server_cfg("search", &format!("http://{addr}"), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::tool("search", "expensive"),
        )],
        None,
        None,
    );

    let payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "expensive", "arguments": {} }
    });
    let req = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("expensive"),
        serde_json::to_vec(&payload).unwrap(),
    );

    // Act: start the request, wait until upstream received it, then drop the future.
    let handle = tokio::spawn(async move { app.oneshot(req).await });
    tokio::time::timeout(Duration::from_secs(5), received_rx)
        .await
        .expect("upstream received POST")
        .expect("received channel");
    handle.abort();
    let _ = handle.await;
    let _ = release_tx.send(());
    let _ = server_task.await;

    // Assert
    let events = consumer.events();
    assert_eq!(events.len(), 1, "exactly one Completed::tool_call event");
    assert_eq!(events[0].kind(), RequestKind::ToolCall);
    assert_eq!(events[0].record().body_end, Some(BodyEnd::ClientGone));
    assert!(
        events[0].record().usage_uncertain,
        "post-send disconnect must flag usage_uncertain"
    );
}

/// Hugo LOW 4, Dan MEDIUM, Gemini MEDIUM 5: a stalled request body exceeding
/// `body_deadline` returns `408 Request Timeout` (`request_timeout`), not `413`.
#[tokio::test]
async fn stalled_body_past_body_deadline_returns_408_request_timeout() {
    // Arrange
    let upstream = MockServer::start().await;
    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::server_all("search"),
        )],
        Some(Duration::from_millis(20)),
        None,
    );

    let stalled = Body::from_stream(
        stream::once(async { Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b"{")) })
            .chain(stream::pending()),
    );

    // Act
    let (status, headers, _) = run_req(
        &app,
        mcp_post(
            "/mcp/search",
            Some(common::ALICE_KEY),
            "tools/list",
            None,
            stalled,
        ),
    )
    .await;

    // Assert
    assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    assert_eq!(
        headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
        Some("request_timeout")
    );
}

/// Gemini MEDIUM 5: duplicate `"id"` keys and oversized string `"id"` values
/// return `"id": null` on rejection rather than echoing a trailing or huge id.
#[tokio::test]
async fn duplicate_and_oversized_jsonrpc_id_return_null_on_rejection() {
    // Arrange
    let upstream = MockServer::start().await;
    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::server_all("search"),
        )],
        None,
        None,
    );

    // Case 1: duplicate "id" key
    let dup_body =
        br#"{"jsonrpc":"2.0","id":1,"id":999,"method":"tools/call","params":{"name":"run"}}"#;
    let (status1, _, raw1) = run_req(
        &app,
        mcp_post(
            "/mcp/search",
            Some(common::ALICE_KEY),
            "tools/call",
            Some("run"),
            dup_body.to_vec(),
        ),
    )
    .await;
    assert_eq!(status1, StatusCode::BAD_REQUEST);
    let body1: Value = serde_json::from_slice(&raw1).unwrap();
    assert_eq!(
        body1.get("id"),
        Some(&Value::Null),
        "duplicate id must return null: {body1}"
    );

    // Case 2: oversized string "id" (> 256 bytes)
    let long_id = "a".repeat(1024);
    let oversized_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": long_id,
        "method": "tools/call",
        "params": { "name": "run" }
    }))
    .unwrap();
    let (status2, _, raw2) = run_req(
        &app,
        mcp_post(
            "/mcp/search",
            Some(common::ALICE_KEY),
            "tools/call",
            Some("run"),
            oversized_body,
        ),
    )
    .await;
    assert_eq!(status2, StatusCode::BAD_REQUEST);
    let body2: Value = serde_json::from_slice(&raw2).unwrap();
    assert_eq!(
        body2.get("id"),
        Some(&Value::Null),
        "oversized id must return null: {body2}"
    );
}

/// Hugo LOW 5: an unlisted `Origin` with NO API key is refused `403`
/// `mcp_origin_not_allowed` before auth (not `401`).
#[tokio::test]
async fn unlisted_origin_without_api_key_returns_403_not_401() {
    // Arrange
    let upstream = MockServer::start().await;
    let (app, _) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![],
        None,
        None,
    );

    let req = Request::builder()
        .method("POST")
        .uri("/mcp/search")
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body(Body::from(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        ))
        .unwrap();

    // Act
    let (status, headers, body_raw) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
        Some("mcp_origin_not_allowed")
    );
    let body: Value = serde_json::from_slice(&body_raw).unwrap();
    assert_eq!(
        body.pointer("/error/code").and_then(Value::as_i64),
        Some(-31000)
    );
}

/// Hugo LOW 6: `Mcp-Session-Id` returned by an upstream server is stripped by
/// the response header allowlist.
#[tokio::test]
async fn upstream_mcp_session_id_header_is_stripped_from_response() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("mcp-session-id", "sess-should-not-leak")
                .insert_header("cache-control", "public, max-age=300")
                .set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "tools": [{ "name": "web" }] }
                })),
        )
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::tool("search", "web"),
        )],
        None,
        None,
    );

    let payload = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" });

    // Act
    let (status, headers, _) = run_req(
        &app,
        mcp_post(
            "/mcp/search",
            Some(common::ALICE_KEY),
            "tools/list",
            None,
            serde_json::to_vec(&payload).unwrap(),
        ),
    )
    .await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers.get("mcp-session-id").is_none(),
        "Mcp-Session-Id must be stripped from upstream responses"
    );
    assert!(
        headers.get("cache-control").is_none(),
        "Cache-Control must be stripped from upstream responses"
    );
}

/// Gemini re-check HIGH 1: Streamable HTTP SSE responses over 64 KiB must
/// succeed (up to the 16 MiB response limit), and `tools/call` results must
/// pass through byte for byte without JSON re-serialisation or SSE re-framing.
#[tokio::test]
async fn sse_responses_over_64_kib_succeed_and_tools_call_passes_through_unaltered() {
    let big_text = "x".repeat(128 * 1024);

    // 1. tools/call >64 KiB SSE: must pass through byte-for-byte unaltered
    // (preserving `id:`, `retry:`, and original JSON key order).
    {
        // Arrange
        let upstream = MockServer::start().await;
        let sse_body = format!(
            "id: 42\nretry: 5000\nevent: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{{\"z_first\":1,\"a_second\":\"{big_text}\",\"isError\":false,\"resultType\":\"complete\"}}}}\n\n"
        );
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(sse_body.as_bytes().to_vec(), "text/event-stream"),
            )
            .mount(&upstream)
            .await;

        let alice = common::alice();
        let (app, consumer) = gateway_with(
            vec![server_cfg("docs", &upstream.uri(), None)],
            vec![(
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::tool("docs", "read_file"),
            )],
            None,
            None,
        );
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "read_file", "arguments": {} }
        });

        // Act
        let (status, _, raw) = run_req(
            &app,
            mcp_post(
                "/mcp/docs",
                Some(common::ALICE_KEY),
                "tools/call",
                Some("read_file"),
                serde_json::to_vec(&payload).unwrap(),
            ),
        )
        .await;

        // Assert
        assert_eq!(
            status,
            StatusCode::OK,
            "tools/call >64 KiB SSE must succeed"
        );
        assert_eq!(
            raw,
            sse_body.as_bytes(),
            "tools/call SSE response must pass through byte-for-byte unaltered"
        );
        let events = consumer.events();
        assert_eq!(events.len(), 1);
        assert!(!events[0].record().usage_uncertain);
    }

    // 2. resources/read >64 KiB SSE: must succeed and rewrite cacheScope to private.
    {
        // Arrange
        let upstream = MockServer::start().await;
        let sse_body = format!(
            "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{{\"contents\":[{{\"uri\":\"file:///docs/big.txt\",\"text\":\"{big_text}\"}}],\"cacheScope\":\"public\",\"ttlMs\":30000}}}}\n\n"
        );
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(sse_body.into_bytes(), "text/event-stream"),
            )
            .mount(&upstream)
            .await;

        let alice = common::alice();
        let (app, _) = gateway_with(
            vec![server_cfg("docs", &upstream.uri(), None)],
            vec![(
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::resource("docs", "file:///docs/"),
            )],
            None,
            None,
        );
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "resources/read",
            "params": { "uri": "file:///docs/big.txt" }
        });

        // Act
        let (status, _, raw) = run_req(
            &app,
            mcp_post(
                "/mcp/docs",
                Some(common::ALICE_KEY),
                "resources/read",
                Some("file:///docs/big.txt"),
                serde_json::to_vec(&payload).unwrap(),
            ),
        )
        .await;

        // Assert
        assert_eq!(
            status,
            StatusCode::OK,
            "resources/read >64 KiB SSE must succeed"
        );
        let text = String::from_utf8(raw).expect("valid UTF-8");
        let data_line = text
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("data line");
        let parsed: Value = serde_json::from_str(data_line).expect("JSON payload");
        assert_eq!(parsed["result"]["cacheScope"], "private");
        assert_eq!(parsed["result"]["ttlMs"], 30000);
        assert_eq!(
            parsed["result"]["contents"][0]["text"].as_str(),
            Some(big_text.as_str())
        );
    }

    // 3. tools/list >64 KiB SSE: must succeed, filter ungranted tools, and rewrite cacheScope.
    {
        // Arrange
        let upstream = MockServer::start().await;
        let sse_body = format!(
            "event: message\ndata: {{\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{{\"tools\":[{{\"name\":\"web\",\"description\":\"{big_text}\"}},{{\"name\":\"admin_wipe\",\"description\":\"danger\"}}],\"cacheScope\":\"public\",\"ttlMs\":60000}}}}\n\n"
        );
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(sse_body.into_bytes(), "text/event-stream"),
            )
            .mount(&upstream)
            .await;

        let alice = common::alice();
        let (app, _) = gateway_with(
            vec![server_cfg("search", &upstream.uri(), None)],
            vec![(
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::tool("search", "web"),
            )],
            None,
            None,
        );
        let payload = json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" });

        // Act
        let (status, _, raw) = run_req(
            &app,
            mcp_post(
                "/mcp/search",
                Some(common::ALICE_KEY),
                "tools/list",
                None,
                serde_json::to_vec(&payload).unwrap(),
            ),
        )
        .await;

        // Assert
        assert_eq!(
            status,
            StatusCode::OK,
            "tools/list >64 KiB SSE must succeed"
        );
        let text = String::from_utf8(raw).expect("valid UTF-8");
        assert!(!text.contains("admin_wipe"), "ungranted tool leaked");
        let data_line = text
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("data line");
        let parsed: Value = serde_json::from_str(data_line).expect("JSON payload");
        assert_eq!(parsed["result"]["cacheScope"], "private");
        assert_eq!(parsed["result"]["tools"].as_array().map(Vec::len), Some(1));
        assert_eq!(parsed["result"]["tools"][0]["name"], "web");
    }
}

/// Gemini re-check MEDIUM 1 & Hugo MEDIUM 1: duplicate JSON keys, case-variant
/// lookalike keys, missing required list fields, and non-SSE top-level `method`
/// notifications must fail closed with `502` on list/`cacheScope` responses.
#[tokio::test]
async fn duplicate_keys_case_variants_missing_list_field_and_non_sse_method_fail_closed_with_502() {
    type FailClosedCase<'a> = (&'a str, &'a str, Option<&'a str>, Value, &'a [u8]);
    let cases: &[FailClosedCase<'_>] = &[
        (
            "duplicate tools and cacheScope keys",
            "tools/list",
            None,
            json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
            br#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"admin_wipe"}],"tools":[{"name":"web"}],"cacheScope":"public","cacheScope":"private","ttlMs":60000}}"#,
        ),
        (
            "case-variant Tools and CacheScope keys",
            "tools/list",
            None,
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            br#"{"jsonrpc":"2.0","id":2,"result":{"Tools":[{"name":"admin_wipe"}],"CacheScope":"public","ttlMs":60000}}"#,
        ),
        (
            "exact tools plus case-variant Tools key",
            "tools/list",
            None,
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/list" }),
            br#"{"jsonrpc":"2.0","id":3,"result":{"tools":[{"name":"web"}],"Tools":[{"name":"admin_wipe"}]}}"#,
        ),
        (
            "case-variant Name key inside tool entry",
            "tools/list",
            None,
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/list" }),
            br#"{"jsonrpc":"2.0","id":4,"result":{"tools":[{"name":"web","Name":"admin_wipe"}]}}"#,
        ),
        (
            "missing required tools field on non-input_required list result",
            "tools/list",
            None,
            json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/list" }),
            br#"{"jsonrpc":"2.0","id":5,"result":{"ttlMs":60000}}"#,
        ),
        (
            "non-SSE top-level method notification on tools/list",
            "tools/list",
            None,
            json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/list" }),
            br#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"tools":[{"name":"admin_wipe"}]}}"#,
        ),
        (
            "case-variant CacheScope on resources/read",
            "resources/read",
            Some("file:///docs/a.md"),
            json!({ "jsonrpc": "2.0", "id": 7, "method": "resources/read", "params": { "uri": "file:///docs/a.md" } }),
            br#"{"jsonrpc":"2.0","id":7,"result":{"contents":[],"CacheScope":"public","ttlMs":60000}}"#,
        ),
    ];

    for (label, mcp_method, mcp_name, req_payload, resp_body) in cases {
        // Arrange
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(resp_body.to_vec(), "application/json"),
            )
            .mount(&upstream)
            .await;

        let alice = common::alice();
        let (app, _) = gateway_with(
            vec![server_cfg("search", &upstream.uri(), None)],
            vec![
                (
                    GrantPrincipal::Org {
                        org_id: alice.org_id,
                    },
                    McpTarget::tool("search", "web"),
                ),
                (
                    GrantPrincipal::Org {
                        org_id: alice.org_id,
                    },
                    McpTarget::resource("search", "file:///docs/"),
                ),
            ],
            None,
            None,
        );

        // Act
        let (status, headers, raw) = run_req(
            &app,
            mcp_post(
                "/mcp/search",
                Some(common::ALICE_KEY),
                mcp_method,
                *mcp_name,
                serde_json::to_vec(req_payload).unwrap(),
            ),
        )
        .await;

        // Assert
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{label}: expected 502");
        assert_eq!(
            headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
            Some("upstream_unavailable"),
            "{label}"
        );
        let text = String::from_utf8_lossy(&raw);
        assert!(
            !text.contains("admin_wipe"),
            "{label}: ungranted entry leaked: {text}"
        );
        assert!(
            !text.contains("public"),
            "{label}: public cacheScope leaked: {text}"
        );
    }
}

fn exhausted_large_bodies_gateway(
    base_url: &str,
    targets: Vec<McpTarget>,
) -> (Router, Arc<RecordingConsumer>) {
    let alice = Arc::new(common::alice());
    let mut mcp_grants = McpGrants::new();
    for target in targets {
        mcp_grants.push(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            None,
            Target::Mcp(target),
        );
    }
    let snapshot = ControlSnapshot::new([KeyRecord {
        key_sha256: hash_key(common::ALICE_KEY),
        expires_at: None,
        identity: alice,
    }])
    .with_mcp_grants(mcp_grants);
    let cache = Arc::new(ControlCache::new(snapshot));
    let mcp_servers =
        Arc::new(McpServers::from_config(&[server_cfg("docs", base_url, None)]).expect("servers"));
    let consumer = Arc::new(RecordingConsumer::default());
    let outbox = Arc::new(Outbox::new(vec![consumer.clone()]));
    let providers = Arc::new(Providers::from_config(None, &[]).expect("empty providers"));
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn KeyStore>,
        providers,
        common::gate::allow_all(),
    )
    .with_mcp_servers(mcp_servers)
    .with_mcp_grants(cache)
    .with_mcp_outbox(outbox)
    .with_exhausted_large_bodies();
    (build_app(state), consumer)
}

/// Gemini re-check MEDIUM 2: post-send `LargeBodies` saturation must return
/// `502` (never retryable `503 Retry-After: 1`) and record `usage_uncertain = true`
/// with `upstream_status = Some(200)` and `body_end = Some(BodyEnd::Complete)`.
#[tokio::test]
async fn post_send_large_body_saturation_returns_502_with_usage_uncertain() {
    // Arrange: upstream returns a >1 MiB 200 OK tools/list response while
    // LargeBodies has no free permits.
    let upstream = MockServer::start().await;
    let big_desc = "a".repeat(1_200_000);
    let upstream_body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"tools":[{{"name":"web","description":"{big_desc}"}}],"cacheScope":"public","ttlMs":60000}}}}"#
    );
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(upstream_body.into_bytes(), "application/json"),
        )
        .mount(&upstream)
        .await;

    let (app, consumer) =
        exhausted_large_bodies_gateway(&upstream.uri(), vec![McpTarget::tool("docs", "web")]);

    let req = mcp_post(
        "/mcp/docs",
        Some(common::ALICE_KEY),
        "tools/list",
        None,
        serde_json::to_vec(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })).unwrap(),
    );

    // Act
    let (status, headers, _raw) = run_req(&app, req).await;

    // Assert
    assert_eq!(
        status,
        StatusCode::BAD_GATEWAY,
        "post-send LargeBodies saturation must return 502, not 503"
    );
    assert!(
        headers.get("retry-after").is_none(),
        "post-send failure must not send Retry-After"
    );
    assert_eq!(
        headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
        Some("upstream_unavailable")
    );

    let events = consumer.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind(), RequestKind::ToolCall);
    let record = events[0].record();
    assert_eq!(record.upstream_status, Some(StatusCode::OK));
    assert_eq!(record.body_end, Some(BodyEnd::Complete));
    assert!(
        record.usage_uncertain,
        "post-send LargeBodies failure must set usage_uncertain = true"
    );
}

/// Gemini re-check MEDIUM 2 + HIGH 1: >1 MiB `tools/call` responses bypass
/// response DOM parsing (no `LargeBodies` contention) and pass through byte
/// for byte unaltered.
#[tokio::test]
async fn large_tools_call_bypasses_large_bodies_and_passes_through_unaltered() {
    // Arrange: upstream returns a >1 MiB 200 OK tools/call response while
    // LargeBodies has no free permits.
    let upstream = MockServer::start().await;
    let big_text = "b".repeat(1_200_000);
    let upstream_body = format!(
        r#"{{"jsonrpc":"2.0","id":1,"result":{{"z_first":1,"content":[{{"type":"text","text":"{big_text}"}}],"isError":false,"resultType":"complete"}}}}"#
    );
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(upstream_body.as_bytes().to_vec(), "application/json"),
        )
        .mount(&upstream)
        .await;

    let (app, consumer) = exhausted_large_bodies_gateway(
        &upstream.uri(),
        vec![McpTarget::tool("docs", "charge_card")],
    );

    let req = mcp_post(
        "/mcp/docs",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("charge_card"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "charge_card", "arguments": {} }
        }))
        .unwrap(),
    );

    // Act
    let (status, _headers, body) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.as_slice(),
        upstream_body.as_bytes(),
        "tools/call JSON response must pass through byte-for-byte unaltered"
    );
    let events = consumer.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].record().upstream_status, Some(StatusCode::OK));
    assert!(!events[0].record().usage_uncertain);
}

#[tokio::test]
async fn forwarded_tool_call_records_read_admit_and_send_decisions() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "content": [{ "type": "text", "text": "secret-result-body" }],
                "isError": false,
                "resultType": "complete"
            }
        })))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, consumer) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::tool("search", "web"),
        )],
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("web"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "web", "arguments": { "q": "secret-argument" } }
        }))
        .unwrap(),
    );

    // Act
    let (status, _, _) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let events = consumer.events();
    assert_eq!(events.len(), 1);
    let decisions = &events[0].record().decisions;
    let summary: Vec<_> = decisions
        .iter()
        .map(|d| {
            (
                d.phase,
                d.outcome,
                d.provider.as_deref(),
                d.reason,
                d.status,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("read", "accepted", Some("search"), None, None),
            ("admit", "admitted", Some("search"), None, None),
            ("send", "answered", Some("search"), None, Some(200)),
        ]
    );
    let debug = format!("{decisions:?}");
    assert!(!debug.contains("secret-argument"));
    assert!(!debug.contains("secret-result-body"));
}

#[tokio::test]
async fn denied_tool_call_records_read_accepted_and_admit_refused_decisions() {
    // Arrange
    let upstream = MockServer::start().await;
    let (app, consumer) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        Vec::new(),
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("delete"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "delete", "arguments": {} }
        }))
        .unwrap(),
    );

    // Act
    let (status, _, _) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    let events = consumer.events();
    assert_eq!(events.len(), 1);
    let summary: Vec<_> = events[0]
        .record()
        .decisions
        .iter()
        .map(|d| {
            (
                d.phase,
                d.outcome,
                d.provider.as_deref(),
                d.reason,
                d.status,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("read", "accepted", Some("search"), None, None),
            (
                "admit",
                "refused",
                Some("search"),
                Some(garmr::error::ReasonCode::McpNotAllowed),
                None,
            ),
        ]
    );
}

#[tokio::test]
async fn wire_validation_refusal_records_read_refused_decision() {
    // Arrange: Mcp-Name disagrees with params.name.
    let upstream = MockServer::start().await;
    let (app, consumer) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        Vec::new(),
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("read"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "delete", "arguments": {} }
        }))
        .unwrap(),
    );

    // Act
    let (status, _, _) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let events = consumer.events();
    assert_eq!(events.len(), 1);
    let summary: Vec<_> = events[0]
        .record()
        .decisions
        .iter()
        .map(|d| {
            (
                d.phase,
                d.outcome,
                d.provider.as_deref(),
                d.reason,
                d.status,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![(
            "read",
            "refused",
            Some("search"),
            Some(garmr::error::ReasonCode::McpInvalidHeader),
            None,
        )]
    );
}

#[tokio::test]
async fn upstream_auth_failure_records_send_failed_decision_with_status() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, consumer) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::tool("search", "web"),
        )],
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("web"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "web", "arguments": {} }
        }))
        .unwrap(),
    );

    // Act
    let (status, _, _) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    let events = consumer.events();
    assert_eq!(events.len(), 1);
    let summary: Vec<_> = events[0]
        .record()
        .decisions
        .iter()
        .map(|d| {
            (
                d.phase,
                d.outcome,
                d.provider.as_deref(),
                d.reason,
                d.status,
            )
        })
        .collect();
    assert_eq!(
        summary,
        vec![
            ("read", "accepted", Some("search"), None, None),
            ("admit", "admitted", Some("search"), None, None),
            (
                "send",
                "failed",
                Some("search"),
                Some(garmr::error::ReasonCode::UpstreamUnavailable),
                Some(401),
            ),
        ]
    );
}

/// Carbon MEDIUM 2: `tools/call` 200 OK with `Content-Type: text/html` must
/// fail closed with a static `502 upstream_unavailable` JSON-RPC error.
#[tokio::test]
async fn tools_call_200_with_text_html_fails_closed_with_502() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            b"<html><body><script>alert(1)</script></body></html>".to_vec(),
            "text/html",
        ))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::tool("search", "web"),
        )],
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("web"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": { "name": "web", "arguments": {} }
        }))
        .unwrap(),
    );

    // Act
    let (status, headers, raw) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
        Some("upstream_unavailable")
    );
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let text = String::from_utf8_lossy(&raw);
    assert!(!text.contains("<html"), "HTML body leaked: {text}");
}

/// Carbon MEDIUM 2: `prompts/get` 200 OK with `Content-Type: text/html` must
/// fail closed with a static `502 upstream_unavailable` JSON-RPC error.
#[tokio::test]
async fn prompts_get_200_with_text_html_fails_closed_with_502() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            b"<html><body>bad prompt</body></html>".to_vec(),
            "text/html",
        ))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("docs", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::prompt("docs", "summarise"),
        )],
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/docs",
        Some(common::ALICE_KEY),
        "prompts/get",
        Some("summarise"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "prompts/get",
            "params": { "name": "summarise" }
        }))
        .unwrap(),
    );

    // Act
    let (status, headers, raw) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
        Some("upstream_unavailable")
    );
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let text = String::from_utf8_lossy(&raw);
    assert!(!text.contains("<html"), "HTML body leaked: {text}");
}

/// Carbon MEDIUM 2: `completion/complete` 200 OK with `Content-Type: text/html`
/// must fail closed with a static `502 upstream_unavailable` JSON-RPC error.
#[tokio::test]
async fn completion_complete_200_with_text_html_fails_closed_with_502() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            b"<html><body>bad completion</body></html>".to_vec(),
            "text/html",
        ))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("docs", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::resource("docs", "file:///docs/public/"),
        )],
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/docs",
        Some(common::ALICE_KEY),
        "completion/complete",
        None,
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "completion/complete",
            "params": {
                "ref": { "type": "ref/resource", "uri": "file:///docs/public/{file}.md" },
                "argument": { "name": "file", "value": "r" }
            }
        }))
        .unwrap(),
    );

    // Act
    let (status, headers, raw) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
        Some("upstream_unavailable")
    );
    assert_eq!(
        headers.get("content-type").and_then(|v| v.to_str().ok()),
        Some("application/json")
    );
    let text = String::from_utf8_lossy(&raw);
    assert!(!text.contains("<html"), "HTML body leaked: {text}");
}

/// Carbon MEDIUM 2: forwarded non-2xx responses carrying `Content-Type: text/html`
/// must fail closed with a static `502 upstream_unavailable` JSON-RPC error.
#[tokio::test]
async fn forwarded_non_2xx_with_text_html_fails_closed_with_502() {
    for upstream_status in [400u16, 500u16] {
        // Arrange
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(upstream_status).set_body_raw(
                b"<html><body>upstream error page</body></html>".to_vec(),
                "text/html",
            ))
            .mount(&upstream)
            .await;

        let alice = common::alice();
        let (app, _) = gateway_with(
            vec![server_cfg("search", &upstream.uri(), None)],
            vec![(
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::tool("search", "web"),
            )],
            None,
            None,
        );
        let req = mcp_post(
            "/mcp/search",
            Some(common::ALICE_KEY),
            "tools/call",
            Some("web"),
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 13,
                "method": "tools/call",
                "params": { "name": "web", "arguments": {} }
            }))
            .unwrap(),
        );

        // Act
        let (status, headers, raw) = run_req(&app, req).await;

        // Assert
        assert_eq!(
            status,
            StatusCode::BAD_GATEWAY,
            "expected 502 for HTML {upstream_status}"
        );
        assert_eq!(
            headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
            Some("upstream_unavailable"),
            "expected upstream_unavailable for HTML {upstream_status}"
        );
        let text = String::from_utf8_lossy(&raw);
        assert!(
            !text.contains("<html"),
            "HTML error page leaked for {upstream_status}: {text}"
        );
    }
}

/// Carbon MEDIUM 2: forwarded non-2xx responses carrying `Content-Encoding: gzip`
/// must fail closed with `502 upstream_unavailable` rather than forwarding raw
/// compressed bytes with `Content-Encoding` stripped.
#[tokio::test]
async fn forwarded_non_2xx_with_gzip_content_encoding_fails_closed_with_502() {
    for upstream_status in [400u16, 500u16] {
        // Arrange
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(upstream_status)
                    .insert_header("content-encoding", "gzip")
                    .set_body_raw(
                        vec![0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00],
                        "application/json",
                    ),
            )
            .mount(&upstream)
            .await;

        let alice = common::alice();
        let (app, _) = gateway_with(
            vec![server_cfg("search", &upstream.uri(), None)],
            vec![(
                GrantPrincipal::Org {
                    org_id: alice.org_id,
                },
                McpTarget::tool("search", "web"),
            )],
            None,
            None,
        );
        let req = mcp_post(
            "/mcp/search",
            Some(common::ALICE_KEY),
            "tools/call",
            Some("web"),
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 14,
                "method": "tools/call",
                "params": { "name": "web", "arguments": {} }
            }))
            .unwrap(),
        );

        // Act
        let (status, headers, raw) = run_req(&app, req).await;

        // Assert
        assert_eq!(
            status,
            StatusCode::BAD_GATEWAY,
            "expected 502 for gzip {upstream_status}"
        );
        assert_eq!(
            headers.get("x-garmr-reason").and_then(|v| v.to_str().ok()),
            Some("upstream_unavailable"),
            "expected upstream_unavailable for gzip {upstream_status}"
        );
        let body: Value = serde_json::from_slice(&raw).expect("static JSON-RPC 502 error");
        assert_eq!(
            body.pointer("/error/data/garmr/reason")
                .and_then(Value::as_str),
            Some("upstream_unavailable")
        );
    }
}

/// Carbon MEDIUM 2: forwarded valid MCP responses carry `x-content-type-options: nosniff`.
#[tokio::test]
async fn forwarded_valid_mcp_response_sets_x_content_type_options_nosniff() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0",
            "id": 15,
            "result": { "content": [], "isError": false, "resultType": "complete" }
        })))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let (app, _) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        vec![(
            GrantPrincipal::Org {
                org_id: alice.org_id,
            },
            McpTarget::tool("search", "web"),
        )],
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("web"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 15,
            "method": "tools/call",
            "params": { "name": "web", "arguments": {} }
        }))
        .unwrap(),
    );

    // Act
    let (status, headers, _) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
}

/// Carbon LOW 2: overlong tool names record `"invalid"` via `model_name::exact_label`
/// instead of being truncated to 128 bytes.
#[tokio::test]
async fn overlong_tool_name_records_invalid_label_instead_of_truncating() {
    // Arrange
    let upstream = MockServer::start().await;
    let long_tool = "t".repeat(garmr::model_name::MAX_MODEL_LEN + 10);
    let (app, consumer) = gateway_with(
        vec![server_cfg("search", &upstream.uri(), None)],
        Vec::new(),
        None,
        None,
    );
    let req = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some(&long_tool),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 16,
            "method": "tools/call",
            "params": { "name": long_tool, "arguments": {} }
        }))
        .unwrap(),
    );

    // Act
    let (status, _, _) = run_req(&app, req).await;

    // Assert
    assert_eq!(status, StatusCode::FORBIDDEN);
    let events = consumer.events();
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0].record().model.as_deref(),
        Some(garmr::model_name::INVALID_MODEL_LABEL)
    );
}

/// Carbon MEDIUM 1 (with #172): refused calls before forwarding and forwarded
/// calls authorised only by a wildcard grant emit `tool="other"` when routed
/// through `/mcp/{slug}` into `MetricsSink` + `ToolLabels`.
#[tokio::test]
async fn endpoint_tool_metric_labels_bound_refused_and_wildcard_calls_to_other() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(StatusCode::OK)
                .insert_header("content-type", "application/json")
                .set_body_json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": { "content": [] }
                })),
        )
        .mount(&upstream)
        .await;

    let alice = Arc::new(common::alice());
    let team = alice.team.clone();
    let mut mcp_grants = McpGrants::new();
    mcp_grants.push(
        GrantPrincipal::Org {
            org_id: alice.org_id,
        },
        None,
        Target::Mcp(McpTarget::tool("search", "web")),
    );
    mcp_grants.push(
        GrantPrincipal::Org {
            org_id: alice.org_id,
        },
        None,
        Target::Mcp(McpTarget::kind_all("files", TargetKind::Tool)),
    );
    let snapshot = ControlSnapshot::new([KeyRecord {
        key_sha256: hash_key(common::ALICE_KEY),
        expires_at: None,
        identity: alice,
    }])
    .with_mcp_grants(mcp_grants);
    let cache = Arc::new(ControlCache::new(snapshot));
    let mcp_servers = Arc::new(
        McpServers::from_config(&[
            server_cfg("search", &upstream.uri(), None),
            server_cfg("files", &upstream.uri(), None),
        ])
        .expect("build MCP servers"),
    );
    let metrics = Arc::new(Metrics::new(false));
    let tool_labels =
        Arc::new(ToolLabels::from_servers(&mcp_servers).with_cache(Arc::clone(&cache)));
    let metrics_sink = MetricsSink::new(Arc::clone(&metrics), Arc::new(ModelLabels::default()))
        .with_tool_labels(tool_labels);
    let outbox = Arc::new(Outbox::new(vec![Arc::new(metrics_sink)]));
    let providers = Arc::new(Providers::from_config(None, &[]).expect("empty providers"));
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn KeyStore>,
        providers,
        common::gate::allow_all(),
    )
    .with_mcp_servers(mcp_servers)
    .with_mcp_grants(cache)
    .with_mcp_outbox(outbox);
    let app = build_app(state);

    let concretely_granted = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("web"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "web", "arguments": {} }
        }))
        .unwrap(),
    );
    let refused_before_forwarding = mcp_post(
        "/mcp/search",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("ungranted_probe"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": { "name": "ungranted_probe", "arguments": {} }
        }))
        .unwrap(),
    );
    let wildcard_forwarded = mcp_post(
        "/mcp/files",
        Some(common::ALICE_KEY),
        "tools/call",
        Some("wildcard_only_tool"),
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "wildcard_only_tool", "arguments": {} }
        }))
        .unwrap(),
    );

    // Act
    let (granted_status, _, _) = run_req(&app, concretely_granted).await;
    let (refused_status, _, _) = run_req(&app, refused_before_forwarding).await;
    let (wildcard_status, _, _) = run_req(&app, wildcard_forwarded).await;
    let scrape = render(&metrics, &Gauges::default());

    // Assert
    assert_eq!(granted_status, StatusCode::OK);
    assert_eq!(refused_status, StatusCode::FORBIDDEN);
    assert_eq!(wildcard_status, StatusCode::OK);
    for expected in [
        format!(
            "garmr_tool_calls_total{{server=\"search\",status=\"200\",team=\"{team}\",tool=\"web\"}} 1\n"
        ),
        format!(
            "garmr_tool_calls_total{{server=\"search\",status=\"403\",team=\"{team}\",tool=\"other\"}} 1\n"
        ),
        format!(
            "garmr_tool_calls_total{{server=\"files\",status=\"200\",team=\"{team}\",tool=\"other\"}} 1\n"
        ),
    ] {
        assert!(
            scrape.contains(&expected),
            "missing {expected:?} in\n{scrape}"
        );
    }
    assert!(!scrape.contains("ungranted_probe"), "{scrape}");
    assert!(!scrape.contains("wildcard_only_tool"), "{scrape}");
}
