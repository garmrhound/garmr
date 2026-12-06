//! Budget claims (milestone 5a slice 3): one row per gateway and budget,
//! for a gateway with a heartbeat.

use sqlx::PgPool;
use uuid::Uuid;

use crate::schema::fixtures::*;

/// A heartbeat and a counter to claim on: (gateway, subject).
async fn claimable(pool: &PgPool) -> (Uuid, Uuid) {
    let gateway = Uuid::new_v4();
    let subject = Uuid::new_v4();
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(gateway)
        .execute(pool)
        .await
        .expect("heartbeat");
    sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
         VALUES ('org', $1, 'daily', '2026-12-02')",
    )
    .bind(subject)
    .execute(pool)
    .await
    .expect("counter");
    (gateway, subject)
}

async fn insert_claim(
    pool: &PgPool,
    gateway: Uuid,
    subject: Uuid,
    micros: Option<i64>,
    tokens: Option<i64>,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period, period_start,
                                    claim_micros, claim_tokens)
         VALUES ($1, 'org', $2, 'daily', '2026-12-02', $3, $4)",
    )
    .bind(gateway)
    .bind(subject)
    .bind(micros)
    .bind(tokens)
    .execute(pool)
    .await
}

#[sqlx::test]
async fn a_gateway_has_one_claim_per_budget(pool: PgPool) {
    // Arrange
    let (gateway, subject) = claimable(&pool).await;
    insert_claim(&pool, gateway, subject, Some(1), None)
        .await
        .expect("first claim");

    // Act
    let result = insert_claim(&pool, gateway, subject, Some(2), None).await;

    // Assert
    assert_violates(result, UNIQUE, "budget_claims_pkey", "same budget");
}

#[sqlx::test]
async fn a_claim_needs_its_gateways_heartbeat(pool: PgPool) {
    // Arrange
    let (_, subject) = claimable(&pool).await;

    // Act
    let result = insert_claim(&pool, Uuid::new_v4(), subject, Some(1), None).await;

    // Assert
    assert_violates(
        result,
        FOREIGN_KEY,
        "budget_claims_gateway_fkey",
        "no heartbeat",
    );
}

#[sqlx::test]
async fn a_claim_is_never_negative(pool: PgPool) {
    // Arrange
    let (gateway, subject) = claimable(&pool).await;

    // Act
    let micros = insert_claim(&pool, gateway, subject, Some(-1), None).await;
    let tokens = insert_claim(&pool, gateway, subject, None, Some(-1)).await;

    // Assert
    assert_violates(micros, CHECK, "budget_claims_micros_not_negative", "micros");
    assert_violates(tokens, CHECK, "budget_claims_tokens_not_negative", "tokens");
}

#[sqlx::test]
async fn a_claim_claims_at_least_one_measure(pool: PgPool) {
    // Arrange
    let (gateway, subject) = claimable(&pool).await;

    // Act
    let result = insert_claim(&pool, gateway, subject, None, None).await;

    // Assert
    assert_violates(result, CHECK, "budget_claims_something_claimed", "nothing");
}

#[sqlx::test]
async fn a_gateways_claims_go_with_its_heartbeat(pool: PgPool) {
    // Arrange
    let (gateway, subject) = claimable(&pool).await;
    insert_claim(&pool, gateway, subject, Some(1), Some(1))
        .await
        .expect("claim");

    // Act
    sqlx::query("DELETE FROM gateway_heartbeats WHERE gateway_id = $1")
        .bind(gateway)
        .execute(&pool)
        .await
        .expect("delete");

    // Assert
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM budget_claims")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(left, 0);
}

/// Inserts one claim with the given subject kind and period.
async fn insert_claim_as(
    pool: &PgPool,
    gateway: Uuid,
    subject_kind: &str,
    period: &str,
) -> Result<sqlx::postgres::PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period, period_start,
                                    claim_micros)
         VALUES ($1, $2, $3, $4, '2026-11-30', 1)",
    )
    .bind(gateway)
    .bind(subject_kind)
    .bind(Uuid::new_v4())
    .bind(period)
    .execute(pool)
    .await
}

#[sqlx::test]
async fn a_claim_names_a_subject_kind_the_counters_know(pool: PgPool) {
    // Arrange
    let (gateway, _) = claimable(&pool).await;

    // Act
    let known = insert_claim_as(&pool, gateway, "membership", "weekly").await;
    let unknown = insert_claim_as(&pool, gateway, "developer", "weekly").await;

    // Assert
    known.expect("membership is a counter's subject kind");
    assert_violates(
        unknown,
        CHECK,
        "budget_claims_subject_kind_known",
        "unknown subject kind",
    );
}

#[sqlx::test]
async fn a_claim_names_a_period_the_counters_know(pool: PgPool) {
    // Arrange
    let (gateway, _) = claimable(&pool).await;

    // Act
    let known = insert_claim_as(&pool, gateway, "team", "monthly").await;
    let unknown = insert_claim_as(&pool, gateway, "team", "hourly").await;

    // Assert
    known.expect("monthly is a counter's period");
    assert_violates(
        unknown,
        CHECK,
        "budget_claims_period_known",
        "unknown period",
    );
}

#[sqlx::test]
async fn claims_are_found_by_their_counter(pool: PgPool) {
    // Act
    let index: Option<String> = sqlx::query_scalar(
        "SELECT indexdef FROM pg_indexes
         WHERE tablename = 'budget_claims' AND indexname = 'budget_claims_by_counter'",
    )
    .fetch_optional(&pool)
    .await
    .expect("read the index");

    // Assert
    let index = index.expect("every claim and near-zone admission sums by counter");
    assert!(
        index.contains("(subject_kind, subject_id, period, period_start)"),
        "{index}"
    );
}
