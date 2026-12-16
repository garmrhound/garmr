//! Milestone 5b slice 3: end-user budgets from a trusted key. A trusted key
//! may assert an end user (`x-garmr-end-user`); the end user's budget is
//! made from the org's `end_user_plan` on first sight; an untrusted key's
//! assertion is a 403 with its own reason code; the end user appears in
//! logs only as its hash.

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use garmr::{
    AppState,
    admin::seed::{Seed, SeedOutcome},
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    control::ControlCache,
    identity::{END_USER_HEADER, hash_end_user, hash_key},
    pricing::Catalog,
    provider::Providers,
    record::outbox::Outbox,
    store::{LedgerWriter, Outage, PgBudgetGate, PgStore, ledger},
};
use sqlx::PgPool;
use tower::ServiceExt;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

use crate::{
    admin_api::fixtures::{admin, call},
    aliases,
    common::REAL_ANTHROPIC_KEY,
};

const AGENT_KEY: &str = "sk-garmr-test-agent-trusted";
const LAPTOP_KEY: &str = "sk-garmr-test-laptop-untrusted";
/// An end user's own identifier, as a client would send it: it must never
/// reach a log, the database or an answer.
const END_USER: &str = "customer-4711@example.com";

const ANTHROPIC_OK: &str = r#"{
    "id": "msg_1",
    "type": "message",
    "role": "assistant",
    "model": "claude-sonnet-4-6",
    "content": [{"type": "text", "text": "ok"}],
    "stop_reason": "end_turn",
    "usage": {"input_tokens": 20, "output_tokens": 30}
}"#;

/// Org `acme` with one member and two keys, `agent` (trusted) and
/// `laptop`, and a daily end-user plan of `plan_usd`.
fn seed(plan_usd: &str) -> Seed {
    Seed::parse(&format!(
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
label = "agent"
key_sha256 = "{agent}"
trusted = true

[[keys]]
org = "acme"
team = "core"
member = "alice"
label = "laptop"
key_sha256 = "{laptop}"

[[budgets]]
org = "acme"
scope = "end_user_plan"
period = "daily"
limit_usd = "{plan_usd}"
effective_from = 2026-01-01T00:00:00Z
"#,
        agent = hex::encode(hash_key(AGENT_KEY)),
        laptop = hex::encode(hash_key(LAPTOP_KEY)),
    ))
    .expect("valid seed")
}

struct Gateway {
    app: Router,
    writer: LedgerWriter,
}

/// The real router over Postgres, seeded, against `upstream`.
async fn gateway(pool: &PgPool, upstream: &MockServer, plan_usd: &str) -> Gateway {
    assert!(matches!(
        seed(plan_usd).apply(pool).await.expect("apply"),
        SeedOutcome::Applied(_)
    ));
    let store = PgStore::from_pool(pool.clone());
    let catalog = Arc::new(Catalog::built_in().expect("catalog"));
    let cache = Arc::new(ControlCache::new(
        store.load_snapshot(&catalog).await.expect("snapshot"),
    ));
    let outage = Arc::new(Outage::new(1024));
    let gate = Arc::new(PgBudgetGate::new(
        store.clone(),
        Arc::clone(&cache),
        10,
        Duration::from_secs(5),
        Arc::clone(&outage),
    ));
    let (sink, writer) = ledger(store, 1024, outage);
    let config = Config::parse(
        &format!(
            "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
             [[providers]]\nslug = \"anthropic\"\nformat = \"anthropic_messages\"\n\
             base_url = \"{}\"\ncatalog = \"anthropic\"\n",
            upstream.uri()
        ),
        |name| match name {
            ANTHROPIC_API_KEY_ENV => Some(REAL_ANTHROPIC_KEY.into()),
            DATABASE_URL_ENV => Some("postgres://localhost/unused".into()),
            _ => None,
        },
    )
    .expect("valid config");
    let providers = Arc::new(
        Providers::from_config(config.upstream.as_ref(), &config.providers).expect("providers"),
    );
    let state = AppState::from_providers(
        Arc::clone(&cache) as Arc<dyn garmr::identity::KeyStore>,
        providers,
        gate,
    )
    .with_rules_cache(cache)
    .with_usage_sink(Arc::new(Outbox::gateway(None, Arc::new(sink))));
    Gateway {
        app: build_app(state),
        writer,
    }
}

