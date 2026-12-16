//! Milestone 5b slice 1: rate limits (RPM and TPM per key, member, team,
//! and shared per-provider TPM ceiling).

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use futures_util::future::BoxFuture;
use garmr::{
    AppState,
    admin::seed::{Seed, SeedOutcome},
    admin_api::{AdminState, build_admin_app},
    budget::{
        AdmitError, AdmitRequest, BudgetGate, BudgetView, Preview,
        rules::{OrgRules, RateLimitTarget, RateLimitVersion},
    },
    build_app,
    callout::{
        Grants,
        client::CalloutClient,
        policy::{PolicyCallouts, PolicyEntry},
    },
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV, OnFailure, Secret},
    control::{ControlCache, ControlSnapshot, KeyRecord},
    identity::{Identity, hash_key},
    pricing::{Catalog, PriceBooks},
    provider::Providers,
    rate_limit::RateLimiter,
    store::PgStore,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::UtcDateTime;
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use crate::common::{self, ALICE_KEY, gate};

const ANTHROPIC_OK: &str = r#"{
    "id": "msg_1",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-4-6",
    "content": [{"type": "text", "text": "ok"}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 20, "output_tokens": 30}
}"#;

const OPENAI_OK: &str = r#"{
    "id": "chatcmpl-1",
    "object": "chat.completion",
    "created": 0,
    "model": "gpt-6-luna",
    "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
    "usage": {"prompt_tokens": 20, "completion_tokens": 30, "total_tokens": 50}
}"#;

fn anthropic_request(key: &str, max_tokens: u64) -> Request<Body> {
    let body = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": max_tokens,
        "messages": [{"role": "user", "content": "hi"}]
    });
    Request::builder()
        .method("POST")
        .uri("/v1/messages")
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn openai_request(key: &str, max_tokens: u64) -> Request<Body> {
    let body = json!({
        "model": "gpt-6-luna",
        "max_tokens": max_tokens,
        "messages": [{"role": "user", "content": "hi"}]
    });
    Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn estimate_messages_request(key: &str, max_tokens: u64) -> Request<Body> {
    let body = json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": max_tokens,
        "messages": [{"role": "user", "content": "hi"}]
    });
    Request::builder()
        .method("POST")
        .uri("/garmr/v1/estimate/messages")
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn build_state(
    anthropic_url: &str,
    openai_url: Option<&str>,
    provider_tpm: Option<u64>,
    identities: Vec<(&str, Identity)>,
    rate_limits: Vec<RateLimitVersion>,
    budget: Arc<dyn BudgetGate>,
) -> (AppState, Arc<RateLimiter>) {
    let mut cfg = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
         [[providers]]\n\
         slug = \"anthropic\"\n\
         format = \"anthropic_messages\"\n\
         base_url = \"{anthropic_url}\"\n\
         catalog = \"anthropic\"\n"
    );
    if let Some(tpm) = provider_tpm {
        cfg.push_str(&format!("tokens_per_minute = {tpm}\n"));
    }
    if let Some(url) = openai_url {
        cfg.push_str(&format!(
            "[[providers]]\n\
             slug = \"openai\"\n\
             format = \"openai_chat\"\n\
             base_url = \"{url}\"\n\
             api_key_env = \"OPENAI_API_KEY\"\n\
             catalog = \"openai\"\n"
        ));
        if let Some(tpm) = provider_tpm {
            cfg.push_str(&format!("tokens_per_minute = {tpm}\n"));
        }
    }
    let config = Config::parse(&cfg, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".into()),
        "OPENAI_API_KEY" => Some("sk-openai-test".into()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .expect("valid config");
    let providers = Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    );

    let org_id = identities[0].1.org_id;
    let keys: Vec<KeyRecord> = identities
        .into_iter()
        .map(|(secret, id)| KeyRecord {
            key_sha256: hash_key(secret),
            identity: Arc::new(id),
            expires_at: None,
        })
        .collect();
    let rules = OrgRules {
        budgets: Vec::new(),
        policies: Vec::new(),
        rate_limits,
        prices: PriceBooks::build(&providers.catalogs(), HashMap::new()),
    };
    let cache = Arc::new(ControlCache::new(
        ControlSnapshot::new(keys).with_rules(HashMap::from([(org_id, Arc::new(rules))])),
    ));
    let limiter = RateLimiter::new();
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn garmr::identity::KeyStore>,
        providers,
        budget,
    )
    .with_rules_cache(cache)
    .with_rate_limiter(Arc::clone(&limiter));
    (state, limiter)
}

