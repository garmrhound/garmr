//! Response security headers across every router (gateway, admin API,
//! metrics, and single-port mode):
//! - `X-Content-Type-Options: nosniff` on every response, sent once.
//! - `Cache-Control: no-store` on every admin API and metrics response, sent
//!   once; gateway model responses do not gain `no-store`.

use crate::common;

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{
        HeaderMap, Method, Request, StatusCode,
        header::{
            AUTHORIZATION, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
        },
    },
};
use common::ALICE_KEY;
use garmr::{
    AppState,
    admin_api::{AdminState, build_admin_app},
    budget::{DEFAULT_SERVER_TOOL_USES, rules::OrgRules},
    build_app,
    config::{Config, Secret},
    control::{ControlCache, ControlSnapshot, KeyRecord},
    identity::{KeyStore, hash_key},
    metrics::Metrics,
    metrics_api::{MetricsState, build_metrics_app},
    pricing::{Catalog, PriceBooks},
    provider::Providers,
    single_port,
    store::memory_store,
};
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

const ADMIN_TOKEN: &str = "test-admin-token-0123456789abcdef-0123";
const METRICS_TOKEN: &str = "metrics-token-0123456789abcdef-0123456789";

fn assert_header_once(headers: &HeaderMap, name: axum::http::header::HeaderName, expected: &str) {
    let values: Vec<_> = headers.get_all(&name).iter().collect();
    assert_eq!(
        values.len(),
        1,
        "expected exactly one {name} header, got {values:?}"
    );
    assert_eq!(values[0], expected, "unexpected {name} value");
}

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

fn gateway_with_both_formats(upstream_url: &str) -> Router {
    let toml = format!(
        r#"
[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "{upstream_url}"
api_key_env = "TEST_ANT_KEY"
catalog = "anthropic"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{upstream_url}"
api_key_env = "TEST_OAI_KEY"
catalog = "openai"
"#
    );
    let config = Config::parse(&toml, |name| match name {
        "TEST_ANT_KEY" => Some("sk-ant-test".into()),
        "TEST_OAI_KEY" => Some("sk-openai-test".into()),
        "GARMR_ALLOW_EPHEMERAL" => Some("1".into()),
        _ => None,
    })
    .expect("parse dual-provider config");
    let providers = Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    );
    let alice = common::alice();
    let rules = OrgRules {
        budgets: Vec::new(),
        policies: Vec::new(),
        rate_limits: Vec::new(),
        prices: PriceBooks::build(&providers.catalogs(), std::collections::HashMap::new()),
    };
    let cache = Arc::new(ControlCache::new(
        ControlSnapshot::new([KeyRecord {
            key_sha256: hash_key(ALICE_KEY),
            expires_at: None,
            identity: Arc::new(alice.clone()),
        }])
        .with_rules(std::collections::HashMap::from([(
            alice.org_id,
            Arc::new(rules),
        )])),
    ));
    let (gate, _sink) = memory_store(Arc::clone(&cache), DEFAULT_SERVER_TOOL_USES);
    let keys: Arc<dyn KeyStore> = cache;
    let state = AppState::from_providers(keys, providers, Arc::new(gate));
    build_app(state)
}

