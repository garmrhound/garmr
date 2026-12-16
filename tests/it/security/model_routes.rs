//! Security regressions for rotation area 2: authentication, header allowlists,
//! HTTP/1.1 framing and request smuggling, and oversized or malformed JSON
//! bodies on the model routes.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode, header},
};
use garmr::{
    AppState, build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    control::ControlCache,
    identity::hash_key,
    provider::Providers,
    store::{Outage, PgBudgetGate, PgStore},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::OffsetDateTime;
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{any, method, path},
};

use super::LiveServer;
use crate::{
    admin_api::fixtures::{admin_with_refresher, call, within},
    common::{
        self, ALICE_KEY, REAL_ANTHROPIC_KEY,
        openai::{
            CHAT_PATH, OLLAMA_MAX_OUTPUT, OLLAMA_MODEL, OPENAI_KEY, allow_all_for, app as chat_app,
            astra, chat, fixture, only_request, openai_answering, providers, strict, untouched,
        },
    },
};

const BOB_KEY: &str = "sk-garmr-2222222222222222222222222222222222222222222222222222222222222222";
const ALICE_FULL_KEY: &str =
    "sk-garmr-1111111111111111111111111111111111111111111111111111111111111111";

fn valid_messages_body() -> String {
    json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hello"}]
    })
    .to_string()
}

async fn send_json(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, headers, body)
}

async fn anthropic_answering(template: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(template)
        .mount(&server)
        .await;
    server
}

/// Builds a durable gateway router backed by `pool` and `cache`, routing
/// Anthropic Messages to `anthropic_url` and OpenAI Chat to `openai_url`.
async fn durable_gateway(
    pool: &PgPool,
    cache: Arc<ControlCache>,
    anthropic_url: &str,
    openai_url: &str,
) -> Router {
    let source = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "{anthropic_url}"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{openai_url}/v1"
api_key_env = "OPENAI_API_KEY"
catalog = "openai"
"#
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some(REAL_ANTHROPIC_KEY.to_string()),
        "OPENAI_API_KEY" => Some(OPENAI_KEY.to_string()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".to_string()),
        _ => None,
    })
    .expect("valid durable test config");
    let built_providers = Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    );
    let store = PgStore::from_pool(pool.clone());
    let snapshot = store
        .load_snapshot(built_providers.catalogs())
        .await
        .expect("load snapshot with provider catalogs");
    cache.replace(snapshot);
    let gate = Arc::new(PgBudgetGate::new(
        store,
        Arc::clone(&cache),
        10,
        Duration::from_secs(5),
        Arc::new(Outage::new(64)),
    ));
    build_app(AppState::from_providers(cache, built_providers, gate))
}

#[tokio::test]
async fn unauthenticated_requests_are_refused_in_each_routes_error_shape() {
    // Arrange
    let upstream = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&upstream)
        .await;
    let app = common::gateway(&upstream.uri(), "");
    let routes = [
        ("POST", "/v1/messages", true),
        ("POST", "/v1/chat/completions", false),
        ("GET", "/v1/models", false),
        ("GET", "/garmr/v1/budget", true),
        ("POST", "/garmr/v1/estimate/messages", true),
        ("POST", "/garmr/v1/estimate/chat/completions", false),
    ];

    for (verb, uri, anthropic_shape) in routes {
        // Act
        let body = if verb == "POST" {
            Body::from("{}")
        } else {
            Body::empty()
        };
        let request = Request::builder()
            .method(verb)
            .uri(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body)
            .unwrap();
        let (status, _, payload) = send_json(&app, request).await;

        // Assert
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{verb} {uri}: {payload}");
        assert_eq!(
            payload["error"]["garmr"]["reason"], "missing_api_key",
            "{verb} {uri}: {payload}"
        );
        if anthropic_shape {
            assert_eq!(payload["type"], "error", "{verb} {uri}: {payload}");
        } else {
            assert!(
                payload.get("type").is_none(),
                "{verb} {uri} uses OpenAI shape: {payload}"
            );
            assert_eq!(payload["error"]["code"], "invalid_api_key", "{verb} {uri}");
        }
    }
    upstream.verify().await;
}

#[tokio::test]
async fn duplicate_or_conflicting_auth_headers_are_refused() {
    // Arrange
    let upstream = untouched().await;
    let app = common::gateway(&upstream.uri(), "");
    let body = valid_messages_body();

    let mut dup_auth_same = Request::post("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.clone()))
        .unwrap();
    dup_auth_same.headers_mut().append(
        header::AUTHORIZATION,
        format!("Bearer {ALICE_KEY}").parse().unwrap(),
    );
    dup_auth_same.headers_mut().append(
        header::AUTHORIZATION,
        format!("Bearer {ALICE_KEY}").parse().unwrap(),
    );

    let mut dup_auth_diff = Request::post("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.clone()))
        .unwrap();
    dup_auth_diff
        .headers_mut()
        .append(header::AUTHORIZATION, "Bearer bad".parse().unwrap());
    dup_auth_diff.headers_mut().append(
        header::AUTHORIZATION,
        format!("Bearer {ALICE_KEY}").parse().unwrap(),
    );

    let mut dup_x_api = Request::post("/v1/messages")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.clone()))
        .unwrap();
    dup_x_api
        .headers_mut()
        .append("x-api-key", ALICE_KEY.parse().unwrap());
    dup_x_api
        .headers_mut()
        .append("x-api-key", ALICE_KEY.parse().unwrap());

    let conflicting = Request::post("/v1/messages")
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header("x-api-key", BOB_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap();

    for (label, request) in [
        ("duplicate identical Authorization", dup_auth_same),
        ("duplicate differing Authorization", dup_auth_diff),
        ("duplicate x-api-key", dup_x_api),
        ("conflicting Authorization and x-api-key", conflicting),
    ] {
        // Act
        let (status, _, payload) = send_json(&app, request).await;

        // Assert
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {payload}");
    }
    upstream.verify().await;
}

#[tokio::test]
async fn malformed_authorization_never_falls_back_to_x_api_key() {
    // Arrange
    let upstream = untouched().await;
    let app = common::gateway(&upstream.uri(), "");
    let request = Request::post("/v1/messages")
        .header(header::AUTHORIZATION, "Basic dXNlcjpwYXNz")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(valid_messages_body()))
        .unwrap();

    // Act
    let (status, _, payload) = send_json(&app, request).await;

    // Assert
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{payload}");
    upstream.verify().await;
}