#[tokio::test]
async fn rpm_refusal_returns_429_with_retry_after_and_rate_limited_in_both_shapes() {
    // Arrange: key RPM = 1 across both /v1/messages and /v1/chat/completions.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ANTHROPIC_OK, "application/json"))
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OPENAI_OK, "application/json"))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let rl = vec![RateLimitVersion {
        target: RateLimitTarget::Key(alice.key_id),
        requests_per_minute: Some(1),
        tokens_per_minute: None,
        enabled: true,
        effective_from: UtcDateTime::MIN,
    }];
    let (state, _) = build_state(
        &upstream.uri(),
        Some(&upstream.uri()),
        None,
        vec![(ALICE_KEY, alice)],
        rl,
        gate::allow_all(),
    );
    let app = build_app(state);

    // Act 1: first request succeeds.
    let first = app
        .clone()
        .oneshot(anthropic_request(ALICE_KEY, 50))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);

    // Act 2: second request on /v1/messages gets 429 in Anthropic shape.
    let anth = app
        .clone()
        .oneshot(anthropic_request(ALICE_KEY, 50))
        .await
        .unwrap();
    assert_eq!(anth.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        anth.headers().get("x-garmr-reason").unwrap(),
        "rate_limited"
    );
    assert_eq!(anth.headers().get("x-should-retry").unwrap(), "true");
    let retry_after: u64 = anth
        .headers()
        .get("retry-after")
        .unwrap()
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((1..=60).contains(&retry_after), "retry-after={retry_after}");
    let anth_body = json_body(anth).await;
    assert_eq!(anth_body["type"], "error");
    assert_eq!(anth_body["error"]["type"], "rate_limit_error");
    assert_eq!(anth_body["error"]["garmr"]["reason"], "rate_limited");

    // Act 3: third request on /v1/chat/completions gets 429 in OpenAI shape.
    let oai = app.oneshot(openai_request(ALICE_KEY, 50)).await.unwrap();
    assert_eq!(oai.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(oai.headers().get("x-garmr-reason").unwrap(), "rate_limited");
    assert_eq!(oai.headers().get("x-should-retry").unwrap(), "true");
    assert!(oai.headers().get("retry-after").is_some());
    let oai_body = json_body(oai).await;
    assert_eq!(oai_body["error"]["type"], "rate_limit_error");
    assert_eq!(oai_body["error"]["code"], "rate_limit_exceeded");
    assert_eq!(oai_body["error"]["garmr"]["reason"], "rate_limited");
}