#[tokio::test]
async fn gateway_sends_nosniff_on_every_route_and_keeps_model_routes_without_no_store() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(StatusCode::OK)
                .insert_header("content-type", "application/json")
                .set_body_json(json!({
                    "id": "msg_1",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-6",
                    "content": [{"type": "text", "text": "ok"}],
                    "usage": {"input_tokens": 5, "output_tokens": 2}
                })),
        )
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(StatusCode::OK)
                .insert_header("content-type", "application/json")
                .set_body_json(json!({
                    "id": "chatcmpl_1",
                    "object": "chat.completion",
                    "model": "gpt-6-astra",
                    "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
                })),
        )
        .mount(&upstream)
        .await;

    let app = gateway_with_both_formats(&upstream.uri());

    // /healthz
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");

    // /readyz
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/readyz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");

    // Unknown route (404)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/no-such-route")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");

    // Auth 401
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");

    // Model route: /v1/messages (nosniff yes, router does not add Cache-Control: no-store)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/messages")
                .header("x-api-key", ALICE_KEY)
                .header("anthropic-version", "2023-06-01")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 16,
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert!(
        resp.headers().get(CACHE_CONTROL).is_none(),
        "model route should not gain Cache-Control: {:?}",
        resp.headers().get(CACHE_CONTROL)
    );

    // Model route: /v1/chat/completions
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/chat/completions")
                .header(AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "gpt-6-astra",
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert!(resp.headers().get(CACHE_CONTROL).is_none());

    // /v1/models
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v1/models")
                .header(AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");

    // /garmr/v1/budget (nosniff + existing no-store)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/garmr/v1/budget")
                .header("x-api-key", ALICE_KEY)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // /garmr/v1/estimate/messages (nosniff + existing no-store)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/garmr/v1/estimate/messages")
                .header("x-api-key", ALICE_KEY)
                .header("anthropic-version", "2023-06-01")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "model": "claude-sonnet-4-6",
                        "max_tokens": 16,
                        "messages": [{"role": "user", "content": "hi"}]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn mcp_route_sends_nosniff_once_not_twice() {
    use std::time::Duration;

    use garmr::{
        config::McpServerConfig,
        control::{GrantPrincipal, McpGrants},
        mcp::{
            McpServers,
            grants::{McpTarget, Target, TargetKind},
        },
    };
    use url::Url;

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
    let mut mcp_grants = McpGrants::new();
    mcp_grants.push(
        GrantPrincipal::Org {
            org_id: alice.org_id,
        },
        None,
        Target::Mcp(McpTarget {
            server: "docs".into(),
            kind: TargetKind::Tool,
            name: "search".into(),
        }),
    );
    let snapshot = ControlSnapshot::new([KeyRecord {
        key_sha256: hash_key(ALICE_KEY),
        identity: Arc::clone(&alice),
        expires_at: None,
    }])
    .with_mcp_grants(mcp_grants);
    let cache = Arc::new(ControlCache::new(snapshot));
    let mcp_servers = Arc::new(
        McpServers::from_config(&[McpServerConfig {
            slug: "docs".into(),
            base_url: Url::parse(&upstream.uri()).expect("mcp url"),
            credential: None,
            trusted: true,
            allowed_origins: Vec::new(),
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(30),
        }])
        .expect("mcp servers"),
    );

    let providers = Arc::new(Providers::from_config(None, &[]).expect("empty providers"));
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn KeyStore>,
        providers,
        common::gate::allow_all(),
    )
    .with_mcp_servers(mcp_servers)
    .with_mcp_grants(cache);
    let app = build_app(state);

    // Unauthenticated MCP request -> 401 with nosniff once
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mcp/docs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");

    // Forwarded MCP 200 -> nosniff sent once, not twice
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/mcp/docs")
                .header(AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
                .header("accept", "application/json, text/event-stream")
                .header(CONTENT_TYPE, "application/json")
                .header("mcp-protocol-version", "2026-07-28")
                .header("mcp-method", "tools/call")
                .header("mcp-name", "search")
                .body(Body::from(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": { "name": "search", "arguments": {} }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
}

#[sqlx::test(migrations = "./migrations")]
async fn admin_router_sends_nosniff_and_no_store_on_every_response(pool: PgPool) {
    let app = admin_app(&pool);
    let auth = format!("Bearer {ADMIN_TOKEN}");

    // 200 OK
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/v1/orgs")
                .header(AUTHORIZATION, &auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // 201 Created on admin-key issuance (verifies no-store is still present once)
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin/v1/admin-keys")
                .header(AUTHORIZATION, &auth)
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(json!({"name": "headers-check"}).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // 401 Unauthorized
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/v1/orgs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // 404 Not Found
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/v1/does-not-exist")
                .header(AUTHORIZATION, &auth)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // 413 Payload Too Large (declared Content-Length > 64 KiB)
    let resp = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/admin/v1/orgs")
                .header(AUTHORIZATION, &auth)
                .header(CONTENT_TYPE, "application/json")
                .header(CONTENT_LENGTH, "65537")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");
}

#[tokio::test]
async fn metrics_router_sends_nosniff_and_no_store_on_every_response() {
    let app = metrics_app(Some(METRICS_TOKEN));

    // 200 OK
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(AUTHORIZATION, format!("Bearer {METRICS_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // 401 Unauthorized
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // 404 Not Found
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/other")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");
}

#[sqlx::test(migrations = "./migrations")]
async fn single_port_preserves_security_headers_on_every_mounted_router(pool: PgPool) {
    let app = single_port::mount(
        common::gateway("http://127.0.0.1:9", ""),
        Some(admin_app(&pool)),
        Some(metrics_app(Some(METRICS_TOKEN))),
    );

    // Gateway /healthz -> nosniff
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");

    // Admin 200 and 401 -> nosniff + no-store
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/v1/orgs")
                .header(AUTHORIZATION, format!("Bearer {ADMIN_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/admin/v1/orgs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // Metrics 200 and 401 -> nosniff + no-store
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .header(AUTHORIZATION, format!("Bearer {METRICS_TOKEN}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
    assert_header_once(resp.headers(), CACHE_CONTROL, "no-store");

    // Gateway fallback 404 -> nosniff
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/unknown")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_header_once(resp.headers(), X_CONTENT_TYPE_OPTIONS, "nosniff");
}
