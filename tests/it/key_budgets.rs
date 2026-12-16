//! Milestone 5b slice 2: budgets per key (portal item A).

use std::{collections::HashMap, sync::Arc};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use garmr::{
    AppState,
    admin::seed::{Seed, SeedOutcome},
    admin_api::{AdminState, build_admin_app},
    budget::{
        AdmitError, AdmitFacts, AdmitRequest, BudgetGate, BudgetScope, DEFAULT_SERVER_TOOL_USES,
        RequestFacts,
        rules::{BudgetVersion, OrgRules, PolicyVersion, Target},
    },
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV, Secret},
    control::{ControlCache, ControlSnapshot, KeyRecord},
    identity::hash_key,
    money::Micros,
    period::Period,
    policy::Enforcement,
    pricing::{Catalog, PriceBooks},
    provider::Providers,
    record::{BodyEnd, UsageRecord, UsageSink},
    request_id::RequestId,
    store::{PgBudgetGate, PgStore, ledger, memory_store},
    usage::Usage,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sqlx::PgPool;
use time::{Duration, UtcDateTime};
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use crate::common::{self, ALICE_KEY};

const ANTHROPIC_OK: &str = r#"{
    "id": "msg_1",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-5-5",
    "content": [{"type": "text", "text": "ok"}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 100, "output_tokens": 50}
}"#;