async fn anthropic_answering(calls: u64) -> MockServer {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_string(ANTHROPIC_OK))
        .expect(calls)
        .mount(&upstream)
        .await;
    upstream
}

fn messages(key: &str, end_user: Option<&str>) -> Request<Body> {
    let mut request = Request::post("/v1/messages")
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .header("content-type", "application/json");
    if let Some(end_user) = end_user {
        request = request.header(END_USER_HEADER, end_user);
    }
    request
        .body(Body::from(
            r#"{"model":"claude-sonnet-4-6","max_tokens":50,"messages":[{"role":"user","content":"hi"}]}"#,
        ))
        .unwrap()
}

fn reason(response: &axum::response::Response) -> &str {
    response
        .headers()
        .get("x-garmr-reason")
        .map_or("", |value| value.to_str().unwrap())
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
}

#[sqlx::test]
async fn an_untrusted_keys_assertion_is_a_403_with_its_own_reason_and_creates_nothing(
    pool: PgPool,
) {
    // Arrange
    let upstream = anthropic_answering(0).await;
    let gateway = gateway(&pool, &upstream, "5.00").await;

    // Act
    let refused = gateway
        .app
        .clone()
        .oneshot(messages(LAPTOP_KEY, Some(END_USER)))
        .await
        .unwrap();

    // Assert
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    assert_eq!(reason(&refused), "end_user_not_allowed");
    assert_eq!(
        refused.headers().get("x-should-retry").unwrap(),
        "false",
        "the same request fails the same way"
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM end_users").await, 0);
    gateway.writer.finish(Duration::from_secs(2)).await;
}

#[sqlx::test]
async fn first_sight_under_a_burst_creates_one_end_user_and_one_budget(pool: PgPool) {
    // Arrange: 20 requests at once, the same end user never seen before.
    const BURST: usize = 20;
    let upstream = anthropic_answering(BURST as u64).await;
    let gateway = gateway(&pool, &upstream, "5.00").await;

    // Act
    let answers = futures_util::future::join_all((0..BURST).map(|_| {
        gateway
            .app
            .clone()
            .oneshot(messages(AGENT_KEY, Some(END_USER)))
    }))
    .await;
    gateway.writer.finish(Duration::from_secs(5)).await;

    // Assert
    for answer in &answers {
        assert_eq!(answer.as_ref().unwrap().status(), StatusCode::OK);
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM end_users").await, 1);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM budgets WHERE scope = 'end_user'"
        )
        .await,
        1,
        "one daily budget from the plan, not one per request"
    );
    let stored: Vec<u8> = sqlx::query_scalar("SELECT external_id_hash FROM end_users")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored, hash_end_user(END_USER), "only the hash is stored");
    let sent = upstream.received_requests().await.unwrap();
    assert!(
        sent.iter()
            .all(|request| !request.headers.contains_key(END_USER_HEADER)),
        "the end user never reaches the provider"
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM spend_counters
             WHERE subject_kind = 'end_user' AND period = 'daily' AND spent_micros > 0"
        )
        .await,
        1,
        "spend is counted for the end user"
    );
    let spend = call(
        &admin(&pool),
        "GET",
        "/admin/v1/orgs/acme/spend?limit=100",
        None,
    )
    .await;
    assert_eq!(spend.status, StatusCode::OK, "{spend:?}");
    let end_users: Vec<_> = spend.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["subject_kind"] == "end_user")
        .collect();
    assert_eq!(end_users.len(), 1, "the admin spend read reports it");
    assert!(end_users[0]["periods"][0]["spent_micros"].as_i64().unwrap() > 0);
}