#[tokio::test]
async fn token_limit_holds_within_one_estimates_error_under_a_200_request_burst() {
    // Arrange: 200 concurrent requests against a 2,000 TPM cap. Each request
    // estimates ~130 tokens (body ~90 bytes -> 30 input + 100 max_tokens) and
    // settles at 50 real tokens (20 input + 30 output).
    let upstream = MockServer::start().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_req: &wiremock::Request| {
            hits_clone.fetch_add(1, Ordering::Relaxed);
            ResponseTemplate::new(200).set_body_raw(ANTHROPIC_OK, "application/json")
        })
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let tpm_cap: u64 = 2_000;
    let rl = vec![RateLimitVersion {
        target: RateLimitTarget::Team(alice.team_id),
        requests_per_minute: None,
        tokens_per_minute: Some(tpm_cap),
        enabled: true,
        effective_from: UtcDateTime::MIN,
    }];
    let (state, _) = build_state(
        &upstream.uri(),
        None,
        None,
        vec![(ALICE_KEY, alice)],
        rl,
        gate::allow_all(),
    );
    let app = build_app(state);

    // Act: 200 concurrent requests.
    let mut handles = Vec::with_capacity(200);
    for _ in 0..200 {
        let app = app.clone();
        handles.push(tokio::spawn(async move {
            let resp = app
                .oneshot(anthropic_request(ALICE_KEY, 100))
                .await
                .unwrap();
            let status = resp.status();
            let _ = resp.into_body().collect().await;
            status
        }));
    }

    let mut ok = 0u64;
    let mut limited = 0u64;
    for handle in handles {
        match handle.await.unwrap() {
            StatusCode::OK => ok += 1,
            StatusCode::TOO_MANY_REQUESTS => limited += 1,
            other => panic!("unexpected status {other}"),
        }
    }

    // Assert: every admitted request settled 50 real tokens; total real tokens
    // never exceeds cap (within one estimate's error: <= 2,000 + 140), and
    // refusals occurred.
    assert!(ok > 0, "expected some admitted requests");
    assert!(
        limited > 0,
        "expected rate-limit refusals in 200-request burst"
    );
    assert_eq!(hits.load(Ordering::Relaxed) as u64, ok);
    let total_settled_tokens = ok * 50;
    assert!(
        total_settled_tokens <= tpm_cap + 140,
        "settled {total_settled_tokens} tokens exceeded cap {tpm_cap} + 1 estimate"
    );
}

#[tokio::test]
async fn per_provider_tpm_ceiling_refuses_before_upstream_429() {
    // Arrange: two different teams sharing one provider with a 200 TPM ceiling.
    // Upstream would answer 429 if it saw more than 1 request.
    let upstream = MockServer::start().await;
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_clone = Arc::clone(&hits);
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(move |_req: &wiremock::Request| {
            let n = hits_clone.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                ResponseTemplate::new(200).set_body_raw(
                    r#"{
                        "id": "msg_1",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-6",
                        "content": [{"type": "text", "text": "ok"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 100, "output_tokens": 80}
                    }"#,
                    "application/json",
                )
            } else {
                ResponseTemplate::new(429).set_body_string("upstream 429")
            }
        })
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let bob = Identity {
        key_id: Uuid::new_v4(),
        key_label: "bob-key".into(),
        membership_id: Uuid::new_v4(),
        org_id: alice.org_id,
        org: alice.org.clone(),
        team_id: Uuid::new_v4(),
        team: "other-team".into(),
        developer_id: Uuid::new_v4(),
        developer: "bob".into(),
    };
    let bob_key = "sk-garmr-test-bob";
    let (state, _) = build_state(
        &upstream.uri(),
        None,
        Some(200),
        vec![(ALICE_KEY, alice), (bob_key, bob)],
        Vec::new(),
        gate::allow_all(),
    );
    let app = build_app(state);

    // Act: Alice spends 180 tokens against the 200 TPM provider ceiling.
    let first = app
        .clone()
        .oneshot(anthropic_request(ALICE_KEY, 100))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let _ = first.into_body().collect().await;

    // Bob's request estimates ~130 tokens -> 180 + 130 > 200 -> refused BEFORE upstream!
    let second = app.oneshot(anthropic_request(bob_key, 100)).await.unwrap();

    // Assert: refused by Garmr's provider ceiling, upstream never called a second time.
    assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        second.headers().get("x-garmr-reason").unwrap(),
        "rate_limited"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn settled_request_below_estimate_frees_difference_within_same_minute() {
    // Arrange: TPM cap = 1,200. First request has max_tokens=1,000 (estimate ~1,035),
    // but settles at 50 real tokens -> 985 tokens freed immediately.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ANTHROPIC_OK, "application/json"))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let rl = vec![RateLimitVersion {
        target: RateLimitTarget::Developer(alice.membership_id),
        requests_per_minute: None,
        tokens_per_minute: Some(1_200),
        enabled: true,
        effective_from: UtcDateTime::MIN,
    }];
    let (state, _) = build_state(
        &upstream.uri(),
        None,
        None,
        vec![(ALICE_KEY, alice)],
        rl,
        gate::allow_all(),
    );
    let app = build_app(state);

    // Act: first request estimates ~1,035 tokens, settles at 50 tokens.
    let first = app
        .clone()
        .oneshot(anthropic_request(ALICE_KEY, 1_000))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let _ = first.into_body().collect().await;

    // Second request right away in the same minute also estimates ~1,035 tokens.
    // Without settlement freeing the difference (1,035 + 1,035 = 2,070 > 1,200), this
    // would be refused; with it (50 + 1,035 = 1,085 <= 1,200), it succeeds!
    let second = app
        .oneshot(anthropic_request(ALICE_KEY, 1_000))
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
}