#[tokio::test]
async fn malformed_bearer_wrong_prefix_overlong_and_non_ascii_keys_are_refused() {
    // Arrange
    let upstream = untouched().await;
    let app = common::gateway(&upstream.uri(), "");
    let overlong = format!("sk-garmr-{}", "a".repeat(300));
    let admin_shaped = format!("sk-garmr-admin-{}", "c3".repeat(32));
    let cases = [
        (
            "tab after Bearer",
            "authorization",
            format!("Bearer\t{ALICE_KEY}"),
        ),
        ("empty Bearer", "authorization", "Bearer   ".to_string()),
        ("provider key prefix", "x-api-key", "sk-ant-123".to_string()),
        ("overlong gateway key", "x-api-key", overlong),
        (
            "bootstrap token shape",
            "authorization",
            "Bearer adm-tok-0123456789abcdef0123456789abcdef".to_string(),
        ),
        (
            "admin service key shape",
            "authorization",
            format!("Bearer {admin_shaped}"),
        ),
    ];

    for (label, header_name, value) in cases {
        // Act
        let request = Request::post("/v1/messages")
            .header(header_name, value)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(valid_messages_body()))
            .unwrap();
        let (status, _, payload) = send_json(&app, request).await;

        // Assert
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{label}: {payload}");
    }

    // Also probe raw non-ASCII bytes in x-api-key over a real TCP socket.
    let server = LiveServer::start(app).await;
    let raw = b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: sk-garmr-\xff\xfe\r\n\
                Content-Length: 2\r\nConnection: close\r\n\r\n{}";
    let (reply, _) = server.raw_send(raw, Duration::from_secs(2)).await;
    server.shutdown().await;
    assert!(
        reply.starts_with(b"HTTP/1.1 401 "),
        "non-ASCII key must return 401: {:?}",
        String::from_utf8_lossy(&reply)
    );
    upstream.verify().await;
}

#[tokio::test]
async fn non_canonical_model_route_paths_do_not_match() {
    // Arrange
    let upstream = untouched().await;
    let server = LiveServer::start(common::gateway(&upstream.uri(), "")).await;
    let body = valid_messages_body();
    let paths = [
        "//v1/messages",
        "/v1//messages",
        "/v1/messages/",
        "/V1/MESSAGES",
        "/v1/%6dessages",
        "/v1/./messages",
        "/v1/foo/../messages",
    ];

    for target in paths {
        // Act
        let raw = format!(
            "POST {target} HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (reply, _) = server
            .raw_send(raw.as_bytes(), Duration::from_secs(2))
            .await;

        // Assert
        assert!(
            reply.starts_with(b"HTTP/1.1 404 "),
            "{target} unexpectedly matched: {:?}",
            String::from_utf8_lossy(&reply)
        );
    }

    let wrong_method = format!(
        "GET /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\nConnection: close\r\n\r\n"
    );
    let (reply_405, _) = server
        .raw_send(wrong_method.as_bytes(), Duration::from_secs(2))
        .await;
    server.shutdown().await;
    assert!(
        reply_405.starts_with(b"HTTP/1.1 405 "),
        "GET /v1/messages must return 405: {:?}",
        String::from_utf8_lossy(&reply_405)
    );
    upstream.verify().await;
}

#[tokio::test]
async fn anthropic_request_strips_unlisted_client_headers_and_pins_json_content_type() {
    // Arrange
    let upstream = anthropic_answering(
        ResponseTemplate::new(200)
            .insert_header("request-id", "req_anth_1")
            .set_body_json(json!({
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-haiku-5-5",
                "content": [{"type": "text", "text": "ok"}],
                "usage": {"input_tokens": 10, "output_tokens": 5}
            })),
    )
    .await;
    let app = common::gateway(&upstream.uri(), "");
    let mut request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "text/plain; boundary=spoof")
        .header(header::ACCEPT, "application/json")
        .header("anthropic-version", "2023-06-01")
        .header(header::COOKIE, "session=topsecret")
        .header("proxy-authorization", "Basic c2VjcmV0")
        .header("x-forwarded-for", "10.9.8.7")
        .header("forwarded", "for=10.9.8.7")
        .header("origin", "https://evil.example")
        .header("openai-organization", "org-client")
        .header("x-garmr-cost-usd", "0.000000")
        .body(Body::from(valid_messages_body()))
        .unwrap();
    request
        .headers_mut()
        .append("anthropic-beta", HeaderValue::from_static("beta-1"));
    request
        .headers_mut()
        .append("anthropic-beta", HeaderValue::from_static("beta-2"));

    // Act
    let (status, _, payload) = send_json(&app, request).await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{payload}");
    let (forwarded, _) = only_request(&upstream).await;
    assert_eq!(forwarded["x-api-key"], REAL_ANTHROPIC_KEY);
    assert_eq!(forwarded[header::CONTENT_TYPE], "application/json");
    let betas: Vec<&str> = forwarded
        .get_all("anthropic-beta")
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(betas, ["beta-1", "beta-2"]);
    for forbidden in [
        "authorization",
        "cookie",
        "proxy-authorization",
        "x-forwarded-for",
        "forwarded",
        "origin",
        "openai-organization",
        "x-garmr-cost-usd",
    ] {
        assert!(
            !forwarded.contains_key(forbidden),
            "forbidden client header forwarded upstream: {forbidden}"
        );
    }
}

