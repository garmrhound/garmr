//! `GET /admin/v1/requests/{id}` (milestone 5a slice 5): one request's
//! decisions by its gateway request ID; a 404 for any ID not held.

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{HeaderValue, Request, StatusCode},
};
use garmr::{
    AppState, build_app,
    record::outbox::Outbox,
    request_id::REQUEST_ID_HEADER,
    store::{PgStore, decision_store},
};
use http_body_util::BodyExt;
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt;
use wiremock::ResponseTemplate;

use super::fixtures::{Reply, admin, call, call_as};
use crate::common::{
    alice_store,
    openai::{self, OLLAMA_MODEL, chat},
};

const ID: &str = "req_garmr_0123456789abcdef0123456789abcdef";

#[sqlx::test]
async fn a_held_requests_decisions_come_back_in_order(pool: PgPool) {
    // Arrange
    let phases = json!([
        {"phase": "read", "outcome": "accepted"},
        {"phase": "admit", "outcome": "refused", "provider": "openai",
         "reason": "budget_exhausted"},
    ]);
    sqlx::query("INSERT INTO request_decisions (request_id, decisions) VALUES ($1, $2)")
        .bind(ID)
        .bind(&phases)
        .execute(&pool)
        .await
        .expect("row");

    // Act
    let reply = call(
        &admin(&pool),
        "GET",
        &format!("/admin/v1/requests/{ID}"),
        None,
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    assert_eq!(reply.body["request_id"], ID);
    assert_eq!(reply.body["decisions"], phases);
    assert!(
        reply.body["recorded_at"]
            .as_str()
            .is_some_and(|at| at.ends_with('Z'))
    );
}

#[sqlx::test]
async fn an_id_not_held_is_a_404_that_says_a_record_can_be_missing(pool: PgPool) {
    for id in [
        ID,
        "not-a-request-id",
        "req_garmr_0123456789ABCDEF0123456789abcdef",
        "req_garmr_%27%20OR%201%3D1",
    ] {
        // Act
        let reply = call(
            &admin(&pool),
            "GET",
            &format!("/admin/v1/requests/{id}"),
            None,
        )
        .await;

        // Assert: the same answer for every ID not held, never an echo.
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{id}");
        assert_eq!(reply.kind(), "not_found", "{id}");
        assert!(reply.message().contains("dropped, expired"), "{id}");
        assert!(!reply.message().contains(id), "{id}");
    }
}

/// Sends `request` through `gateway`, reads its body, and returns its
/// request ID and status.
async fn send(gateway: &axum::Router, request: Request<Body>) -> (String, StatusCode) {
    let response = gateway.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let id = response.headers()[REQUEST_ID_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    response.into_body().collect().await.unwrap();
    (id, status)
}

/// The lookup for `id`, waiting for the writer, which runs apart from the
/// request.
async fn looked_up(pool: &PgPool, id: &str) -> Reply {
    let path = format!("/admin/v1/requests/{id}");
    let mut reply = call(&admin(pool), "GET", &path, None).await;
    for _ in 0..100 {
        if reply.status == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        reply = call(&admin(pool), "GET", &path, None).await;
    }
    reply
}

/// Each phase's phase, outcome, provider and upstream status.
fn phases(reply: &Reply) -> Vec<serde_json::Value> {
    reply.body["decisions"]
        .as_array()
        .expect("decisions")
        .iter()
        .map(|row| {
            json!([
                row["phase"],
                row["outcome"],
                row["provider"],
                row["upstream_status"]
            ])
        })
        .collect()
}

async fn stored(pool: &PgPool, id: &str) -> String {
    sqlx::query_scalar("SELECT decisions::text FROM request_decisions WHERE request_id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("row")
}

#[sqlx::test]
async fn a_request_through_the_gateway_can_be_looked_up_without_its_prompt(pool: PgPool) {
    // Arrange: a gateway whose outbox stores decisions, a provider that
    // answers, and a marker that must never be stored: in the prompt and a
    // header of an answered request, and as the model name of an unrouted
    // one (the 404's route row is where a client-chosen name comes nearest).
    let marker = "decision-lookup-prompt-marker";
    let ollama = openai::openai_answering(ResponseTemplate::new(200).set_body_raw(
        openai::fixture("ollama_chat_completion.json"),
        "application/json",
    ))
    .await;
    let providers = openai::providers("http://127.0.0.1:9", &ollama.uri());
    let gate = openai::allow_all_for(&providers, "ollama");
    let (decisions, _writer) = decision_store(&PgStore::from_pool(pool.clone()), 16, None);
    let outbox = Outbox::new(vec![Arc::new(decisions)]);
    let gateway = build_app(
        AppState::from_providers(Arc::new(alice_store()), providers, gate)
            .with_usage_sink(Arc::new(outbox)),
    );
    let mut answered = chat(&json!({
        "model": OLLAMA_MODEL,
        "messages": [{"role": "user", "content": marker}],
    }));
    answered
        .headers_mut()
        .insert("x-client-note", HeaderValue::from_static(marker));
    let unrouted = chat(&json!({
        "model": marker,
        "messages": [{"role": "user", "content": "hi"}],
    }));
    let (answered_id, answered_status) = send(&gateway, answered).await;
    let (unrouted_id, unrouted_status) = send(&gateway, unrouted).await;
    assert_eq!(answered_status, StatusCode::OK);
    assert_eq!(unrouted_status, StatusCode::NOT_FOUND);

    // Act
    let answered = looked_up(&pool, &answered_id).await;
    let unrouted = looked_up(&pool, &unrouted_id).await;

    // Assert
    assert_eq!(answered.status, StatusCode::OK, "{answered:?}");
    assert_eq!(
        phases(&answered),
        [
            json!(["read", "accepted", null, null]),
            json!(["route", "routed", "ollama", null]),
            json!(["admit", "admitted", "ollama", null]),
            json!(["send", "answered", "ollama", 200]),
        ]
    );
    assert_eq!(unrouted.status, StatusCode::OK, "{unrouted:?}");
    assert_eq!(
        phases(&unrouted),
        [
            json!(["read", "accepted", null, null]),
            json!(["route", "refused", null, null]),
        ]
    );
    for (id, reply) in [(&answered_id, &answered), (&unrouted_id, &unrouted)] {
        assert!(!stored(&pool, id).await.contains(marker), "nothing stored");
        assert!(!reply.body.to_string().contains(marker), "nothing returned");
    }
}

#[sqlx::test]
async fn the_lookup_needs_the_admin_token(pool: PgPool) {
    // Arrange
    sqlx::query("INSERT INTO request_decisions (request_id, decisions) VALUES ($1, '[]')")
        .bind(ID)
        .execute(&pool)
        .await
        .expect("row");

    // Act
    let reply = call_as(
        &admin(&pool),
        "sk-garmr-not-an-admin-token",
        "GET",
        &format!("/admin/v1/requests/{ID}"),
        None,
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(!reply.body.to_string().contains("decisions"));
}

#[sqlx::test]
async fn the_lookup_while_the_database_is_unreachable_is_a_retryable_503(pool: PgPool) {
    // Arrange: a pool whose server refuses every connection (nothing listens
    // on port 9), as when Postgres is down (#71's review LOW 5).
    let unreachable = PgPoolOptions::new()
        .acquire_timeout(Duration::from_secs(2))
        .connect_lazy_with((*pool.connect_options()).clone().port(9));
    let app = admin(&unreachable);

    // Act
    let reply = call(&app, "GET", &format!("/admin/v1/requests/{ID}"), None).await;
    let malformed = call(&app, "GET", "/admin/v1/requests/not-a-request-id", None).await;

    // Assert: a 503 the client may retry, never a 404 (which would read as
    // "no record") and never the id or the database's own text; an id that
    // can't be a gateway request id is still the 404, without the database.
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE, "{reply:?}");
    assert_eq!(reply.kind(), "unavailable", "{reply:?}");
    assert_eq!(reply.headers["retry-after"], "1");
    assert!(!reply.body.to_string().contains(ID), "{reply:?}");
    assert_eq!(reply.message(), "the database is unavailable; try again");
    assert_eq!(malformed.status, StatusCode::NOT_FOUND, "{malformed:?}");
    assert_eq!(malformed.kind(), "not_found");
}