struct AlwaysRefuseBudget;

impl BudgetGate for AlwaysRefuseBudget {
    fn price(
        &self,
        _request: &AdmitRequest<'_>,
    ) -> Result<Option<garmr::money::Micros>, AdmitError> {
        Ok(Some(garmr::money::Micros::ZERO))
    }

    fn admit<'a>(
        &'a self,
        _request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<garmr::budget::Admission, AdmitError>> {
        Box::pin(async {
            Err(AdmitError::Exhausted {
                scope: garmr::budget::BudgetScope::Developer,
                period: garmr::period::Period::Daily,
            })
        })
    }

    fn preview<'a>(
        &'a self,
        _request: AdmitRequest<'a>,
        _database_reads: &'a tokio::sync::Semaphore,
    ) -> BoxFuture<'a, Result<Preview, AdmitError>> {
        Box::pin(async {
            Err(AdmitError::Exhausted {
                scope: garmr::budget::BudgetScope::Developer,
                period: garmr::period::Period::Daily,
            })
        })
    }

    fn remaining<'a>(
        &'a self,
        _identity: &'a Identity,
        _at: UtcDateTime,
    ) -> BoxFuture<'a, Result<BudgetView, AdmitError>> {
        Box::pin(async { Ok(BudgetView::default()) })
    }
}

#[tokio::test]
async fn budget_refusal_after_rate_limit_check_frees_counted_request_and_tokens() {
    // Arrange: RPM = 1, TPM = 500, and a budget gate that always refuses 403.
    let upstream = MockServer::start().await;
    let alice = common::alice();
    let rl = vec![RateLimitVersion {
        target: RateLimitTarget::Key(alice.key_id),
        requests_per_minute: Some(1),
        tokens_per_minute: Some(500),
        enabled: true,
        effective_from: UtcDateTime::MIN,
    }];
    let (state, _) = build_state(
        &upstream.uri(),
        None,
        None,
        vec![(ALICE_KEY, alice)],
        rl,
        Arc::new(AlwaysRefuseBudget),
    );
    let app = build_app(state);

    // Act: send two requests in a row. Both must get 403 budget_exhausted
    // (never 429 rate_limited), proving the first refusal freed its hold!
    let r1 = app
        .clone()
        .oneshot(anthropic_request(ALICE_KEY, 100))
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        r1.headers().get("x-garmr-reason").unwrap(),
        "budget_exhausted"
    );

    let r2 = app
        .oneshot(anthropic_request(ALICE_KEY, 100))
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        r2.headers().get("x-garmr-reason").unwrap(),
        "budget_exhausted"
    );
}

struct BlockingBudget {
    entered: Arc<tokio::sync::Notify>,
    unblock: Arc<tokio::sync::Notify>,
}

impl BudgetGate for BlockingBudget {
    fn price(
        &self,
        _request: &AdmitRequest<'_>,
    ) -> Result<Option<garmr::money::Micros>, AdmitError> {
        Ok(Some(garmr::money::Micros::ZERO))
    }

    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<garmr::budget::Admission, AdmitError>> {
        let entered = Arc::clone(&self.entered);
        let unblock = Arc::clone(&self.unblock);
        let allow = gate::allow_all();
        Box::pin(async move {
            entered.notify_one();
            unblock.notified().await;
            allow.admit(request).await
        })
    }