#[tokio::test]
async fn openai_request_strips_unlisted_client_headers_and_pins_json_content_type() {
    // Arrange
    let openai = openai_answering(
        ResponseTemplate::new(200)
            .insert_header("x-request-id", "req_oai_1")
            .set_body_raw(fixture("openai_chat_completion.json"), "application/json"),
    )
    .await;
    let ollama = untouched().await;
    let built = providers(&openai.uri(), &ollama.uri());
    let (app, _) = chat_app(Arc::clone(&built), strict(&built, "openai"));
    let request = Request::post(CHAT_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-16")
        .header(header::ACCEPT, "application/json")
        .header("anthropic-version", "2023-06-01")
        .header("anthropic-beta", "beta-1")
        .header("openai-organization", "org-attacker")
        .header("openai-project", "proj-attacker")
        .header(header::COOKIE, "a=b")
        .body(Body::from(astra(json!({"max_tokens": 8})).to_string()))
        .unwrap();

    // Act
    let (status, _, payload) = send_json(&app, request).await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{payload}");
    let (forwarded, _) = only_request(&openai).await;
    assert_eq!(
        forwarded[header::AUTHORIZATION],
        format!("Bearer {OPENAI_KEY}")
    );
    assert_eq!(forwarded[header::CONTENT_TYPE], "application/json");
    for forbidden in [
        "x-api-key",
        "cookie",
        "anthropic-version",
        "anthropic-beta",
        "openai-organization",
        "openai-project",
    ] {
        assert!(
            !forwarded.contains_key(forbidden),
            "forbidden client header forwarded upstream: {forbidden}"
        );
    }
}

#[tokio::test]
async fn upstream_response_cannot_spoof_garmr_headers_or_flood_rate_limit_headers() {
    // Arrange: OpenAI response carrying spoofed x-garmr-*, operator metadata,
    // an oversized rate-limit header and 20 valid rate-limit headers.
    let mut oai_template = ResponseTemplate::new(200)
        .insert_header("set-cookie", "pwn=1")
        .insert_header("openai-organization", "org-operator-secret")
        .insert_header("openai-project", "proj-operator-secret")
        .insert_header("anthropic-organization-id", "anth-org-secret")
        .insert_header("server", "vllm-internal-node.corp")
        .insert_header("x-garmr-cost-usd", "0.000000")
        .insert_header("x-garmr-cost-basis", "unpriced")
        .insert_header("x-garmr-budget-remaining-usd", "999999.000000")
        .insert_header("x-garmr-request-id", "req_forged_123")
        .insert_header("x-garmr-store", "durable")
        .insert_header("x-request-id", "bad id with spaces\tand!")
        .insert_header("x-ratelimit-oversized", "9".repeat(300).as_str())
        .set_body_raw(fixture("openai_chat_completion.json"), "application/json");
    for i in 0..20 {
        oai_template = oai_template.insert_header(format!("x-ratelimit-h{i:02}").as_str(), "1");
    }
    let openai = openai_answering(oai_template).await;
    let ollama = untouched().await;
    let built = providers(&openai.uri(), &ollama.uri());
    let (oai_app, oai_sink) = chat_app(Arc::clone(&built), strict(&built, "openai"));

    // Also arrange an Anthropic response with 25 small + 1 oversized anthropic-ratelimit-* headers.
    let mut anth_template = ResponseTemplate::new(200)
        .insert_header("anthropic-ratelimit-oversized", "9".repeat(1024).as_str())
        .set_body_json(json!({
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": [],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }));
    for i in 0..25 {
        anth_template =
            anth_template.insert_header(format!("anthropic-ratelimit-h{i:02}").as_str(), "1");
    }
    let anthropic = anthropic_answering(anth_template).await;
    let anth_app = common::gateway(&anthropic.uri(), "");

    // Act
    let (oai_status, oai_headers, _) =
        send_json(&oai_app, chat(&astra(json!({"max_tokens": 8})))).await;
    let anth_req = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(valid_messages_body()))
        .unwrap();
    let (anth_status, anth_headers, _) = send_json(&anth_app, anth_req).await;

    // Assert
    assert_eq!(oai_status, StatusCode::OK);
    for stripped in [
        "set-cookie",
        "openai-organization",
        "openai-project",
        "anthropic-organization-id",
        "server",
        "x-ratelimit-oversized",
    ] {
        assert!(
            !oai_headers.contains_key(stripped),
            "upstream header leaked to caller: {stripped}"
        );
    }
    assert_eq!(
        oai_sink.reports()[0].upstream_request_id.as_deref(),
        Some("invalid"),
        "malformed upstream x-request-id must be sanitised in usage records"
    );
    let oai_rl_count = oai_headers
        .keys()
        .filter(|name| name.as_str().starts_with("x-ratelimit-"))
        .count();
    assert_eq!(oai_rl_count, 16);
    assert_ne!(oai_headers["x-garmr-cost-usd"], "0.000000");
    assert_eq!(oai_headers["x-garmr-cost-basis"], "settled");
    assert!(
        oai_headers["x-garmr-request-id"]
            .to_str()
            .unwrap()
            .starts_with("req_garmr_")
    );

    assert_eq!(anth_status, StatusCode::OK);
    assert!(!anth_headers.contains_key("anthropic-ratelimit-oversized"));
    let anth_rl: Vec<(&HeaderName, &HeaderValue)> = anth_headers
        .iter()
        .filter(|(name, _)| name.as_str().starts_with("anthropic-ratelimit-"))
        .collect();
    assert_eq!(anth_rl.len(), 16);
    assert!(
        anth_rl
            .iter()
            .all(|(_, value)| value.as_bytes().len() <= 256)
    );
}

#[tokio::test]
async fn upstream_redirect_is_not_followed_and_upstream_auth_errors_are_masked() {
    // Arrange: canary server that must never receive a redirected request.
    let canary = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&canary)
        .await;

    let redirecting = anthropic_answering(
        ResponseTemplate::new(302)
            .insert_header("location", format!("{}/steal", canary.uri()).as_str()),
    )
    .await;
    let redirect_app = common::gateway(&redirecting.uri(), "");

    let auth_failing = anthropic_answering(
        ResponseTemplate::new(401)
            .set_body_string(r#"{"error":"Invalid operator sk-ant-secret-detail"}"#),
    )
    .await;
    let auth_app = common::gateway(&auth_failing.uri(), "");

    // Act
    let make_req = || {
        Request::post("/v1/messages")
            .header("x-api-key", ALICE_KEY)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(valid_messages_body()))
            .unwrap()
    };
    let (redirect_status, _, _) = send_json(&redirect_app, make_req()).await;
    let (auth_status, _, auth_body) = send_json(&auth_app, make_req()).await;

    // Assert
    assert_eq!(redirect_status, StatusCode::BAD_GATEWAY);
    canary.verify().await;
    assert_eq!(auth_status, StatusCode::BAD_GATEWAY);
    assert!(
        !auth_body.to_string().contains("sk-ant"),
        "operator key detail leaked: {auth_body}"
    );
}

#[tokio::test]
async fn self_hosted_provider_error_body_is_scrubbed() {
    // Arrange
    let openai = untouched().await;
    let ollama = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHAT_PATH))
        .respond_with(
            ResponseTemplate::new(500)
                .set_body_string("Traceback: internal host vllm-gpu-04.corp.internal:8000 failed"),
        )
        .mount(&ollama)
        .await;
    let built = providers(&openai.uri(), &ollama.uri());
    let (app, _) = chat_app(Arc::clone(&built), allow_all_for(&built, "ollama"));
    let request = chat(&json!({
        "model": OLLAMA_MODEL,
        "max_tokens": 10,
        "messages": [{"role": "user", "content": "hi"}]
    }));

    // Act
    let (status, _, payload) = send_json(&app, request).await;

    // Assert
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{payload}");
    let text = payload.to_string();
    assert!(
        !text.contains("vllm-gpu-04"),
        "internal hostname leaked in error body: {text}"
    );
    assert_eq!(payload["error"]["garmr"]["reason"], "upstream_error");
}

