//! Gateway heartbeats (milestone 5a): one row per running gateway, written
//! with each spend resync.

use sqlx::PgPool;
use uuid::Uuid;

use crate::schema::fixtures::*;

#[sqlx::test]
async fn a_gateway_has_one_heartbeat_row(pool: PgPool) {
    // Arrange
    let gateway = Uuid::new_v4();
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(gateway)
        .execute(&pool)
        .await
        .expect("first heartbeat");

    // Act
    let result = sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(gateway)
        .execute(&pool)
        .await;

    // Assert
    assert_violates(result, UNIQUE, "gateway_heartbeats_pkey", "same gateway");
}

#[sqlx::test]
async fn a_heartbeat_is_never_seen_before_its_gateway_started(pool: PgPool) {
    // Arrange
    let gateway = Uuid::new_v4();

    // Act
    let result = sqlx::query(
        "INSERT INTO gateway_heartbeats (gateway_id, started_at, last_seen)
         VALUES ($1, now(), now() - interval '1 second')",
    )
    .bind(gateway)
    .execute(&pool)
    .await;

    // Assert
    assert_violates(
        result,
        CHECK,
        "gateway_heartbeats_seen_after_start",
        "seen before start",
    );
}

#[sqlx::test]
async fn a_heartbeats_window_is_positive(pool: PgPool) {
    // Act
    let result =
        sqlx::query("INSERT INTO gateway_heartbeats (gateway_id, live_for_ms) VALUES ($1, 0)")
            .bind(Uuid::new_v4())
            .execute(&pool)
            .await;

    // Assert
    assert_violates(
        result,
        CHECK,
        "gateway_heartbeats_live_for_positive",
        "zero window",
    );
}

#[sqlx::test]
async fn a_heartbeats_window_is_never_negative(pool: PgPool) {
    // Act
    let result =
        sqlx::query("INSERT INTO gateway_heartbeats (gateway_id, live_for_ms) VALUES ($1, -1)")
            .bind(Uuid::new_v4())
            .execute(&pool)
            .await;

    // Assert
    assert_violates(
        result,
        CHECK,
        "gateway_heartbeats_live_for_positive",
        "negative window",
    );
}

#[sqlx::test]
async fn a_heartbeat_without_a_window_is_a_gateway_from_before_claims(pool: PgPool) {
    // Act: a gateway that writes heartbeats but predates claims writes no
    // window (v0.1.0 writes no heartbeat at all).
    let result = sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(Uuid::new_v4())
        .execute(&pool)
        .await;

    // Assert
    result.expect("a NULL window is allowed");
}