    fn preview<'a>(
        &'a self,
        _request: AdmitRequest<'a>,
        _database_reads: &'a tokio::sync::Semaphore,
    ) -> BoxFuture<'a, Result<Preview, AdmitError>> {
        Box::pin(async { Err(AdmitError::StoreUnavailable) })
    }

    fn remaining<'a>(
        &'a self,
        _identity: &'a Identity,
        _at: UtcDateTime,
    ) -> BoxFuture<'a, Result<BudgetView, AdmitError>> {
        Box::pin(async { Ok(BudgetView::default()) })
    }
}

#[tokio::test]
async fn client_disconnect_before_send_frees_rate_limit_hold() {
    // Arrange: RPM = 1, TPM = 500; first request enters budget admission,
    // client disconnects before admission finishes, then admission returns
    // to a dropped handler -> UsageRecorder drops without sending upstream.
    let upstream = MockServer::start().await;
    let alice = common::alice();
    let rl = vec![RateLimitVersion {
        target: RateLimitTarget::Key(alice.key_id),
        requests_per_minute: Some(1),
        tokens_per_minute: Some(500),
        enabled: true,
        effective_from: UtcDateTime::MIN,
    }];
    let entered = Arc::new(tokio::sync::Notify::new());
    let unblock = Arc::new(tokio::sync::Notify::new());
    let (state, limiter) = build_state(
        &upstream.uri(),
        None,
        None,
        vec![(ALICE_KEY, alice.clone())],
        rl,
        Arc::new(BlockingBudget {
            entered: Arc::clone(&entered),
            unblock: Arc::clone(&unblock),
        }),
    );
    let app = build_app(state);

    // Act: start request, wait until it has passed rate limit and entered admit,
    // abort the client handler, then let AdmissionTask finish and drop UsageRecorder.
    let task = tokio::spawn(async move {
        let _ = app.oneshot(anthropic_request(ALICE_KEY, 100)).await;
    });
    entered.notified().await;
    task.abort();
    let _ = task.await;
    unblock.notify_one();

    // Wait briefly for AdmissionTask to drop UsageRecorder and release the hold.
    let check = [garmr::rate_limit::RateLimitCheck {
        bucket: garmr::rate_limit::BucketKey::Key(alice.key_id),
        spec: garmr::rate_limit::RateLimitSpec {
            requests_per_minute: Some(1),
            tokens_per_minute: Some(500),
        },
    }];
    let mut freed = false;
    for _ in 0..50 {
        if limiter
            .preview(std::time::Instant::now(), &check, 500)
            .is_ok()
        {
            freed = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Assert: the rate-limit hold was released when the client left before send!
    assert!(freed, "rate-limit hold was not released after client left");
}

#[tokio::test]
async fn estimate_routes_report_rate_limit_without_counting_anything() {
    // Arrange: key RPM = 1.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ANTHROPIC_OK, "application/json"))
        .mount(&upstream)
        .await;

    let alice = common::alice();
    let rl = vec![RateLimitVersion {
        target: RateLimitTarget::Key(alice.key_id),
        requests_per_minute: Some(1),
        tokens_per_minute: None,
        enabled: true,
        effective_from: UtcDateTime::MIN,
    }];
    let (state, _) = build_state(
        &upstream.uri(),
        None,
        None,
        vec![(ALICE_KEY, alice)],
        rl,
        gate::allow_all(),
    );
    let app = build_app(state);

    // Act 1: two estimates in a row both say admitted=true and count nothing.
    for _ in 0..2 {
        let est = app
            .clone()
            .oneshot(estimate_messages_request(ALICE_KEY, 50))
            .await
            .unwrap();
        assert_eq!(est.status(), StatusCode::OK);
        let body = json_body(est).await;
        assert_eq!(body["admitted"], true);
    }

    // Act 2: real request still succeeds (the estimates counted nothing).
    let real = app
        .clone()
        .oneshot(anthropic_request(ALICE_KEY, 50))
        .await
        .unwrap();
    assert_eq!(real.status(), StatusCode::OK);
    let _ = real.into_body().collect().await;

    // Act 3: estimate now reports admitted=false with reason=rate_limited.
    let est_refused = app
        .oneshot(estimate_messages_request(ALICE_KEY, 50))
        .await
        .unwrap();
    assert_eq!(est_refused.status(), StatusCode::OK);
    let body = json_body(est_refused).await;
    assert_eq!(body["admitted"], false);
    assert_eq!(body["refusal"]["reason"], "rate_limited");
    assert!(body["refusal"]["retry_after_secs"].as_u64().unwrap() >= 1);
}

#[sqlx::test]
async fn admin_api_and_seed_manage_rate_limits_with_audit_rows(pool: PgPool) {
    // Arrange: seed an org, team, member, key, and a team rate limit.
    let seed_toml = format!(
        r#"
[[orgs]]
slug = "acme"
name = "Acme"

[[teams]]
org = "acme"
slug = "core"
name = "Core"

[[members]]
org = "acme"
slug = "alice"
display_name = "Alice"

[[memberships]]
org = "acme"
team = "core"
member = "alice"

[[keys]]
org = "acme"
team = "core"
member = "alice"
label = "alice-dev"
key_sha256 = "{}"

[[rate_limits]]
org = "acme"
scope = "team"
team = "core"
requests_per_minute = 100
tokens_per_minute = 50000

[[rate_limits]]
org = "acme"
scope = "key"
team = "core"
member = "alice"
key = "alice-dev"
requests_per_minute = 10
"#,
        hex::encode(hash_key(ALICE_KEY))
    );
    let seed = Seed::parse(&seed_toml).expect("valid seed");
    let outcome = seed.apply(&pool).await.expect("apply seed");
    assert!(matches!(outcome, SeedOutcome::Applied(s) if s.rate_limits == 2));

    // Verify PgStore::load_snapshot loads both rate limits into OrgRules.
    let store = PgStore::from_pool(pool.clone());
    let catalog = Arc::new(Catalog::built_in().expect("catalog"));
    let snap = store.load_snapshot(&catalog).await.expect("snapshot");
    let identity = snap
        .lookup(&hash_key(ALICE_KEY), time::OffsetDateTime::now_utc())
        .expect("alice key");
    let org_rules = snap.rules(identity.org_id).expect("org rules");
    let checks =
        org_rules.rate_limits_for(&identity, UtcDateTime::now() + time::Duration::seconds(5));
    assert_eq!(checks.len(), 2);

    // Act: exercise Admin API create, list, disable, and audit translation.
    let token = Secret::new("admin-secret-token-at-least-32-bytes-long".to_owned());
    let cache = Arc::new(ControlCache::new(snap));
    let admin_app = build_admin_app(AdminState::new(pool.clone(), &token, cache, catalog));

    let create_req = Request::builder()
        .method("POST")
        .uri("/admin/v1/orgs/acme/rate-limits")
        .header(
            "authorization",
            "Bearer admin-secret-token-at-least-32-bytes-long",
        )
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "scope": "member",
                "membership_id": identity.membership_id,
                "requests_per_minute": 30,
                "tokens_per_minute": 15000
            })
            .to_string(),
        ))
        .unwrap();
    let created = admin_app.clone().oneshot(create_req).await.unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_body = json_body(created).await;
    assert_eq!(created_body["scope"], "member");
    assert_eq!(created_body["requests_per_minute"], 30);
    assert_eq!(created_body["enabled"], true);

    let disable_req = Request::builder()
        .method("POST")
        .uri("/admin/v1/orgs/acme/rate-limits/disable")
        .header(
            "authorization",
            "Bearer admin-secret-token-at-least-32-bytes-long",
        )
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "scope": "member",
                "membership_id": identity.membership_id
            })
            .to_string(),
        ))
        .unwrap();
    let disabled = admin_app.clone().oneshot(disable_req).await.unwrap();
    assert_eq!(disabled.status(), StatusCode::CREATED);
    let disabled_body = json_body(disabled).await;
    assert_eq!(disabled_body["enabled"], false);

    let list_req = Request::builder()
        .method("GET")
        .uri("/admin/v1/orgs/acme/rate-limits")
        .header(
            "authorization",
            "Bearer admin-secret-token-at-least-32-bytes-long",
        )
        .body(Body::empty())
        .unwrap();
    let listed = admin_app.clone().oneshot(list_req).await.unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let listed_body = json_body(listed).await;
    assert_eq!(listed_body["data"].as_array().unwrap().len(), 4);

    // Verify audit log has rate_limit.set and rate_limit.disable with scope="member".
    let audit_req = Request::builder()
        .method("GET")
        .uri("/admin/v1/audit?limit=100")
        .header(
            "authorization",
            "Bearer admin-secret-token-at-least-32-bytes-long",
        )
        .body(Body::empty())
        .unwrap();
    let audit = admin_app.oneshot(audit_req).await.unwrap();
    assert_eq!(audit.status(), StatusCode::OK);
    let audit_body = json_body(audit).await;
    let rows = audit_body["data"].as_array().unwrap();
    let rl_set = rows
        .iter()
        .find(|r| r["action"] == "rate_limit.set" && r["after"]["scope"] == "member");
    assert!(
        rl_set.is_some(),
        "expected audited rate_limit.set with scope=member"
    );
    let rl_disable = rows
        .iter()
        .find(|r| r["action"] == "rate_limit.disable" && r["after"]["scope"] == "member");
    assert!(
        rl_disable.is_some(),
        "expected audited rate_limit.disable with scope=member"
    );
}

