//! The gateway's output uses the new names: no alias, no notice, just
//! `member` wherever a budget's owner is named. A seeded gateway (ephemeral
//! mode, a member budget) answers on both routes in both error shapes, logs
//! its usage line, and counts the `member` metrics label.

use std::sync::Arc;

use axum::{
    Router,
    body::Body,
    http::{HeaderMap, Request, StatusCode, header},
};
use garmr::{
    AppState,
    admin::seed::Seed,
    build_app,
    config::{ALLOW_EPHEMERAL_ENV, ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    control::ControlCache,
    identity::hash_key,
    metrics::Metrics,
    metrics_api::{MetricsState, build_metrics_app},
    provider::Providers,
    store::memory_store,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use crate::aliases::{LOG, common, env, watch_log};

const KEY: &str = "sk-garmr-3333333333333333333333333333333333333333333333333333333333333333";
const ANTHROPIC_KEY: &str = "sk-ant-gateway-alias-test";
const OPENAI_KEY_ENV: &str = "OPENAI_API_KEY";
const OPENAI_KEY: &str = "sk-openai-gateway-alias-test";
/// Room for a Haiku or Astra request with a small output cap.
const PLENTY_USD: &str = "5.00";
/// Less than any request's estimate: strict admission refuses every one.
const ONE_MICRO_USD: &str = "0.000001";
const TOKEN_LIMIT: u64 = 10_000_000;

/// A reply as the client saw it: status, headers and body.
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    /// The ID the gateway gave the request, as its usage record carries it.
    fn request_id(&self) -> String {
        self.headers["x-garmr-request-id"]
            .to_str()
            .expect("a request ID")
            .to_owned()
    }

    /// Every header and the body, for the scan for an old name.
    fn everything(&self) -> String {
        format!("{:?}\n{}", self.headers, self.body)
    }
}

async fn ask(app: &Router, request: Request<Body>) -> Answer {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.unwrap().to_bytes();
    Answer {
        status: parts.status,
        headers: parts.headers,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

fn messages() -> Request<Body> {
    let body = json!({
        "model": "claude-haiku-5-5",
        "max_tokens": 1000,
        "messages": [{"role": "user", "content": "hi"}],
    });
    Request::post("/v1/messages")
        .header("x-api-key", KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn chat() -> Request<Body> {
    let body = json!({
        "model": "gpt-6-astra",
        "max_completion_tokens": 100,
        "messages": [{"role": "user", "content": "hi"}],
    });
    Request::post("/v1/chat/completions")
        .header(header::AUTHORIZATION, format!("Bearer {KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn my_budget() -> Request<Body> {
    Request::get("/garmr/v1/budget")
        .header("x-api-key", KEY)
        .body(Body::empty())
        .unwrap()
}

/// Fake Anthropic and OpenAI servers that answer exactly the given number
/// of requests each.
async fn upstreams(anthropic_calls: u64, openai_calls: u64) -> (MockServer, MockServer) {
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-haiku-5-5",
            "usage": {"input_tokens": 1000, "output_tokens": 500},
        })))
        .expect(anthropic_calls)
        .mount(&anthropic)
        .await;
    let openai = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "application/json")
                .set_body_string(
                    std::fs::read_to_string("tests/fixtures/openai_chat_completion.json")
                        .expect("fixture"),
                ),
        )
        .expect(openai_calls)
        .mount(&openai)
        .await;
    (anthropic, openai)
}

/// Both providers, as `[[providers]]` entries, at the two fakes.
fn providers(anthropic: &MockServer, openai: &MockServer) -> Arc<Providers> {
    let source = format!(
        r#"
[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "{}"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{}/v1"
api_key_env = "{OPENAI_KEY_ENV}"
catalog = "openai"
"#,
        anthropic.uri(),
        openai.uri()
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some(ANTHROPIC_KEY.to_owned()),
        OPENAI_KEY_ENV => Some(OPENAI_KEY.to_owned()),
        ALLOW_EPHEMERAL_ENV => Some("1".to_owned()),
        _ => None,
    })
    .expect("valid config");
    Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    )
}

/// The gateway as `main` builds it in ephemeral mode from a seed whose one
/// member, alice, has a daily budget of `limit_usd` dollars (and a token
/// budget), written with the new names only.
fn seeded_gateway(providers: Arc<Providers>, limit_usd: &str) -> Router {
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
limit_usd = "{limit_usd}"
limit_tokens = {TOKEN_LIMIT}
"#,
        hex::encode(hash_key(KEY))
    ))
    .expect("seed");
    assert!(seed.deprecations().is_empty(), "new names only");
    let snapshot = seed
        .snapshot(&providers.catalogs(), time::UtcDateTime::now())
        .expect("snapshot");
    let cache = Arc::new(ControlCache::new(snapshot));
    let (gate, sink) = memory_store(Arc::clone(&cache), 10);
    build_app(
        AppState::from_providers(cache, providers, Arc::new(gate)).with_usage_sink(Arc::new(
            garmr::record::outbox::Outbox::gateway(None, Arc::new(sink)),
        )),
    )
}

