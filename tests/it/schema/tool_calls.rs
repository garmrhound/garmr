//! Migration 0011: unwinds migration 0010 by dropping the `tool_calls` measure
//! columns and constraints from `budgets`, `spend_counters`, `budget_claims`
//! and `ledger_entries`, and restoring `budgets_enabled_has_limit` and
//! `budget_claims_something_claimed` to their pre-0010 definitions.

use sqlx::PgPool;
use uuid::Uuid;

use crate::schema::fixtures::*;

#[sqlx::test]
async fn tool_calls_columns_are_dropped_from_all_four_tables(pool: PgPool) {
    // Arrange
    let dropped = [
        ("budgets", "limit_tool_calls"),
        ("spend_counters", "spent_tool_calls"),
        ("budget_claims", "claim_tool_calls"),
        ("ledger_entries", "tool_calls"),
    ];

    for (table, column) in dropped {
        // Act
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM information_schema.columns
                 WHERE table_schema = current_schema()
                   AND table_name = $1
                   AND column_name = $2
             )",
        )
        .bind(table)
        .bind(column)
        .fetch_one(&pool)
        .await
        .expect("query information_schema.columns");

        // Assert
        assert!(
            !present,
            "column {table}.{column} should have been dropped by migration 0011"
        );
    }
}

#[sqlx::test]
async fn migration_0010_constraints_are_dropped(pool: PgPool) {
    // Arrange
    let dropped = [
        ("budgets", "budgets_limit_tool_calls_range"),
        (
            "spend_counters",
            "spend_counters_spent_tool_calls_not_negative",
        ),
        ("budget_claims", "budget_claims_tool_calls_not_negative"),
        ("ledger_entries", "ledger_entries_tool_calls_range"),
    ];

    for (table, constraint) in dropped {
        // Act
        let present: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1
                 FROM pg_constraint c
                 JOIN pg_class r ON r.oid = c.conrelid
                 JOIN pg_namespace n ON n.oid = r.relnamespace
                 WHERE n.nspname = current_schema()
                   AND r.relname = $1
                   AND c.conname = $2
             )",
        )
        .bind(table)
        .bind(constraint)
        .fetch_one(&pool)
        .await
        .expect("query pg_constraint");

        // Assert
        assert!(
            !present,
            "constraint {constraint} on {table} should have been dropped by migration 0011"
        );
    }
}

#[sqlx::test]
async fn budgets_enabled_has_limit_is_restored_to_pre_0010_definition(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;

    // Act: inspect the constraint definition in pg_constraint.
    let definition: Option<String> = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(c.oid)
         FROM pg_constraint c
         JOIN pg_class r ON r.oid = c.conrelid
         JOIN pg_namespace n ON n.oid = r.relnamespace
         WHERE n.nspname = current_schema()
           AND r.relname = 'budgets'
           AND c.conname = 'budgets_enabled_has_limit'",
    )
    .fetch_optional(&pool)
    .await
    .expect("query budgets_enabled_has_limit");

    // Assert: the named constraint exists and references only the pre-0010 columns.
    let definition = definition.expect("budgets_enabled_has_limit must exist");
    assert!(
        !definition.contains("tool_calls"),
        "budgets_enabled_has_limit still references tool_calls: {definition}"
    );
    assert!(
        definition.contains("limit_micros") && definition.contains("limit_tokens"),
        "budgets_enabled_has_limit must check limit_micros and limit_tokens: {definition}"
    );

    // Act + Assert: an enabled budget with both limit_micros and limit_tokens NULL is refused.
    let both_null = sqlx::query(
        "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens,
                              enabled, effective_from, created_by)
         VALUES ($1, 'org', 'monthly', NULL, NULL, true, '2026-11-01T00:00:00Z', 'test')",
    )
    .bind(org)
    .execute(&pool)
    .await;
    assert_violates(
        both_null,
        CHECK,
        "budgets_enabled_has_limit",
        "enabled budget with limit_micros and limit_tokens NULL",
    );

    // A disabled budget with both NULL is accepted, as are enabled budgets with either limit.
    sqlx::query(
        "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens,
                              enabled, effective_from, created_by)
         VALUES ($1, 'org', 'monthly', NULL, NULL, false, '2026-11-02T00:00:00Z', 'test')",
    )
    .bind(org)
    .execute(&pool)
    .await
    .expect("disabled budget with no limits");

    sqlx::query(
        "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens,
                              enabled, effective_from, created_by)
         VALUES ($1, 'org', 'monthly', 100, NULL, true, '2026-11-03T00:00:00Z', 'test')",
    )
    .bind(org)
    .execute(&pool)
    .await
    .expect("enabled budget with limit_micros");

    sqlx::query(
        "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens,
                              enabled, effective_from, created_by)
         VALUES ($1, 'org', 'monthly', NULL, 100, true, '2026-11-04T00:00:00Z', 'test')",
    )
    .bind(org)
    .execute(&pool)
    .await
    .expect("enabled budget with limit_tokens");
}

#[sqlx::test]
async fn budget_claims_something_claimed_is_restored_to_pre_0010_definition(pool: PgPool) {
    // Arrange
    let gateway = Uuid::new_v4();
    let subject = Uuid::new_v4();
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(gateway)
        .execute(&pool)
        .await
        .expect("heartbeat");

    // Act: inspect the constraint definition in pg_constraint.
    let definition: Option<String> = sqlx::query_scalar(
        "SELECT pg_get_constraintdef(c.oid)
         FROM pg_constraint c
         JOIN pg_class r ON r.oid = c.conrelid
         JOIN pg_namespace n ON n.oid = r.relnamespace
         WHERE n.nspname = current_schema()
           AND r.relname = 'budget_claims'
           AND c.conname = 'budget_claims_something_claimed'",
    )
    .fetch_optional(&pool)
    .await
    .expect("query budget_claims_something_claimed");

    // Assert: the named constraint exists and references only the pre-0010 columns.
    let definition = definition.expect("budget_claims_something_claimed must exist");
    assert!(
        !definition.contains("tool_calls"),
        "budget_claims_something_claimed still references tool_calls: {definition}"
    );
    assert!(
        definition.contains("claim_micros") && definition.contains("claim_tokens"),
        "budget_claims_something_claimed must check claim_micros and claim_tokens: {definition}"
    );

    // Act + Assert: a claim with both claim_micros and claim_tokens NULL is refused.
    let both_null = sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period,
                                    period_start, claim_micros, claim_tokens)
         VALUES ($1, 'org', $2, 'daily', '2026-12-01', NULL, NULL)",
    )
    .bind(gateway)
    .bind(subject)
    .execute(&pool)
    .await;
    assert_violates(
        both_null,
        CHECK,
        "budget_claims_something_claimed",
        "claim with claim_micros and claim_tokens NULL",
    );

    // Claims with either claim_micros or claim_tokens set are accepted.
    sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period,
                                    period_start, claim_micros, claim_tokens)
         VALUES ($1, 'org', $2, 'daily', '2026-12-02', 100, NULL)",
    )
    .bind(gateway)
    .bind(subject)
    .execute(&pool)
    .await
    .expect("claim with claim_micros");

    sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period,
                                    period_start, claim_micros, claim_tokens)
         VALUES ($1, 'org', $2, 'daily', '2026-12-03', NULL, 100)",
    )
    .bind(gateway)
    .bind(subject)
    .execute(&pool)
    .await
    .expect("claim with claim_tokens");
}