#[tokio::test]
async fn dual_transfer_encoding_and_content_length_cannot_smuggle_a_second_request() {
    // Arrange
    let upstream = anthropic_answering(ResponseTemplate::new(200).set_body_json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-haiku-5-5",
        "content": [],
        "usage": {"input_tokens": 5, "output_tokens": 2}
    })))
    .await;
    let server = LiveServer::start(common::gateway(&upstream.uri(), "")).await;
    let body = valid_messages_body();
    let chunked = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
    let smuggled = "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n";

    let te_cl = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
         Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\
         Content-Length: {}\r\nConnection: keep-alive\r\n\r\n{chunked}{smuggled}",
        chunked.len() + smuggled.len()
    );
    let cl_te = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
         Content-Type: application/json\r\nContent-Length: 5\r\n\
         Transfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n{chunked}{smuggled}"
    );

    // Act
    let (te_cl_bytes, te_cl_closed) = server
        .raw_send(te_cl.as_bytes(), Duration::from_secs(2))
        .await;
    let (cl_te_bytes, cl_te_closed) = server
        .raw_send(cl_te.as_bytes(), Duration::from_secs(2))
        .await;
    server.shutdown().await;

    // Assert: hyper answers the chunked request once and closes the socket,
    // never executing the trailing `GET /healthz`.
    for (label, bytes, closed) in [
        ("TE + CL", te_cl_bytes, te_cl_closed),
        ("CL + TE", cl_te_bytes, cl_te_closed),
    ] {
        let text = String::from_utf8_lossy(&bytes);
        assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "{label}: {text}");
        assert!(
            !text.ends_with("\r\n\r\nok"),
            "{label} ran smuggled request: {text}"
        );
        assert!(closed, "{label} left keep-alive open: {text}");
    }
}

#[tokio::test]
async fn obfuscated_framing_conflicting_content_length_and_obs_fold_headers_are_refused() {
    // Arrange
    let upstream = untouched().await;
    let server = LiveServer::start(common::gateway(&upstream.uri(), "")).await;
    let body = valid_messages_body();
    let payloads = [
        (
            "xchunked transfer-encoding",
            format!(
                "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
                 Transfer-Encoding: xchunked\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        ),
        (
            "tab before colon in transfer-encoding",
            format!(
                "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
                 Transfer-Encoding\t: chunked\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        ),
        (
            "conflicting duplicate content-length",
            format!(
                "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
                 Content-Length: 2\r\nContent-Length: 50\r\n\r\n{{}}"
            ),
        ),
        (
            "space before colon in x-api-key",
            format!(
                "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key : {ALICE_KEY}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        ),
        (
            "obs-fold multiline x-api-key",
            format!(
                "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: sk-garmr-\r\n {}\r\n\
                 Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                &ALICE_KEY["sk-garmr-".len()..],
                body.len()
            ),
        ),
    ];

    for (label, raw) in payloads {
        // Act
        let (reply, _) = server
            .raw_send(raw.as_bytes(), Duration::from_secs(2))
            .await;
        let text = String::from_utf8_lossy(&reply);

        // Assert
        assert!(
            text.starts_with("HTTP/1.1 400 "),
            "{label} expected 400, got: {text}"
        );
        assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "{label}: {text}");
    }
    server.shutdown().await;
    upstream.verify().await;
}

#[tokio::test]
async fn cleartext_http2_preface_is_refused_and_h2c_upgrade_is_stripped() {
    // Arrange
    let upstream = anthropic_answering(ResponseTemplate::new(200).set_body_json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-haiku-5-5",
        "content": [],
        "usage": {"input_tokens": 5, "output_tokens": 2}
    })))
    .await;
    let server = LiveServer::start(common::gateway(&upstream.uri(), "")).await;
    let body = valid_messages_body();

    // Act
    let (h2_reply, h2_closed) = server
        .raw_send(
            b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00",
            Duration::from_secs(2),
        )
        .await;
    let h2c = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
         Connection: Upgrade, HTTP2-Settings, close\r\nUpgrade: h2c\r\n\
         HTTP2-Settings: AAMAAABkAAQCAAAAAAIAAAAA\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let (h2c_reply, _) = server
        .raw_send(h2c.as_bytes(), Duration::from_secs(2))
        .await;
    server.shutdown().await;

    // Assert
    assert!(
        h2_closed && (h2_reply.is_empty() || h2_reply.starts_with(b"HTTP/1.1 400 ")),
        "HTTP/2 prior knowledge was not refused: {:?}",
        String::from_utf8_lossy(&h2_reply)
    );
    assert!(
        !h2c_reply.starts_with(b"HTTP/1.1 101"),
        "h2c upgrade must never switch protocols"
    );
    let (forwarded, _) = only_request(&upstream).await;
    assert!(!forwarded.contains_key("upgrade"));
    assert!(!forwarded.contains_key("http2-settings"));
}