async fn json_body(response: axum::response::Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn messages_req(key: &str, max_tokens: u64) -> Request<Body> {
    let body = json!({
        "model": "claude-sonnet-5-5",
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

fn my_budget_req(key: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri("/garmr/v1/budget")
        .header("x-api-key", key)
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn a_key_budget_refuses_before_its_members_does_and_shows_on_my_budget() {
    // Arrange: member has a $10.00 daily budget; key 1 has a $0.001 daily budget
    // inside it, key 2 has no key budget.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ANTHROPIC_OK, "application/json"))
        .mount(&upstream)
        .await;

    let key1_secret = ALICE_KEY;
    let key2_secret = "sk-garmr-test-alice-tool2";
    let key1 = common::alice();
    let mut key2 = key1.clone();
    key2.key_id = Uuid::new_v4();
    key2.key_label = "tool-2".into();

    let cfg = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
         [[providers]]\n\
         slug = \"anthropic\"\n\
         format = \"anthropic_messages\"\n\
         base_url = \"{}\"\n\
         catalog = \"anthropic\"\n",
        upstream.uri()
    );
    let config = Config::parse(&cfg, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".into()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .expect("config");
    let providers = Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    );

    let rules = OrgRules {
        budgets: vec![
            BudgetVersion {
                target: Target::Developer(key1.membership_id),
                period: Period::Daily,
                limit_micros: Some(Micros::new(10_000_000)),
                limit_tokens: None,
                enabled: true,
                effective_from: UtcDateTime::MIN,
            },
            BudgetVersion {
                target: Target::Key(key1.key_id),
                period: Period::Daily,
                limit_micros: Some(Micros::new(1_000)), // $0.001
                limit_tokens: None,
                enabled: true,
                effective_from: UtcDateTime::MIN,
            },
        ],
        policies: vec![PolicyVersion {
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: Some(Enforcement::Strict),
            effective_from: UtcDateTime::MIN,
        }],
        rate_limits: Vec::new(),
        prices: PriceBooks::build(&providers.catalogs(), HashMap::new()),
    };
    let cache = Arc::new(ControlCache::new(
        ControlSnapshot::new([
            KeyRecord {
                key_sha256: hash_key(key1_secret),
                identity: Arc::new(key1.clone()),
                expires_at: None,
            },
            KeyRecord {
                key_sha256: hash_key(key2_secret),
                identity: Arc::new(key2.clone()),
                expires_at: None,
            },
        ])
        .with_rules(HashMap::from([(key1.org_id, Arc::new(rules))])),
    ));
    let (gate, sink) = memory_store(Arc::clone(&cache), DEFAULT_SERVER_TOOL_USES);
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn garmr::identity::KeyStore>,
        providers,
        Arc::new(gate),
    )
    .with_rules_cache(cache)
    .with_usage_sink(Arc::new(sink));
    let app = build_app(state);

    // Act 1: GET /garmr/v1/budget on key 1 shows both key and member lines, tightest = key.
    let my_budget = app
        .clone()
        .oneshot(my_budget_req(key1_secret))
        .await
        .unwrap();
    assert_eq!(my_budget.status(), StatusCode::OK);
    let mb_body = json_body(my_budget).await;
    let budgets = mb_body["budgets"].as_array().unwrap();
    assert!(
        budgets
            .iter()
            .any(|b| b["scope"] == "key" && b["period"] == "daily"),
        "expected key line in /garmr/v1/budget: {mb_body}"
    );
    assert!(
        budgets
            .iter()
            .any(|b| b["scope"] == "member" && b["period"] == "daily"),
        "expected member line in /garmr/v1/budget: {mb_body}"
    );
    assert_eq!(mb_body["tightest"]["usd"]["scope"], "key");

    // Act 2: Key 1 is refused by its $0.001 key budget (before the $10 member budget).
    let refused = app
        .clone()
        .oneshot(messages_req(key1_secret, 1000))
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        refused.headers().get("x-garmr-reason").unwrap(),
        "budget_exhausted"
    );
    let refused_body = json_body(refused).await;
    assert_eq!(
        refused_body["error"]["message"],
        "daily budget exhausted for this key"
    );

    // Act 3: Key 2 (same member, no key budget) is admitted under the $10 member budget.
    let allowed = app.oneshot(messages_req(key2_secret, 1000)).await.unwrap();
    assert_eq!(allowed.status(), StatusCode::OK);
}

#[sqlx::test]
async fn pg_key_budget_refuses_and_admin_spend_read_shows_spend_per_key(pool: PgPool) {
    // Arrange: seed org, team, member, two keys, and a key budget on key 1.
    let key1_secret = ALICE_KEY;
    let key2_secret = "sk-garmr-test-alice-tool2";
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
label = "tool-1"
key_sha256 = "{}"

[[keys]]
org = "acme"
team = "core"
member = "alice"
label = "tool-2"
key_sha256 = "{}"

[[budgets]]
org = "acme"
scope = "member"
team = "core"
member = "alice"
period = "daily"
limit_usd = "10.00"
effective_from = 2026-01-01T00:00:00Z

[[budgets]]
org = "acme"
scope = "key"
team = "core"
member = "alice"
key = "tool-1"
period = "daily"
limit_usd = "0.05"
effective_from = 2026-01-01T00:00:00Z
"#,
        hex::encode(hash_key(key1_secret)),
        hex::encode(hash_key(key2_secret)),
    );
    let seed = Seed::parse(&seed_toml).expect("valid seed");
    assert!(matches!(
        seed.apply(&pool).await.expect("apply"),
        SeedOutcome::Applied(s) if s.budgets == 2 && s.keys == 2
    ));

    let store = PgStore::from_pool(pool.clone());
    let catalog = Arc::new(Catalog::built_in().expect("catalog"));
    let snap = store.load_snapshot(&catalog).await.expect("snapshot");
    let now = time::OffsetDateTime::now_utc();
    let id1 = snap.lookup(&hash_key(key1_secret), now).expect("key1");
    let id2 = snap.lookup(&hash_key(key2_secret), now).expect("key2");
    let cache = Arc::new(ControlCache::new(snap));

    let (gate, sink, writer) = {
        let outage = Arc::new(garmr::store::Outage::new(1024));
        let gate = PgBudgetGate::new(
            store.clone(),
            Arc::clone(&cache),
            DEFAULT_SERVER_TOOL_USES,
            std::time::Duration::from_secs(2),
            Arc::clone(&outage),
        );
        let (sink, writer) = ledger(store.clone(), 1024, outage);
        (gate, sink, writer)
    };

    // Act 1: admit and settle one request on key 1.
    let started_at = UtcDateTime::now();
    let req_id = RequestId::generate();
    let facts = AdmitFacts::Messages(RequestFacts {
        model: Some("claude-sonnet-5-5".into()),
        max_tokens: 100,
        beta: false,
        external_input: false,
        web_searches: garmr::budget::ToolUses::None,
        web_fetches: garmr::budget::ToolUses::None,
        other_server_tools: false,
    });
    let admission = gate
        .admit(AdmitRequest {
            request_id: &req_id,
            identity: &id1,
            provider: "anthropic",
            facts: &facts,
            body_len: 120,
            started_at,
            forwarded: false,
            alternates: &[],
        })
        .await
        .expect("admitted on key 1");

    sink.record(UsageRecord {
        request_id: req_id.as_str().to_owned(),
        identity: Arc::clone(&id1),
        provider: Some("anthropic".into()),
        model: Some("claude-sonnet-5-5".into()),
        alias: None,
        response_model: Some("claude-sonnet-5-5".into()),
        status: Some(StatusCode::OK),
        upstream_status: Some(StatusCode::OK),
        stream: false,
        usage: Some(Usage {
            input_tokens: 100,
            output_tokens: 50,
            ..Usage::ANTHROPIC_ZERO
        }),
        outcome: None,
        body_end: Some(BodyEnd::Complete),
        usage_uncertain: false,
        latency: std::time::Duration::from_millis(10),
        admission: Some(admission),
        upstream_request_id: None,
        decisions: Vec::new(),
    });
    drop(sink);
    writer.finish(std::time::Duration::from_secs(5)).await;

    // Act 2: a large request on key 1 exceeds its $0.05 key budget (refused with BudgetScope::Key).
    let big_facts = AdmitFacts::Messages(RequestFacts {
        model: Some("claude-sonnet-5-5".into()),
        max_tokens: 10_000,
        beta: false,
        external_input: false,
        web_searches: garmr::budget::ToolUses::None,
        web_fetches: garmr::budget::ToolUses::None,
        other_server_tools: false,
    });
    let err = gate
        .admit(AdmitRequest {
            request_id: &RequestId::generate(),
            identity: &id1,
            provider: "anthropic",
            facts: &big_facts,
            body_len: 120,
            started_at: started_at + Duration::seconds(1),
            forwarded: false,
            alternates: &[],
        })
        .await
        .unwrap_err();
    assert_eq!(
        err,
        AdmitError::Exhausted {
            scope: BudgetScope::Key,
            period: Period::Daily,
        }
    );

    // Act 3: GET /admin/v1/orgs/acme/spend shows per-key spend for key 1 (> 0) and key 2 (0).
    let token = Secret::new("admin-secret-token-at-least-32-bytes-long".to_owned());
    let admin_app = build_admin_app(AdminState::new(pool.clone(), &token, cache, catalog));
    let spend_req = Request::builder()
        .method("GET")
        .uri("/admin/v1/orgs/acme/spend?limit=100")
        .header(
            "authorization",
            "Bearer admin-secret-token-at-least-32-bytes-long",
        )
        .body(Body::empty())
        .unwrap();
    let spend = admin_app.oneshot(spend_req).await.unwrap();
    assert_eq!(spend.status(), StatusCode::OK);
    let spend_body = json_body(spend).await;
    let items = spend_body["data"].as_array().unwrap();
    let key1_row = items
        .iter()
        .find(|row| row["subject_kind"] == "key" && row["subject_id"] == id1.key_id.to_string())
        .expect("key 1 spend row");
    let key2_row = items
        .iter()
        .find(|row| row["subject_kind"] == "key" && row["subject_id"] == id2.key_id.to_string())
        .expect("key 2 spend row");
    assert!(key1_row["periods"][0]["spent_micros"].as_i64().unwrap() > 0);
    assert_eq!(
        key1_row["periods"][0]["spent_tokens"].as_i64().unwrap(),
        150
    );
    assert_eq!(key2_row["periods"][0]["spent_micros"].as_i64().unwrap(), 0);
}
