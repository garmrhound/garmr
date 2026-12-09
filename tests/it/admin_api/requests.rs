//! `GET /admin/v1/requests/{id}` (milestone 5a slice 5): one request's
//! decisions by its gateway request ID; a 404 for any ID not held.

use std::{sync::Arc, time::Duration};

use axum::http::StatusCode;
use garmr::{
    AppState, build_app,
    record::outbox::Outbox,
    request_id::REQUEST_ID_HEADER,
    store::{PgStore, decision_store},
};
use http_body_util::BodyExt;
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;
use wiremock::ResponseTemplate;

use super::fixtures::{admin, call, call_as};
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

#[sqlx::test]
async fn a_request_through_the_gateway_can_be_looked_up_without_its_prompt(pool: PgPool) {
    // Arrange: a gateway whose outbox stores decisions, a provider that
    // answers, and a marker in the prompt that must never be stored.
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
    let body = json!({
        "model": OLLAMA_MODEL,
        "messages": [{"role": "user", "content": marker}],
    });
    let response = gateway.oneshot(chat(&body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let id = response.headers()[REQUEST_ID_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    response.into_body().collect().await.unwrap();
    let path = format!("/admin/v1/requests/{id}");

    // Act: the writer runs apart from the request, so wait for the row.
    let mut reply = call(&admin(&pool), "GET", &path, None).await;
    for _ in 0..100 {
        if reply.status == StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        reply = call(&admin(&pool), "GET", &path, None).await;
    }

    // Assert
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    let phases: Vec<_> = reply.body["decisions"]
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
        .collect();
    assert_eq!(
        phases,
        [
            json!(["read", "accepted", null, null]),
            json!(["route", "routed", "ollama", null]),
            json!(["admit", "admitted", "ollama", null]),
            json!(["send", "answered", "ollama", 200]),
        ]
    );
    let stored: String =
        sqlx::query_scalar("SELECT decisions::text FROM request_decisions WHERE request_id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .expect("row");
    assert!(!stored.contains(marker), "no prompt text stored");
    assert!(!reply.body.to_string().contains(marker), "none returned");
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
