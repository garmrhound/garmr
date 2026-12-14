//! `GET /garmr/v1/budget`: the caller's own and team budgets, what is left
//! of each, and the tightest; never the org's. Bounded, so a client looping
//! on it can't starve admission.

use crate::common;

use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use common::{
    ALICE_KEY,
    gate::{FakeGate, allow_all},
    gateway_with_gate,
};
use garmr::{money::Micros, policy::Enforcement};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const BUDGET: &str = "/garmr/v1/budget";
/// $1,000.
const PLENTY: Micros = Micros::new(1_000_000_000);

fn get(path: &str, key: Option<&str>) -> Request<Body> {
    let builder = Request::get(path);
    let builder = match key {
        Some(key) => builder.header("x-api-key", key),
        None => builder,
    };
    builder.body(Body::empty()).unwrap()
}

async fn send(app: Router, request: Request<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// No upstream is needed to read a budget.
fn app_with(gate: std::sync::Arc<dyn garmr::budget::BudgetGate>) -> Router {
    gateway_with_gate("http://127.0.0.1:9", gate).0
}

#[tokio::test]
async fn the_caller_sees_what_is_left_of_their_budget_in_decimal_dollars() {
    // Arrange: $3 of the member's $1,000 daily budget spent.
    let gate = FakeGate::new(Enforcement::Strict, PLENTY);
    gate.set_spent(Micros::new(3_000_000));

    // Act
    let (status, _, body) = send(app_with(gate), get(BUDGET, Some(ALICE_KEY))).await;

    // Assert
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["budgets"],
        json!([{
            "scope": "member",
            "period": "daily",
            "limit_usd": "1000.00",
            "remaining_usd": "997.00",
            "limit_tokens": null,
            "remaining_tokens": null,
        }])
    );
    assert_eq!(
        body["tightest"]["usd"],
        json!({"scope": "member", "period": "daily", "remaining_usd": "997.00"})
    );
    assert_eq!(body["tightest"]["tokens"], Value::Null);
    assert!(
        body["as_of"].as_str().is_some_and(|at| at.ends_with('Z')),
        "{body}"
    );
}

#[tokio::test]
async fn no_team_or_member_budget_is_an_empty_list() {
    // Act
    let (status, _, body) = send(app_with(allow_all()), get(BUDGET, Some(ALICE_KEY))).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["budgets"], json!([]));
    assert_eq!(body["tightest"], json!({"usd": null, "tokens": null}));
}

#[tokio::test]
async fn the_endpoint_needs_a_gateway_key() {
    for (case, key) in [("no key", None), ("wrong key", Some("sk-garmr-not-a-key"))] {
        // Act
        let (status, _, body) = send(app_with(allow_all()), get(BUDGET, key)).await;

        // Assert
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}");
        assert_eq!(body["error"]["type"], "authentication_error", "{case}");
    }
}

#[tokio::test]
async fn the_endpoint_and_the_headers_agree() {
    // Arrange: one request, then the endpoint, on the same gate.
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "type": "message",
            "model": "claude-sonnet-5-5",
            "usage": {"input_tokens": 3, "output_tokens": 2},
        })))
        .mount(&upstream)
        .await;
    let gate = FakeGate::new(Enforcement::Strict, PLENTY);
    let (app, _) = gateway_with_gate(&upstream.uri(), gate);
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({
                "model": "claude-sonnet-5-5",
                "max_tokens": 1_000,
                "messages": [{"role": "user", "content": "hi"}],
            })
            .to_string(),
        ))
        .unwrap();

    // Act
    let (_, headers, _) = send(app.clone(), request).await;
    let (_, _, body) = send(app, get(BUDGET, Some(ALICE_KEY))).await;

    // Assert
    assert_eq!(
        body["tightest"]["usd"]["remaining_usd"],
        headers["x-garmr-budget-remaining-usd"].to_str().unwrap()
    );
}

#[tokio::test]
async fn a_burst_beyond_the_read_limit_is_turned_away_not_queued() {
    // Arrange: every read takes a while.
    let gate = FakeGate::slow(Enforcement::Strict, PLENTY, Duration::from_millis(300));
    let app = app_with(gate);

    // Act: more reads at once than the endpoint allows.
    let replies = futures_util::future::join_all(
        (0..8).map(|_| send(app.clone(), get(BUDGET, Some(ALICE_KEY)))),
    )
    .await;

    // Assert
    let busy: Vec<_> = replies
        .iter()
        .filter(|(status, _, _)| *status == StatusCode::SERVICE_UNAVAILABLE)
        .collect();
    assert_eq!(busy.len(), 4, "four read, four are turned away");
    for (_, headers, body) in busy {
        assert_eq!(headers["x-should-retry"], "true");
        assert_eq!(body["error"]["type"], "api_error");
    }
}

