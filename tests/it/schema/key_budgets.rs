//! Budgets per key (migration 0014): schema constraints on budgets,
//! spend_counters and budget_claims.

use sqlx::PgPool;
use uuid::Uuid;

use crate::schema::fixtures::*;

async fn key_budget(
    pool: &PgPool,
    org: Uuid,
    scope: &str,
    team: Option<Uuid>,
    membership: Option<Uuid>,
    key: Option<Uuid>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO budgets
             (org_id, scope, team_id, membership_id, key_id, period, limit_micros,
              enabled, effective_from, created_by)
         VALUES ($1, $2, $3, $4, $5, 'daily', 1000000, true, '2026-12-01T00:00:00Z', 'seed')",
    )
    .bind(org)
    .bind(scope)
    .bind(team)
    .bind(membership)
    .bind(key)
    .execute(pool)
    .await
    .map(|_| ())
}

#[sqlx::test]
async fn key_budget_accepts_a_valid_key_and_rejects_mismatched_targets(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let globex = tenant(&pool, "globex").await;

    // Act & Assert: valid key budget
    let ok = key_budget(
        &pool,
        t.org,
        "key",
        Some(t.team),
        Some(t.membership),
        Some(t.key),
    )
    .await;
    assert!(ok.is_ok(), "key budget: {ok:?}");

    // Duplicate effective_from on same key
    let dup = key_budget(
        &pool,
        t.org,
        "key",
        Some(t.team),
        Some(t.membership),
        Some(t.key),
    )
    .await;
    assert_violates(
        dup,
        UNIQUE,
        "budgets_one_version_per_start",
        "duplicate key",
    );

    // Key scope without key_id, or non-key scope with key_id
    let missing_key = key_budget(&pool, t.org, "key", Some(t.team), Some(t.membership), None).await;
    assert_violates(
        missing_key,
        CHECK,
        "budgets_target_matches_scope",
        "missing key",
    );

    let dev_with_key = key_budget(
        &pool,
        t.org,
        "developer",
        Some(t.team),
        Some(t.membership),
        Some(t.key),
    )
    .await;
    assert_violates(
        dev_with_key,
        CHECK,
        "budgets_target_matches_scope",
        "dev with key",
    );

    // Key belonging to another membership
    let wrong_key = key_budget(
        &pool,
        t.org,
        "key",
        Some(t.team),
        Some(t.membership),
        Some(globex.key),
    )
    .await;
    assert_violates(wrong_key, FOREIGN_KEY, "budgets_key_fk", "wrong key");
}

#[sqlx::test]
async fn spend_counters_and_budget_claims_accept_key_subject_kind(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act & Assert: spend_counters accepts 'key', rejects unknown
    let ok_sc = sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
         VALUES ('key', $1, 'daily', '2026-12-01')",
    )
    .bind(t.key)
    .execute(&pool)
    .await
    .map(|_| ());
    assert!(ok_sc.is_ok(), "spend_counters key: {ok_sc:?}");

    let bad_sc = sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
         VALUES ('bogus', $1, 'daily', '2026-12-01')",
    )
    .bind(t.key)
    .execute(&pool)
    .await
    .map(|_| ());
    assert_violates(bad_sc, CHECK, "spend_counters_subject_kind_known", "bogus");

    // budget_claims accepts 'key', rejects unknown
    let gw = Uuid::new_v4();
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id, live_for_ms) VALUES ($1, 5000)")
        .bind(gw)
        .execute(&pool)
        .await
        .unwrap();
    let ok_bc = sqlx::query(
        "INSERT INTO budget_claims
             (gateway_id, subject_kind, subject_id, period, period_start, claim_micros)
         VALUES ($1, 'key', $2, 'daily', '2026-12-01', 1000)",
    )
    .bind(gw)
    .bind(t.key)
    .execute(&pool)
    .await
    .map(|_| ());
    assert!(ok_bc.is_ok(), "budget_claims key: {ok_bc:?}");

    let bad_bc = sqlx::query(
        "INSERT INTO budget_claims
             (gateway_id, subject_kind, subject_id, period, period_start, claim_micros)
         VALUES ($1, 'bogus', $2, 'daily', '2026-12-01', 1000)",
    )
    .bind(gw)
    .bind(t.key)
    .execute(&pool)
    .await
    .map(|_| ());
    assert_violates(bad_bc, CHECK, "budget_claims_subject_kind_known", "bogus");
}
