//! Request decisions (milestone 5a slice 5): one best-effort row per
//! request for the admin lookup, its rules enforced by Postgres.

use sqlx::PgPool;

use crate::schema::fixtures::*;

const ID: &str = "req_garmr_0123456789abcdef0123456789abcdef";

async fn insert(pool: &PgPool, id: &str, decisions: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO request_decisions (request_id, decisions) VALUES ($1, $2::jsonb)")
        .bind(id)
        .bind(decisions)
        .execute(pool)
        .await
        .map(|_| ())
}

#[sqlx::test]
async fn a_request_has_one_decisions_row(pool: PgPool) {
    // Arrange
    insert(&pool, ID, "[]").await.expect("first row");

    // Act
    let result = insert(&pool, ID, "[]").await;

    // Assert
    assert_violates(result, UNIQUE, "request_decisions_pkey", "same request");
}

#[sqlx::test]
async fn a_row_is_keyed_by_a_gateway_request_id_only(pool: PgPool) {
    for id in [
        "",
        "req_garmr_",
        "req_garmr_0123456789ABCDEF0123456789abcdef",
        "req_garmr_0123456789abcdef0123456789abcde",
        "req_other_0123456789abcdef0123456789abcdef",
        "req_garmr_0123456789abcdef0123456789abcdef\n",
    ] {
        // Act
        let result = insert(&pool, id, "[]").await;

        // Assert
        assert_violates(result, CHECK, "request_decisions_id_shape", id);
    }
}

#[sqlx::test]
async fn decisions_are_an_array(pool: PgPool) {
    // Act
    let result = insert(&pool, ID, r#"{"phase":"route"}"#).await;

    // Assert
    assert_violates(result, CHECK, "request_decisions_is_array", "an object");
}

#[sqlx::test]
async fn decisions_are_bounded_in_size(pool: PgPool) {
    // Arrange: one element far larger than any request's phases.
    let large = format!(r#"[{{"reason":"{}"}}]"#, "x".repeat(16_384));

    // Act
    let result = insert(&pool, ID, &large).await;

    // Assert
    assert_violates(result, CHECK, "request_decisions_bounded", "too large");
}

#[sqlx::test]
async fn a_row_records_when_postgres_wrote_it(pool: PgPool) {
    // Arrange
    let phases = r#"[{"phase":"route","outcome":"routed","provider":"openai"}]"#;

    // Act
    insert(&pool, ID, phases).await.expect("row");

    // Assert
    let (fresh, kept): (bool, String) = sqlx::query_as(
        "SELECT recorded_at > now() - interval '1 minute', decisions::text
         FROM request_decisions WHERE request_id = $1",
    )
    .bind(ID)
    .fetch_one(&pool)
    .await
    .expect("read");
    assert!(fresh);
    assert_eq!(
        kept,
        r#"[{"phase": "route", "outcome": "routed", "provider": "openai"}]"#
    );
}