#[tokio::test]
async fn alias_fallback_enforces_fallback_provider_tpm_ceiling() {
    // Arrange: alias "chat" tries primary ("vllm", returning 503) then falls
    // back to "openai" which has a tokens_per_minute ceiling of 300.
    // Request 1 succeeds via fallback and settles at 200 tokens on "openai".
    // Request 2 (estimated > 100 tokens) falls back to "openai", exceeds its
    // 300 TPM ceiling, and is refused 429 rate_limited BEFORE "openai" sees it.
    let vllm = MockServer::start().await;
    let openai = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&vllm)
        .await;

    let openai_body = serde_json::json!({
        "id": "chatcmpl-fb",
        "object": "chat.completion",
        "created": 1_700_000_000,
        "model": "gpt-6-astra",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 100, "completion_tokens": 100, "total_tokens": 200}
    })
    .to_string();
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(openai_body, "application/json"))
        .expect(1)
        .mount(&openai)
        .await;

    let toml = format!(
        r#"
[server]
listen_addr = "127.0.0.1:0"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "{}/v1"
api_key_env = "OPENAI_API_KEY"
catalog = "openai"
tokens_per_minute = 300

[[providers]]
slug = "vllm"
format = "openai_chat"
base_url = "{}/v1"
[providers.models."qwen3"]
input_usd_per_mtok = "0.50"
output_usd_per_mtok = "1.50"
context_window = 32768
max_output_tokens = 4096

[aliases]
chat = ["vllm:qwen3", "openai:gpt-6-astra"]
"#,
        openai.uri(),
        vllm.uri(),
    );
    let config = garmr::config::Config::parse(&toml, |name| match name {
        "OPENAI_API_KEY" => Some("sk-openai-test".to_owned()),
        "DATABASE_URL" => Some("postgres://localhost/unused".to_owned()),
        _ => None,
    })
    .expect("valid alias config");
    let providers = Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers)
            .and_then(|p| p.with_aliases(&config.aliases))
            .expect("providers"),
    );

    let alice = common::alice();
    let books = garmr::pricing::PriceBooks::new(providers.iter().filter_map(|p| {
        p.prices()
            .map(|c| Arc::new(garmr::pricing::PriceBook::new(Arc::clone(c), Vec::new())))
    }));
    let mut rules_map = std::collections::HashMap::new();
    rules_map.insert(
        alice.org_id,
        Arc::new(OrgRules {
            budgets: Vec::new(),
            policies: Vec::new(),
            rate_limits: Vec::new(),
            prices: books,
        }),
    );
    let cache = Arc::new(ControlCache::new(
        ControlSnapshot::new([KeyRecord {
            key_sha256: hash_key(ALICE_KEY),
            identity: Arc::new(alice),
            expires_at: None,
        }])
        .with_rules(rules_map),
    ));
    let (budget, _sink) =
        garmr::store::memory_store(Arc::clone(&cache), garmr::budget::DEFAULT_SERVER_TOOL_USES);
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn garmr::identity::KeyStore>,
        providers,
        Arc::new(budget),
    )
    .with_rules_cache(cache);
    let app = build_app(state);

    let make_req = || {
        let body = serde_json::json!({
            "model": "chat",
            "max_completion_tokens": 150,
            "messages": [{"role": "user", "content": "hi"}]
        })
        .to_string();
        Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", format!("Bearer {ALICE_KEY}"))
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    };

    // Act 1: primary returns 503 -> fallback to openai succeeds (200 tokens settled).
    let r1 = app.clone().oneshot(make_req()).await.unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    let _ = axum::body::to_bytes(r1.into_body(), 1024 * 1024)
        .await
        .unwrap();

    // Act 2: primary returns 503 -> fallback to openai exceeds 300 TPM -> 429 before send.
    let r2 = app.oneshot(make_req()).await.unwrap();
    assert_eq!(r2.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(r2.headers().get("x-garmr-reason").unwrap(), "rate_limited");
    assert_eq!(r2.headers().get("x-should-retry").unwrap(), "true");
    assert!(r2.headers().get("retry-after").is_some());
    // wiremock `.expect(1)` on `openai` verifies the second request never reached openai!
}