#[tokio::test]
async fn a_read_from_memory_takes_no_read_slot_and_says_when_its_spend_was_read() {
    // Arrange: four slow database reads hold every read slot.
    let gate = FakeGate::slow(Enforcement::Strict, PLENTY, Duration::from_millis(500));
    gate.set_spent(Micros::new(3_000_000));
    let app = app_with(gate.clone());
    let holding: Vec<_> = (0..4)
        .map(|_| tokio::spawn(send(app.clone(), get(BUDGET, Some(ALICE_KEY)))))
        .collect();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (turned_away, _, _) = send(app.clone(), get(BUDGET, Some(ALICE_KEY))).await;

    // Act: the gate can now answer from a copy read at a known time.
    let as_of = time::macros::utc_datetime!(2026-12-09 08:00:00.25);
    gate.answer_from_memory(as_of);
    let replies = futures_util::future::join_all(
        (0..4).map(|_| send(app.clone(), get(BUDGET, Some(ALICE_KEY)))),
    )
    .await;

    // Assert: with every slot taken, a database read is turned away and
    // reads from memory are all answered, as of the copy's read, not now.
    assert_eq!(
        turned_away,
        StatusCode::SERVICE_UNAVAILABLE,
        "every slot held"
    );
    for (status, headers, body) in &replies {
        assert_eq!(*status, StatusCode::OK, "{body}");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(body["as_of"], "2026-12-09T08:00:00.25Z");
        assert_eq!(body["budgets"][0]["remaining_usd"], "997.00");
    }
    for held in holding {
        assert_eq!(held.await.unwrap().0, StatusCode::OK);
    }
}

#[tokio::test]
async fn other_garmr_paths_and_methods_are_not_served() {
    // Act
    let (other, _, _) = send(
        app_with(allow_all()),
        get("/garmr/v1/other", Some(ALICE_KEY)),
    )
    .await;
    let post = Request::post(BUDGET)
        .header("x-api-key", ALICE_KEY)
        .body(Body::empty())
        .unwrap();
    let (posted, _, _) = send(app_with(allow_all()), post).await;

    // Assert
    assert_eq!(other, StatusCode::NOT_FOUND);
    assert_eq!(posted, StatusCode::METHOD_NOT_ALLOWED);
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn a_tool_calls_only_member_budget_is_omitted_from_my_budget() {
    // Arrange: an ephemeral gateway seeded with a tool-calls-only member budget.
    let secret = "sk-garmr-tool-calls-only-my-budget-alice";
    let source = format!(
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
key_sha256 = "{hash}"

[[budgets]]
org = "acme"
scope = "member"
team = "payments"
member = "alice"
period = "daily"
limit_tool_calls = 50
"#,
        hash = hex::encode(garmr::identity::hash_key(secret)),
    );
    let seed = garmr::admin::seed::Seed::parse(&source).expect("parse seed");
    let providers = crate::ephemeral::providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let snapshot = seed
        .snapshot(&providers.catalogs(), time::UtcDateTime::now())
        .expect("snapshot");
    let cache = std::sync::Arc::new(garmr::control::ControlCache::new(snapshot));
    let (gate, sink) = garmr::store::memory_store(cache.clone(), 10);
    let state = garmr::AppState::from_providers(cache, providers, std::sync::Arc::new(gate))
        .with_usage_sink(std::sync::Arc::new(garmr::record::outbox::Outbox::gateway(
            None,
            std::sync::Arc::new(sink),
        )));
    let app = garmr::build_app(state);

    // Act
    let (status, _, body) = send(app, get(BUDGET, Some(secret))).await;

    // Assert: no all-null ghost entry is returned.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["budgets"], json!([]));
    assert_eq!(body["tightest"], json!({"usd": null, "tokens": null}));
}

#[sqlx::test]
async fn a_tool_calls_only_postgres_budget_is_omitted_from_my_budget(pool: sqlx::PgPool) {
    // Arrange: a Postgres database holding an active tool_calls-only budget
    // row (migration 0010 is always present), read by both default non-mcp and
    // mcp builds.
    let mut conn = pool.acquire().await.expect("conn");
    let secret = "sk-garmr-tool-calls-only-pg-budget-alice";
    let t = crate::control::fixtures::tenant(&mut conn, "acme", secret).await;
    sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, team_id, membership_id, period, limit_tool_calls,
              enabled, effective_from, created_by)
         VALUES ($1, 'developer', $2, $3, 'daily', 50, true, '1970-01-01T00:00:00Z', 'ops')",
    )
    .bind(t.org)
    .bind(t.team)
    .bind(t.membership)
    .execute(&pool)
    .await
    .expect("insert tool_calls-only budget");

    let store = garmr::store::PgStore::from_pool(pool);
    let providers = crate::ephemeral::providers("http://127.0.0.1:9", "http://127.0.0.1:9");
    let snapshot = store
        .load_snapshot(&providers.catalogs())
        .await
        .expect("snapshot");
    let cache = std::sync::Arc::new(garmr::control::ControlCache::new(snapshot));
    let outage = std::sync::Arc::new(garmr::store::Outage::new(100));
    let gate = std::sync::Arc::new(garmr::store::PgBudgetGate::new(
        store,
        cache.clone(),
        10,
        Duration::from_secs(5),
        outage,
    ));
    let state = garmr::AppState::from_providers(cache, providers, gate);
    let app = garmr::build_app(state);

    // Act
    let (status, _, body) = send(app, get(BUDGET, Some(secret))).await;

    // Assert: default non-mcp and mcp builds alike emit no all-null ghost entry.
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["budgets"], json!([]));
    assert_eq!(body["tightest"], json!({"usd": null, "tokens": null}));
}