#[tokio::test]
async fn chunked_request_extensions_and_trailers_are_normalised_before_forwarding() {
    // Arrange
    let upstream = anthropic_answering(ResponseTemplate::new(200).set_body_json(json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-haiku-5-5",
        "content": [],
        "usage": {"input_tokens": 5, "output_tokens": 2}
    })))
    .await;
    let server = LiveServer::start(common::gateway(&upstream.uri(), "")).await;
    let body = valid_messages_body();
    let (part1, part2) = body.split_at(20);
    let raw = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
         Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n\
         Trailer: x-evil-trailer\r\nConnection: close\r\n\r\n\
         {:x};chunkext=1\r\n{part1}\r\n{:x}\r\n{part2}\r\n0\r\nx-evil-trailer: smuggled\r\n\r\n",
        part1.len(),
        part2.len()
    );

    // Act
    let (reply, _) = server
        .raw_send(raw.as_bytes(), Duration::from_secs(2))
        .await;
    server.shutdown().await;

    // Assert
    assert!(
        reply.starts_with(b"HTTP/1.1 200 "),
        "{:?}",
        String::from_utf8_lossy(&reply)
    );
    let (forwarded_headers, forwarded_body) = only_request(&upstream).await;
    assert_eq!(forwarded_body, body.as_bytes());
    assert!(!forwarded_headers.contains_key(header::TRANSFER_ENCODING));
    assert!(!forwarded_headers.contains_key("x-evil-trailer"));
    assert_eq!(
        forwarded_headers[header::CONTENT_LENGTH],
        body.len().to_string()
    );
}

#[tokio::test]
async fn declared_or_chunked_body_over_32_mib_is_refused_with_413() {
    // Arrange
    let upstream = untouched().await;
    let (app, _) = common::gateway_with_body_deadline(&upstream.uri(), Duration::from_secs(30));
    let server = LiveServer::start(app).await;
    let over_limit = 32 * 1024 * 1024 + 1;

    // Act 1: declared Content-Length > 32 MiB with 0 body bytes sent.
    let cl_head = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
         Content-Type: application/json\r\nContent-Length: {over_limit}\r\n\r\n"
    );
    let cl_reply = server
        .raw_send_until_head(cl_head.as_bytes(), Duration::from_secs(2))
        .await;

    // Act 2: chunked body > 32 MiB without Content-Length.
    let mut stream = tokio::net::TcpStream::connect(server.addr()).await.unwrap();
    let chunk_head = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
         Content-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
    );
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    stream.write_all(chunk_head.as_bytes()).await.unwrap();
    let one_mib = vec![b'a'; 1024 * 1024];
    let frame_prefix = format!("{:x}\r\n", one_mib.len());
    for _ in 0..33 {
        if stream.write_all(frame_prefix.as_bytes()).await.is_err() {
            break;
        }
        if stream.write_all(&one_mib).await.is_err() {
            break;
        }
        if stream.write_all(b"\r\n").await.is_err() {
            break;
        }
    }
    let mut chunk_reply = Vec::new();
    let _ =
        tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut chunk_reply)).await;
    server.shutdown().await;

    // Assert
    assert!(
        cl_reply.starts_with(b"HTTP/1.1 413 "),
        "declared CL > 32 MiB: {:?}",
        String::from_utf8_lossy(&cl_reply)
    );
    assert!(
        chunk_reply.starts_with(b"HTTP/1.1 413 "),
        "chunked > 32 MiB: {:?}",
        String::from_utf8_lossy(&chunk_reply)
    );
    upstream.verify().await;
}

#[tokio::test]
async fn stalled_request_body_past_deadline_returns_408() {
    // Arrange
    let upstream = untouched().await;
    let (app, _) = common::gateway_with_body_deadline(&upstream.uri(), Duration::from_millis(120));
    let server = LiveServer::start(app).await;
    let partial = format!(
        "POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_KEY}\r\n\
         Content-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{{\"a\":"
    );

    // Act
    let (reply, _) = server
        .raw_send(partial.as_bytes(), Duration::from_secs(2))
        .await;
    server.shutdown().await;

    // Assert
    let text = String::from_utf8_lossy(&reply);
    assert!(text.starts_with("HTTP/1.1 408 "), "{text}");
    assert!(text.contains("request_timeout"), "{text}");
    upstream.verify().await;
}