#[tokio::test]
async fn callout_denial_after_rate_limit_check_frees_counted_request_and_tokens() {
    // Arrange: RPM = 1 on the key, and a `policy` callout that denies
    // every request, called after the rate limit and before the budget.
    let upstream = MockServer::start().await;
    let callout = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(r#"{"decision":"deny","reason":"outside_office_hours"}"#),
        )
        .expect(2)
        .mount(&callout)
        .await;
    let alice = common::alice();
    let rl = vec![RateLimitVersion {
        target: RateLimitTarget::Key(alice.key_id),
        requests_per_minute: Some(1),
        tokens_per_minute: Some(500),
        enabled: true,
        effective_from: UtcDateTime::MIN,
    }];
    let (state, _) = build_state(
        &upstream.uri(),
        None,
        None,
        vec![(ALICE_KEY, alice)],
        rl,
        gate::allow_all(),
    );
    let url = format!("{}/check", callout.uri()).parse().expect("URL");
    let client =
        CalloutClient::new(url, std::time::Duration::from_millis(500), None).expect("client");
    let entry = PolicyEntry::new(
        "office-hours",
        OnFailure::Deny,
        Grants {
            identity: false,
            prompt: false,
        },
        client,
    );
    let app = build_app(state.with_callouts(PolicyCallouts::from_entries(vec![entry])));

    // Act: two requests in a row; the first counted one request against
    // an RPM of 1 before the callout denied it.
    let first = app
        .clone()
        .oneshot(anthropic_request(ALICE_KEY, 100))
        .await
        .unwrap();
    let second = app
        .oneshot(anthropic_request(ALICE_KEY, 100))
        .await
        .unwrap();

    // Assert: both are the callout's 403, never a 429: the denial freed
    // what the rate limit counted.
    for response in [&first, &second] {
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response.headers().get("x-garmr-reason").unwrap(),
            "callout_denied"
        );
    }
}
