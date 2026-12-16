//! Schema tests for migration 0015 (end-user budgets from a trusted key).

use sqlx::PgPool;
use uuid::Uuid;

use crate::schema::fixtures::*;

#[sqlx::test]
async fn end_users_table_enforces_hash_len_asserted_uniqueness_and_immutability(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let hash = [0x42u8; 32];

    // Invalid hash length -> end_users_hash_len.
    let res = sqlx::query(
        "INSERT INTO end_users (org_id, external_id_hash, asserted) VALUES ($1, $2, true)",
    )
    .bind(t.org)
    .bind(&hash[..16])
    .execute(&pool)
    .await;
    assert_violates(res, CHECK, "end_users_hash_len", "short hash");

    // Non-asserted end user -> end_users_asserted_only.
    let res = sqlx::query(
        "INSERT INTO end_users (org_id, external_id_hash, asserted) VALUES ($1, $2, false)",
    )
    .bind(t.org)
    .bind(&hash[..])
    .execute(&pool)
    .await;
    assert_violates(res, CHECK, "end_users_asserted_only", "asserted=false");

    // Valid insert succeeds.
    let eu_id: Uuid = sqlx::query_scalar(
        "INSERT INTO end_users (org_id, external_id_hash, asserted)
         VALUES ($1, $2, true) RETURNING id",
    )
    .bind(t.org)
    .bind(&hash[..])
    .fetch_one(&pool)
    .await
    .unwrap();

    // Duplicate (org_id, external_id_hash) -> end_users_org_hash_unique.
    let res = sqlx::query(
        "INSERT INTO end_users (org_id, external_id_hash, asserted) VALUES ($1, $2, true)",
    )
    .bind(t.org)
    .bind(&hash[..])
    .execute(&pool)
    .await;
    assert_violates(res, UNIQUE, "end_users_org_hash_unique", "duplicate hash");

    // Append-only: UPDATE, DELETE, TRUNCATE rejected with GR001.
    let err = sqlx::query("UPDATE end_users SET asserted = true WHERE id = $1")
        .bind(eu_id)
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("GR001")
    );

    let err = sqlx::query("DELETE FROM end_users WHERE id = $1")
        .bind(eu_id)
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("GR001")
    );

    let err = sqlx::query("TRUNCATE end_users CASCADE")
        .execute(&pool)
        .await
        .unwrap_err();
    assert_eq!(
        err.as_database_error().unwrap().code().as_deref(),
        Some("GR001")
    );
}

#[sqlx::test]
async fn end_user_budgets_and_plan_templates_enforce_targets_and_fks(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let other = tenant(&pool, "globex").await;
    let hash = [0x11u8; 32];
    let eu_id: Uuid = sqlx::query_scalar(
        "INSERT INTO end_users (org_id, external_id_hash, asserted)
         VALUES ($1, $2, true) RETURNING id",
    )
    .bind(t.org)
    .bind(&hash[..])
    .fetch_one(&pool)
    .await
    .unwrap();

    // end_user_plan accepts no target ids.
    sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, period, limit_micros, enabled, effective_from, created_by)
         VALUES ($1, 'end_user_plan', 'daily', 5000000, true, '2026-12-01T00:00:00Z', 'seed')",
    )
    .bind(t.org)
    .execute(&pool)
    .await
    .unwrap();

    // end_user_plan with an end_user_id is rejected by budgets_target_matches_scope.
    let res = sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, end_user_id, period, limit_micros, enabled, effective_from, created_by)
         VALUES ($1, 'end_user_plan', $2, 'daily', 5000000, true, '2026-12-02T00:00:00Z', 'seed')",
    )
    .bind(t.org)
    .bind(eu_id)
    .execute(&pool)
    .await;
    assert_violates(res, CHECK, "budgets_target_matches_scope", "plan with eu");

    // end_user without end_user_id -> budgets_target_matches_scope.
    let res = sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, period, limit_micros, enabled, effective_from, created_by)
         VALUES ($1, 'end_user', 'daily', 5000000, true, '2026-12-01T00:00:00Z', 'seed')",
    )
    .bind(t.org)
    .execute(&pool)
    .await;
    assert_violates(res, CHECK, "budgets_target_matches_scope", "eu without id");

    // end_user belonging to another org -> budgets_end_user_fk.
    let res = sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, end_user_id, period, limit_micros, enabled, effective_from, created_by)
         VALUES ($1, 'end_user', $2, 'daily', 5000000, true, '2026-12-01T00:00:00Z', 'seed')",
    )
    .bind(other.org)
    .bind(eu_id)
    .execute(&pool)
    .await;
    assert_violates(res, FOREIGN_KEY, "budgets_end_user_fk", "cross-org eu");

    // Valid end_user budget succeeds; duplicate at same effective_from hits budgets_one_version_per_start.
    sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, end_user_id, period, limit_micros, enabled, effective_from, created_by)
         VALUES ($1, 'end_user', $2, 'daily', 5000000, true, '2026-12-01T00:00:00Z', 'seed')",
    )
    .bind(t.org)
    .bind(eu_id)
    .execute(&pool)
    .await
    .unwrap();

    let res = sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, end_user_id, period, limit_micros, enabled, effective_from, created_by)
         VALUES ($1, 'end_user', $2, 'daily', 9000000, true, '2026-12-01T00:00:00Z', 'seed')",
    )
    .bind(t.org)
    .bind(eu_id)
    .execute(&pool)
    .await;
    assert_violates(
        res,
        UNIQUE,
        "budgets_one_version_per_start",
        "duplicate eu budget",
    );
}

#[sqlx::test]
async fn spend_counters_and_budget_claims_accept_end_user_subject_kind(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let hash = [0x22u8; 32];
    let eu_id: Uuid = sqlx::query_scalar(
        "INSERT INTO end_users (org_id, external_id_hash, asserted)
         VALUES ($1, $2, true) RETURNING id",
    )
    .bind(t.org)
    .bind(&hash[..])
    .fetch_one(&pool)
    .await
    .unwrap();

    // Act & Assert: spend_counters accepts 'end_user'.
    sqlx::query(
        "INSERT INTO spend_counters
             (subject_kind, subject_id, period, period_start, spent_micros, spent_tokens)
         VALUES ('end_user', $1, 'daily', '2026-12-16', 1000, 50)",
    )
    .bind(eu_id)
    .execute(&pool)
    .await
    .unwrap();

    // budget_claims accepts 'end_user'.
    let gw = Uuid::new_v4();
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(gw)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO budget_claims
             (gateway_id, subject_kind, subject_id, period, period_start, claim_micros)
         VALUES ($1, 'end_user', $2, 'daily', '2026-12-16', 1000)",
    )
    .bind(gw)
    .bind(eu_id)
    .execute(&pool)
    .await
    .unwrap();

    // keys.trusted defaults to false.
    let trusted: bool = sqlx::query_scalar("SELECT trusted FROM keys WHERE id = $1")
        .bind(t.key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(!trusted);
}