#[tokio::test]
async fn a_member_budget_is_named_member_in_the_headers_and_the_budget_endpoint() {
    // Arrange
    let (anthropic, openai) = upstreams(1, 1).await;
    let app = seeded_gateway(providers(&anthropic, &openai), PLENTY_USD);

    // Act
    let claude = ask(&app, messages()).await;
    let gpt = ask(&app, chat()).await;
    let mine = ask(&app, my_budget()).await;

    // Assert: both routes name the member budget, for dollars and tokens.
    for (route, answer) in [("messages", &claude), ("chat", &gpt)] {
        assert_eq!(answer.status, StatusCode::OK, "{route}: {}", answer.body);
        for name in [
            "x-garmr-budget-remaining-usd-for",
            "x-garmr-budget-remaining-tokens-for",
        ] {
            assert_eq!(answer.headers[name], "member/daily", "{route}: {name}");
        }
    }
    let view = mine.json();
    assert_eq!(view["budgets"][0]["scope"], "member", "{view}");
    assert_eq!(view["tightest"]["usd"]["scope"], "member", "{view}");
    assert_eq!(view["tightest"]["tokens"]["scope"], "member", "{view}");
    for answer in [&claude, &gpt, &mine] {
        assert!(
            !answer.everything().contains("developer"),
            "{}",
            answer.everything()
        );
    }
}

#[tokio::test]
async fn an_exhausted_member_budget_says_member_in_both_error_shapes() {
    // Arrange: nothing reaches the providers.
    let (anthropic, openai) = upstreams(0, 0).await;
    let app = seeded_gateway(providers(&anthropic, &openai), ONE_MICRO_USD);

    // Act
    let claude = ask(&app, messages()).await;
    let gpt = ask(&app, chat()).await;

    // Assert: Anthropic's shape, then OpenAI's.
    assert_eq!(claude.status, StatusCode::FORBIDDEN, "{}", claude.body);
    assert_eq!(gpt.status, StatusCode::FORBIDDEN, "{}", gpt.body);
    for answer in [&claude, &gpt] {
        assert_eq!(answer.headers["x-garmr-budget-exhausted"], "member/daily");
        assert_eq!(
            answer.json()["error"]["message"],
            "daily budget exhausted for this member"
        );
        assert!(
            !answer.everything().contains("developer"),
            "{}",
            answer.everything()
        );
    }
    assert_eq!(claude.json()["error"]["type"], "permission_error");
    assert_eq!(gpt.json()["error"]["type"], "insufficient_quota");
}

#[tokio::test]
async fn the_usage_log_line_has_a_member_field_and_no_developer_field() {
    // Arrange
    let (anthropic, openai) = upstreams(1, 0).await;
    let app = seeded_gateway(providers(&anthropic, &openai), PLENTY_USD);
    let refused_app = seeded_gateway(providers(&anthropic, &openai), ONE_MICRO_USD);
    watch_log();

    // Act: one request that is sent, one that is refused.
    let sent = ask(&app, messages()).await;
    let refused = ask(&refused_app, chat()).await;

    // Assert
    assert_eq!(sent.status, StatusCode::OK, "{}", sent.body);
    assert_eq!(refused.status, StatusCode::FORBIDDEN, "{}", refused.body);
    let ids = [sent.request_id(), refused.request_id()];
    let ours: Vec<String> = LOG
        .text()
        .lines()
        .filter(|line| ids.iter().any(|id| line.contains(id.as_str())))
        .map(str::to_owned)
        .collect();
    assert_eq!(ours.len(), 2, "one usage record per request: {ours:?}");
    for line in &ours {
        let entry: Value = serde_json::from_str(line).expect("a JSON line");
        assert_eq!(entry["target"], "usage", "{line}");
        assert_eq!(entry["fields"]["member"], "alice", "{line}");
        assert!(entry["fields"].get("developer").is_none(), "{line}");
        assert!(!line.contains("developer"), "{line}");
    }
}

#[tokio::test]
async fn a_config_with_per_member_labels_requests_by_member() {
    // Arrange: the metrics switch, as the config spells it now.
    let config = Config::parse(
        "[server]\nlisten_addr = \"127.0.0.1:8080\"\n\
         [metrics]\nlisten_addr = \"127.0.0.1:9464\"\nper_member = true\n",
        env(&[
            (ANTHROPIC_API_KEY_ENV, ANTHROPIC_KEY),
            (DATABASE_URL_ENV, "postgres://localhost/unused"),
        ]),
    )
    .expect("valid config");
    assert!(config.deprecations.is_empty());
    let per_member = config.metrics.as_ref().expect("metrics").per_developer;
    let metrics = Arc::new(Metrics::new(per_member));
    let anthropic = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-sonnet-5-5",
            "usage": {"input_tokens": 3, "output_tokens": 2},
        })))
        .mount(&anthropic)
        .await;
    let gateway = common::gateway_with_metrics(
        &anthropic.uri(),
        common::gate::allow_all(),
        Arc::clone(&metrics),
    );
    let request = Request::post("/v1/messages")
        .header("x-api-key", common::ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "model": "claude-sonnet-5-5",
                "max_tokens": 100,
                "messages": [{"role": "user", "content": "hi"}],
            })
            .to_string(),
        ))
        .unwrap();

    // Act
    let reply = ask(&gateway, request).await;
    let cache = Arc::new(ControlCache::new(garmr::control::ControlSnapshot::new([])));
    let scraper = build_metrics_app(MetricsState::new(metrics, None, cache, None));
    let scrape = ask(
        &scraper,
        Request::get("/metrics").body(Body::empty()).unwrap(),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::OK, "{}", reply.body);
    assert_eq!(scrape.status, StatusCode::OK);
    assert!(scrape.body.contains("member=\"alice\""), "{}", scrape.body);
    assert!(!scrape.body.contains("developer"), "{}", scrape.body);
}