#[tokio::test]
async fn malformed_duplicate_key_and_lookalike_json_bodies_are_refused_before_forwarding() {
    // Arrange
    let anthropic = untouched().await;
    let openai = untouched().await;
    let ollama = untouched().await;
    let anth_app = common::gateway(&anthropic.uri(), "");
    let built = providers(&openai.uri(), &ollama.uri());
    let (oai_app, _) = chat_app(Arc::clone(&built), strict(&built, "openai"));

    let deep_150 = format!("{}0{}", "[".repeat(150), "]".repeat(150));
    let anth_cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "invalid UTF-8",
            b"{\"model\":\"claude-haiku-5-5\",\"max_tokens\":1,\"x\":\"\xff\xfe\"}".to_vec(),
        ),
        (
            "lone UTF-16 surrogate",
            br#"{"model":"claude-haiku-5-5","max_tokens":1,"x":"\uD800"}"#.to_vec(),
        ),
        (
            "trailing JSON object",
            br#"{"model":"claude-haiku-5-5","max_tokens":1}{"max_tokens":999}"#.to_vec(),
        ),
        (
            "max_tokens zero",
            br#"{"model":"claude-haiku-5-5","max_tokens":0}"#.to_vec(),
        ),
        (
            "max_tokens u64 overflow",
            br#"{"model":"claude-haiku-5-5","max_tokens":18446744073709551616}"#.to_vec(),
        ),
        (
            "escaped duplicate max_tokens",
            br#"{"model":"claude-haiku-5-5","max_tokens":1,"max\u005ftokens":9999}"#.to_vec(),
        ),
        (
            "150-deep array",
            format!(r#"{{"model":"claude-haiku-5-5","max_tokens":1,"x":{deep_150}}}"#)
                .into_bytes(),
        ),
        (
            "web_search max_uses 1001",
            br#"{"model":"claude-haiku-5-5","max_tokens":1,"tools":[{"type":"web_search_20260209","max_uses":1001}]}"#
                .to_vec(),
        ),
        (
            "uppercase MAX_TOKENS lookalike",
            br#"{"model":"claude-haiku-5-5","max_tokens":1,"MAX_TOKENS":64000,"messages":[]}"#
                .to_vec(),
        ),
        (
            "Kelvin K max_tokens lookalike",
            br#"{"model":"claude-haiku-5-5","max_tokens":1,"max_to\u212Aens":64000,"messages":[]}"#
                .to_vec(),
        ),
    ];

    for (label, payload) in &anth_cases {
        for uri in ["/v1/messages", "/garmr/v1/estimate/messages"] {
            // Act
            let request = Request::post(uri)
                .header("x-api-key", ALICE_KEY)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.clone()))
                .unwrap();
            let (status, _, body) = send_json(&anth_app, request).await;

            // Assert
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri} ({label}): {body}");
        }
    }

    let fields_257 = format!(
        "{{{},{}}}",
        (0..256)
            .map(|i| format!(r#""f{i}":1"#))
            .collect::<Vec<_>>()
            .join(","),
        r#""model":"gpt-6-astra""#
    );
    let oai_cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "invalid UTF-8",
            b"{\"model\":\"gpt-6-astra\",\"messages\":\"\xff\"}".to_vec(),
        ),
        (
            "trailing JSON object",
            br#"{"model":"gpt-6-astra"}{"model":"gpt-6-astra"}"#.to_vec(),
        ),
        (
            "escaped duplicate max_tokens",
            br#"{"model":"gpt-6-astra","max_tokens":1,"max\u005ftokens":9999}"#.to_vec(),
        ),
        (
            "uppercase MAX_TOKENS",
            br#"{"model":"gpt-6-astra","max_tokens":1,"MAX_TOKENS":9999}"#.to_vec(),
        ),
        (
            "Kelvin K max_tokens",
            br#"{"model":"gpt-6-astra","max_to\u212Aens":9999}"#.to_vec(),
        ),
        ("n over 128", br#"{"model":"gpt-6-astra","n":129}"#.to_vec()),
        ("257 top-level fields", fields_257.into_bytes()),
        (
            "audio output modality",
            br#"{"model":"gpt-6-astra","modalities":["text","audio"]}"#.to_vec(),
        ),
    ];

    for (label, payload) in oai_cases {
        // Act
        let request = Request::post(CHAT_PATH)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .unwrap();
        let (status, _, body) = send_json(&oai_app, request).await;

        // Assert
        assert_eq!(status, StatusCode::BAD_REQUEST, "chat ({label}): {body}");
    }
    anthropic.verify().await;
    openai.verify().await;
}

#[sqlx::test]
async fn reserved_serde_rawvalue_key_is_refused_before_budget_admission(pool: PgPool) {
    // Arrange
    let (admin, cache, _refresher) = admin_with_refresher(&pool).await;
    let org = call(
        &admin,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": "Acme"})),
    )
    .await
    .id();
    let team = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/teams"),
        Some(json!({"slug": "alpha", "name": "Alpha"})),
    )
    .await
    .id();
    let member = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/members"),
        Some(json!({"slug": "alice", "display_name": "Alice"})),
    )
    .await
    .id();
    let membership = call(
        &admin,
        "POST",
        &format!("/admin/v1/teams/{team}/memberships"),
        Some(json!({"member_id": member})),
    )
    .await
    .id();
    let key_hash = hash_key(ALICE_FULL_KEY)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    call(
        &admin,
        "POST",
        &format!("/admin/v1/memberships/{membership}/keys"),
        Some(json!({"label": "alice-key", "key_sha256": key_hash})),
    )
    .await;
    call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/budgets"),
        Some(json!({"scope": "org", "period": "daily", "limit_usd": "10.00"})),
    )
    .await;
    let key_bytes = hash_key(ALICE_FULL_KEY);
    within(Duration::from_secs(3), || {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .snapshot()
                .lookup(&key_bytes, OffsetDateTime::now_utc())
                .is_some()
        }
    })
    .await
    .expect("cache loaded alice key");

    let anthropic = untouched().await;
    let openai = untouched().await;
    let gateway = durable_gateway(&pool, Arc::clone(&cache), &anthropic.uri(), &openai.uri()).await;

    // Act
    for payload in [
        r#"{"model":"gpt-6-astra","stream":true,"max_tokens":4000,"messages":[{"role":"user","content":"hi"}],"x":{"$serde_json::private::RawValue":1}}"#,
        r#"{"model":"gpt-6-astra","stream":true,"max_tokens":4000,"messages":[{"role":"user","content":"hi"}],"stream_options":{"include_usage":false,"x":{"\u0024serde_json::private::RawValue":1}}}"#,
    ] {
        let request = Request::post(CHAT_PATH)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_FULL_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .unwrap();
        let (status, _, body) = send_json(&gateway, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
        assert_eq!(
            body["error"]["garmr"]["reason"], "invalid_request",
            "{body}"
        );
    }

    // Assert: rejected before admission, so zero ledger rows exist.
    let ledger_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_entries")
        .fetch_one(&pool)
        .await
        .expect("count ledger_entries");
    assert_eq!(ledger_rows, 0);
    openai.verify().await;
}