#[sqlx::test]
async fn an_end_user_budget_from_the_plan_refuses_on_the_first_request(pool: PgPool) {
    // Arrange: a $0 plan blocks every end user; the key alone is not limited.
    let upstream = anthropic_answering(1).await;
    let gateway = gateway(&pool, &upstream, "0").await;

    // Act
    let as_end_user = gateway
        .app
        .clone()
        .oneshot(messages(AGENT_KEY, Some(END_USER)))
        .await
        .unwrap();
    let without = gateway
        .app
        .clone()
        .oneshot(messages(AGENT_KEY, None))
        .await
        .unwrap();
    gateway.writer.finish(Duration::from_secs(2)).await;

    // Assert
    assert_eq!(as_end_user.status(), StatusCode::FORBIDDEN);
    assert_eq!(reason(&as_end_user), "budget_exhausted");
    assert_eq!(
        as_end_user
            .headers()
            .get("x-garmr-budget-exhausted")
            .unwrap(),
        "end_user/daily"
    );
    assert_eq!(without.status(), StatusCode::OK);
}

#[sqlx::test]
async fn the_end_user_appears_in_logs_only_as_its_hash(pool: PgPool) {
    // Arrange
    let upstream = anthropic_answering(1).await;
    let gateway = gateway(&pool, &upstream, "5.00").await;
    // The binary's one global log (`aliases`): a subscriber per test
    // would race with the others over tracing's callsite cache.
    aliases::watch_log();

    // Act: one admitted request and one refused (an untrusted key).
    let app = gateway.app.clone();
    let (admitted, refused) = async move {
        let admitted = app
            .clone()
            .oneshot(messages(AGENT_KEY, Some(END_USER)))
            .await
            .unwrap();
        let refused = app
            .oneshot(messages(LAPTOP_KEY, Some(END_USER)))
            .await
            .unwrap();
        let statuses = (admitted.status(), refused.status());
        // Each request's usage line is written once its body is done.
        for answer in [admitted, refused] {
            axum::body::to_bytes(answer.into_body(), usize::MAX)
                .await
                .unwrap();
        }
        statuses
    }
    .await;
    gateway.writer.finish(Duration::from_secs(2)).await;

    // Assert
    assert_eq!(admitted, StatusCode::OK);
    assert_eq!(refused, StatusCode::FORBIDDEN);
    let logs = aliases::LOG.text();
    assert!(!logs.contains(END_USER), "the raw end user was logged");
    assert!(
        !logs.contains("customer-4711"),
        "part of the end user was logged"
    );
    assert!(
        logs.contains(&hex::encode(hash_end_user(END_USER))),
        "the usage line names the end user by its hash"
    );
}

#[sqlx::test]
async fn a_malformed_or_repeated_end_user_header_is_a_400(pool: PgPool) {
    // Arrange
    let upstream = anthropic_answering(0).await;
    let gateway = gateway(&pool, &upstream, "5.00").await;
    let mut repeated = messages(AGENT_KEY, Some(END_USER));
    repeated
        .headers_mut()
        .append(END_USER_HEADER, "someone-else".parse().unwrap());
    let too_long = "x".repeat(garmr::identity::MAX_END_USER_LEN + 1);

    // Act + Assert
    for (what, request) in [
        ("repeated", repeated),
        ("empty", messages(AGENT_KEY, Some(""))),
        ("too long", messages(AGENT_KEY, Some(&too_long))),
        ("padded", messages(AGENT_KEY, Some(" padded "))),
    ] {
        let answer = gateway.app.clone().oneshot(request).await.unwrap();
        assert_eq!(answer.status(), StatusCode::BAD_REQUEST, "{what}");
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&body).contains(END_USER),
            "{what}: the answer echoed the end user"
        );
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM end_users").await, 0);
    gateway.writer.finish(Duration::from_secs(2)).await;
}
