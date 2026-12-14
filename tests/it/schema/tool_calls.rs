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

#[sqlx::test(migrations = false)]
async fn migration_0011_retires_tool_calls_only_budgets_without_resurrecting_earlier_versions(
    pool: PgPool,
) {
    // Arrange: build a 0010-era database by running migrations 0001..=0010, then
    // seed an earlier dollar-cap version superseded by a later tool_calls-only
    // version, another unrelated budget, and tool_calls-only + normal claims.
    let pre_0011_migrations: [&str; 10] = [
        include_str!("../../../migrations/0001_control_plane.sql"),
        include_str!("../../../migrations/0002_ledger.sql"),
        include_str!("../../../migrations/0003_providers_and_enforcement.sql"),
        include_str!("../../../migrations/0004_admin_keys.sql"),
        include_str!("../../../migrations/0005_gateway_heartbeats.sql"),
        include_str!("../../../migrations/0006_budget_claims.sql"),
        include_str!("../../../migrations/0007_request_decisions.sql"),
        include_str!("../../../migrations/0008_settle_by_answering_provider.sql"),
        include_str!("../../../migrations/0009_allowlist_grants.sql"),
        include_str!("../../../migrations/0010_tool_calls_measure.sql"),
    ];
    for migration in pre_0011_migrations {
        let mut tx = pool.begin().await.expect("begin migration tx");
        sqlx::raw_sql(migration)
            .execute(&mut *tx)
            .await
            .expect("apply pre-0011 migration");
        tx.commit().await.expect("commit migration tx");
    }

    let org_id = org(&pool, "acme").await;
    let gateway = Uuid::new_v4();
    let subject = Uuid::new_v4();
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(gateway)
        .execute(&pool)
        .await
        .expect("heartbeat");

    let earlier_dollar_budget_id: Uuid = sqlx::query_scalar(
        "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens,
                              limit_tool_calls, enabled, effective_from, created_by)
         VALUES ($1, 'org', 'monthly', 50000, NULL, NULL, true, '2026-10-01T00:00:00Z', 'test')
         RETURNING id",
    )
    .bind(org_id)
    .fetch_one(&pool)
    .await
    .expect("insert earlier dollar budget");

    let tool_calls_budget_id: Uuid = sqlx::query_scalar(
        "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens,
                              limit_tool_calls, enabled, effective_from, created_by)
         VALUES ($1, 'org', 'monthly', NULL, NULL, 500, true, '2026-11-01T00:00:00Z', 'test')
         RETURNING id",
    )
    .bind(org_id)
    .fetch_one(&pool)
    .await
    .expect("insert later tool_calls-only budget");

    let other_budget_id: Uuid = sqlx::query_scalar(
        "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens,
                              limit_tool_calls, enabled, effective_from, created_by)
         VALUES ($1, 'org', 'daily', 100000, NULL, NULL, true, '2026-11-02T00:00:00Z', 'test')
         RETURNING id",
    )
    .bind(org_id)
    .fetch_one(&pool)
    .await
    .expect("insert other daily dollar budget");

    sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period,
                                    period_start, claim_micros, claim_tokens, claim_tool_calls)
         VALUES ($1, 'org', $2, 'daily', '2026-12-01', NULL, NULL, 10)",
    )
    .bind(gateway)
    .bind(subject)
    .execute(&pool)
    .await
    .expect("insert tool_calls-only claim");

    sqlx::query(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period,
                                    period_start, claim_micros, claim_tokens, claim_tool_calls)
         VALUES ($1, 'org', $2, 'daily', '2026-12-02', 500, NULL, NULL)",
    )
    .bind(gateway)
    .bind(subject)
    .execute(&pool)
    .await
    .expect("insert normal micros claim");

    // Act: apply migration 0011 in one transaction, matching sqlx::migrate!.
    let mut tx = pool.begin().await.expect("begin 0011 tx");
    let migration_0011 = sqlx::raw_sql(include_str!(
        "../../../migrations/0011_drop_tool_calls_measure.sql"
    ))
    .execute(&mut *tx)
    .await;
    assert!(
        migration_0011.is_ok(),
        "migration 0011 must succeed on a 0010-era database with tool_calls-only rows: {migration_0011:?}"
    );
    tx.commit().await.expect("commit 0011 tx");

    // Assert: the later tool_calls-only version stays in place as enabled = false
    // and remains the latest version in force, so the earlier dollar cap does not
    // come back.
    let (latest_id, latest_enabled, latest_micros, latest_tokens): (
        Uuid,
        bool,
        Option<i64>,
        Option<i64>,
    ) = sqlx::query_as(
        "SELECT id, enabled, limit_micros, limit_tokens
         FROM budgets
         WHERE org_id = $1 AND scope = 'org' AND period = 'monthly'
         ORDER BY effective_from DESC
         LIMIT 1",
    )
    .bind(org_id)
    .fetch_one(&pool)
    .await
    .expect("query latest monthly org budget");
    assert_eq!(
        latest_id, tool_calls_budget_id,
        "retired tool_calls-only version must remain the latest version in force"
    );
    assert!(
        !latest_enabled,
        "tool_calls-only budget must be marked enabled = false by migration 0011"
    );
    assert_eq!(latest_micros, None);
    assert_eq!(latest_tokens, None);

    // Earlier and unrelated budgets remain untouched.
    let (earlier_enabled, earlier_limit): (bool, Option<i64>) =
        sqlx::query_as("SELECT enabled, limit_micros FROM budgets WHERE id = $1")
            .bind(earlier_dollar_budget_id)
            .fetch_one(&pool)
            .await
            .expect("earlier dollar budget row must remain untouched");
    assert!(earlier_enabled);
    assert_eq!(earlier_limit, Some(50_000));

    let (other_enabled, other_limit): (bool, Option<i64>) =
        sqlx::query_as("SELECT enabled, limit_micros FROM budgets WHERE id = $1")
            .bind(other_budget_id)
            .fetch_one(&pool)
            .await
            .expect("unrelated budget row must remain untouched");
    assert!(other_enabled);
    assert_eq!(other_limit, Some(100_000));

    // Transient tool_calls-only budget_claims row is gone; normal claim is untouched.
    let tool_calls_claim_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (
             SELECT 1 FROM budget_claims
             WHERE gateway_id = $1 AND subject_id = $2 AND period_start = '2026-12-01'
         )",
    )
    .bind(gateway)
    .bind(subject)
    .fetch_one(&pool)
    .await
    .expect("query tool_calls claim");
    assert!(
        !tool_calls_claim_exists,
        "tool_calls-only budget_claims row should have been deleted by migration 0011"
    );

    let normal_claim_micros: Option<i64> = sqlx::query_scalar(
        "SELECT claim_micros FROM budget_claims
         WHERE gateway_id = $1 AND subject_id = $2 AND period_start = '2026-12-02'",
    )
    .bind(gateway)
    .bind(subject)
    .fetch_one(&pool)
    .await
    .expect("normal budget_claims row must remain untouched");
    assert_eq!(normal_claim_micros, Some(500));

    // Assert: budgets_no_update is re-enabled and rejects subsequent updates with GR001.
    let update_attempt = sqlx::query("UPDATE budgets SET enabled = false WHERE id = $1")
        .bind(other_budget_id)
        .execute(&pool)
        .await;
    assert_eq!(
        sqlstate(update_attempt),
        FORBIDDEN,
        "budgets_no_update must reject subsequent UPDATE on budgets with GR001"
    );
}