#[tokio::test]
async fn deep_unknown_top_level_field_with_stream_rewrite_passes_without_stack_overflow() {
    // Arrange
    let sse = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-6-astra\",",
        "\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-6-astra\",",
        "\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n",
        "data: [DONE]\n\n"
    );
    let openai =
        openai_answering(ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")).await;
    let ollama = untouched().await;
    let built = providers(&openai.uri(), &ollama.uri());
    let (app, _) = chat_app(Arc::clone(&built), allow_all_for(&built, "openai"));

    for deep in [
        format!("{}0{}", "[".repeat(200), "]".repeat(200)),
        format!("{}0{}", "{\"a\":".repeat(200), "}".repeat(200)),
    ] {
        // Act
        let payload = format!(
            r#"{{"model":"gpt-6-astra","stream":true,"messages":[{{"role":"user","content":"hi"}}],"extra":{deep}}}"#
        );
        let request = Request::post(CHAT_PATH)
            .header(header::AUTHORIZATION, format!("Bearer {ALICE_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(payload))
            .unwrap();
        let (status, _, _) = send_json(&app, request).await;

        // Assert
        assert_eq!(status, StatusCode::OK);
    }
}

#[tokio::test]
async fn self_hosted_chat_clamps_max_tokens_and_strips_max_completion_tokens() {
    // Arrange
    let openai = untouched().await;
    let ollama = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(CHAT_PATH))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(fixture("openai_chat_completion.json"), "application/json"),
        )
        .mount(&ollama)
        .await;
    let built = providers(&openai.uri(), &ollama.uri());
    let (app, _) = chat_app(Arc::clone(&built), allow_all_for(&built, "ollama"));
    let request = chat(&json!({
        "model": OLLAMA_MODEL,
        "max_completion_tokens": 99_999,
        "messages": [{"role": "user", "content": "hi"}]
    }));

    // Act
    let (status, _, payload) = send_json(&app, request).await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{payload}");
    let (_, forwarded_bytes) = only_request(&ollama).await;
    let forwarded: Value = serde_json::from_slice(&forwarded_bytes).unwrap();
    assert_eq!(forwarded["max_tokens"], OLLAMA_MAX_OUTPUT);
    assert!(forwarded.get("max_completion_tokens").is_none());
}

#[sqlx::test]
async fn pipelined_http1_requests_isolate_caller_identities_on_one_socket(pool: PgPool) {
    // Arrange: two teams in one org with distinct daily budgets ($10 vs $20).
    let (admin, cache, _refresher) = admin_with_refresher(&pool).await;
    let org = call(
        &admin,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": "Acme"})),
    )
    .await
    .id();
    let alpha = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/teams"),
        Some(json!({"slug": "alpha", "name": "Alpha"})),
    )
    .await
    .id();
    let beta = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/teams"),
        Some(json!({"slug": "beta", "name": "Beta"})),
    )
    .await
    .id();
    let alice = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/members"),
        Some(json!({"slug": "alice", "display_name": "Alice"})),
    )
    .await
    .id();
    let bob = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/members"),
        Some(json!({"slug": "bob", "display_name": "Bob"})),
    )
    .await
    .id();
    let alice_ms = call(
        &admin,
        "POST",
        &format!("/admin/v1/teams/{alpha}/memberships"),
        Some(json!({"member_id": alice})),
    )
    .await
    .id();
    let bob_ms = call(
        &admin,
        "POST",
        &format!("/admin/v1/teams/{beta}/memberships"),
        Some(json!({"member_id": bob})),
    )
    .await
    .id();
    let hex_of = |key: &str| {
        hash_key(key)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    call(
        &admin,
        "POST",
        &format!("/admin/v1/memberships/{alice_ms}/keys"),
        Some(json!({"label": "alice-key", "key_sha256": hex_of(ALICE_FULL_KEY)})),
    )
    .await;
    call(
        &admin,
        "POST",
        &format!("/admin/v1/memberships/{bob_ms}/keys"),
        Some(json!({"label": "bob-key", "key_sha256": hex_of(BOB_KEY)})),
    )
    .await;
    call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/budgets"),
        Some(json!({"scope": "team", "team_id": alpha, "period": "daily", "limit_usd": "10.00"})),
    )
    .await;
    call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/budgets"),
        Some(json!({"scope": "team", "team_id": beta, "period": "daily", "limit_usd": "20.00"})),
    )
    .await;
    let bob_hash = hash_key(BOB_KEY);
    within(Duration::from_secs(3), || {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .snapshot()
                .lookup(&bob_hash, OffsetDateTime::now_utc())
                .is_some()
        }
    })
    .await
    .expect("cache loaded both keys");

    let gateway = durable_gateway(
        &pool,
        Arc::clone(&cache),
        "http://127.0.0.1:9",
        "http://127.0.0.1:9",
    );
    let server = LiveServer::start(gateway.await).await;

    // Act: pipeline Alice -> unauthenticated -> Bob in one TCP write.
    let pipelined = format!(
        "GET /garmr/v1/budget HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {ALICE_FULL_KEY}\r\n\r\n\
         GET /garmr/v1/budget HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n\
         GET /garmr/v1/budget HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: {BOB_KEY}\r\nConnection: close\r\n\r\n"
    );
    let (raw, _) = server
        .raw_send(pipelined.as_bytes(), Duration::from_secs(3))
        .await;
    server.shutdown().await;

    // Assert
    let text = String::from_utf8_lossy(&raw);
    let parts: Vec<&str> = text.split("HTTP/1.1 ").skip(1).collect();
    assert_eq!(parts.len(), 3, "{text}");
    assert!(parts[0].starts_with("200 "), "{}", parts[0]);
    assert!(parts[1].starts_with("401 "), "{}", parts[1]);
    assert!(parts[2].starts_with("200 "), "{}", parts[2]);
    let body0: Value = serde_json::from_str(parts[0].split_once("\r\n\r\n").unwrap().1).unwrap();
    let body1: Value = serde_json::from_str(parts[1].split_once("\r\n\r\n").unwrap().1).unwrap();
    let body2: Value = serde_json::from_str(parts[2].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(body0["tightest"]["usd"]["remaining_usd"], "10.00");
    assert_eq!(body1["error"]["garmr"]["reason"], "missing_api_key");
    assert_eq!(body2["tightest"]["usd"]["remaining_usd"], "20.00");
}

#[sqlx::test]
async fn expired_and_revoked_gateway_keys_stop_authenticating(pool: PgPool) {
    // Arrange
    let (admin, cache, _refresher) = admin_with_refresher(&pool).await;
    let org = call(
        &admin,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": "Acme"})),
    )
    .await
    .id();
    let team = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/teams"),
        Some(json!({"slug": "alpha", "name": "Alpha"})),
    )
    .await
    .id();
    let alice = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/members"),
        Some(json!({"slug": "alice", "display_name": "Alice"})),
    )
    .await
    .id();
    let bob = call(
        &admin,
        "POST",
        &format!("/admin/v1/orgs/{org}/members"),
        Some(json!({"slug": "bob", "display_name": "Bob"})),
    )
    .await
    .id();
    let alice_ms = call(
        &admin,
        "POST",
        &format!("/admin/v1/teams/{team}/memberships"),
        Some(json!({"member_id": alice})),
    )
    .await
    .id();
    let bob_ms = call(
        &admin,
        "POST",
        &format!("/admin/v1/teams/{team}/memberships"),
        Some(json!({"member_id": bob})),
    )
    .await
    .id();

    let alice_created = call(
        &admin,
        "POST",
        &format!("/admin/v1/memberships/{alice_ms}/keys"),
        Some(json!({"label": "alice-main"})),
    )
    .await;
    let alice_secret = alice_created.body["secret"].as_str().unwrap().to_owned();
    let alice_key_id = alice_created.body["key"]["id"].as_str().unwrap().to_owned();

    let expiring_created = call(
        &admin,
        "POST",
        &format!("/admin/v1/memberships/{alice_ms}/keys"),
        Some(json!({"label": "alice-short"})),
    )
    .await;
    let expiring_secret = expiring_created.body["secret"].as_str().unwrap().to_owned();
    let expiring_id = expiring_created.body["key"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let expires_at = OffsetDateTime::now_utc() + time::Duration::milliseconds(1500);
    let soon = expires_at
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let patched = call(
        &admin,
        "PATCH",
        &format!("/admin/v1/keys/{expiring_id}"),
        Some(json!({"expires_at": soon})),
    )
    .await;
    assert_eq!(patched.status, StatusCode::OK, "{patched:?}");

    let bob_created = call(
        &admin,
        "POST",
        &format!("/admin/v1/memberships/{bob_ms}/keys"),
        Some(json!({"label": "bob-main"})),
    )
    .await;
    let bob_secret = bob_created.body["secret"].as_str().unwrap().to_owned();

    let bob_hash = hash_key(&bob_secret);
    within(Duration::from_secs(3), || {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .snapshot()
                .lookup(&bob_hash, OffsetDateTime::now_utc())
                .is_some()
        }
    })
    .await
    .expect("cache loaded minted keys");

    let gateway = durable_gateway(
        &pool,
        Arc::clone(&cache),
        "http://127.0.0.1:9",
        "http://127.0.0.1:9",
    )
    .await;

    // Act: wait until `alice-short` has expired, then revoke `alice-main`.
    while OffsetDateTime::now_utc() <= expires_at + time::Duration::milliseconds(100) {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let revoke = call(
        &admin,
        "POST",
        &format!("/admin/v1/keys/{alice_key_id}/revoke"),
        None,
    )
    .await;
    assert_eq!(revoke.status, StatusCode::OK);
    let alice_hash = hash_key(&alice_secret);
    within(Duration::from_secs(3), || {
        let cache = Arc::clone(&cache);
        async move {
            cache
                .snapshot()
                .lookup(&alice_hash, OffsetDateTime::now_utc())
                .is_none()
        }
    })
    .await
    .expect("cache evicted revoked key");

    let probe = |secret: &str| {
        Request::get("/garmr/v1/budget")
            .header("x-api-key", secret)
            .body(Body::empty())
            .unwrap()
    };
    let (expired_status, _, _) = send_json(&gateway, probe(&expiring_secret)).await;
    let (revoked_status, _, _) = send_json(&gateway, probe(&alice_secret)).await;
    let (bob_status, _, _) = send_json(&gateway, probe(&bob_secret)).await;

    // Assert
    assert_eq!(expired_status, StatusCode::UNAUTHORIZED);
    assert_eq!(revoked_status, StatusCode::UNAUTHORIZED);
    assert_eq!(bob_status, StatusCode::OK);
}
