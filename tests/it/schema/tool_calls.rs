//! Migration 0010: the `tool_calls` measure held as a column beside dollars
//! and tokens on `budgets`, `spend_counters`, `budget_claims` and
//! `ledger_entries` (milestone 17 slice 3; Dan's ruling in #134 at `485a79b`).

use std::time::Duration;

use sqlx::{PgPool, postgres::PgListener};
use uuid::Uuid;

use crate::schema::fixtures::*;

#[sqlx::test]
async fn tool_calls_columns_have_expected_types_nullability_and_defaults(pool: PgPool) {
    // Arrange
    let expected = [
        ("budgets", "limit_tool_calls", "bigint", "YES", None),
        (
            "spend_counters",
            "spent_tool_calls",
            "bigint",
            "NO",
            Some("0"),
        ),
        ("budget_claims", "claim_tool_calls", "bigint", "YES", None),
        ("ledger_entries", "tool_calls", "bigint", "NO", Some("0")),
    ];

    for (table, column, data_type, is_nullable, default) in expected {
        // Act
        let row: Option<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT data_type, is_nullable, column_default
             FROM information_schema.columns
             WHERE table_schema = current_schema()
               AND table_name = $1
               AND column_name = $2",
        )
        .bind(table)
        .bind(column)
        .fetch_optional(&pool)
        .await
        .expect("query information_schema");

        // Assert
        let (actual_type, actual_nullable, actual_default) =
            row.unwrap_or_else(|| panic!("missing column {table}.{column}"));
        assert_eq!(actual_type, data_type, "{table}.{column} type");
        assert_eq!(actual_nullable, is_nullable, "{table}.{column} nullability");
        assert_eq!(
            actual_default.as_deref(),
            default,
            "{table}.{column} default"
        );
    }
}

#[sqlx::test]
async fn a_tool_calls_only_enabled_budget_is_accepted_at_every_scope(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let cases = [
        ("org", None, None, 100_i64),
        ("team", Some(t.team), None, 0),
        ("team_default_developer", Some(t.team), None, 50),
        (
            "developer",
            Some(t.team),
            Some(t.membership),
            1_000_000_000_000_000,
        ),
    ];

    for (scope, team, membership, limit) in cases {
        // Act
        let result = sqlx::query(
            "INSERT INTO budgets (org_id, scope, team_id, membership_id, period,
                                  limit_micros, limit_tokens, limit_tool_calls,
                                  enabled, effective_from, created_by)
             VALUES ($1, $2, $3, $4, 'monthly', NULL, NULL, $5, true,
                     '2026-11-01T00:00:00Z', 'test')",
        )
        .bind(t.org)
        .bind(scope)
        .bind(team)
        .bind(membership)
        .bind(limit)
        .execute(&pool)
        .await;

        // Assert
        assert!(result.is_ok(), "{scope} limit={limit}: {result:?}");
    }
}

#[sqlx::test]
async fn budget_tool_calls_limits_respect_range_and_enabled_has_limit(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let insert = |limit_tool_calls: Option<i64>, enabled: bool, from: &'static str| {
        sqlx::query(
            "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens,
                                  limit_tool_calls, enabled, effective_from, created_by)
             VALUES ($1, 'org', 'monthly', NULL, NULL, $2, $3, $4::timestamptz, 'test')",
        )
        .bind(org)
        .bind(limit_tool_calls)
        .bind(enabled)
        .bind(from)
        .execute(&pool)
    };

    // Act + Assert: negative and above 10^15 are refused by the range check.
    assert_violates(
        insert(Some(-1), true, "2026-11-01T00:00:00Z").await,
        CHECK,
        "budgets_limit_tool_calls_range",
        "negative tool calls",
    );
    assert_violates(
        insert(Some(1_000_000_000_000_001), true, "2026-11-02T00:00:00Z").await,
        CHECK,
        "budgets_limit_tool_calls_range",
        "over 10^15 tool calls",
    );
    // An enabled budget with all three limits NULL is still refused.
    assert_violates(
        insert(None, true, "2026-11-03T00:00:00Z").await,
        CHECK,
        "budgets_enabled_has_limit",
        "enabled with all three limits NULL",
    );
    // A disabled budget with all three limits NULL is still allowed.
    insert(None, false, "2026-11-04T00:00:00Z")
        .await
        .expect("disabled budget with no limits");
}

#[sqlx::test]
async fn inserting_a_tool_calls_budget_notifies_garmr_control(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let mut listener = PgListener::connect_with(&pool).await.expect("listener");
    listener.listen("garmr_control").await.expect("listen");

    // Act
    sqlx::query(
        "INSERT INTO budgets (org_id, scope, period, limit_tool_calls, enabled,
                              effective_from, created_by)
         VALUES ($1, 'org', 'daily', 25, true, '2026-11-01T00:00:00Z', 'test')",
    )
    .bind(org)
    .execute(&pool)
    .await
    .expect("insert tool_calls budget");

    // Assert
    let notification = tokio::time::timeout(Duration::from_secs(5), listener.recv())
        .await
        .expect("notification within 5 s")
        .expect("listener");
    assert_eq!(notification.payload(), "budgets");
}

#[sqlx::test]
async fn spend_counters_default_tool_calls_to_zero_and_never_go_negative(pool: PgPool) {
    // Arrange: insert omitting `spent_tool_calls`, as an older replica does.
    let subject = Uuid::new_v4();
    let initial: i64 = sqlx::query_scalar(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
         VALUES ('org', $1, 'daily', '2026-11-05')
         RETURNING spent_tool_calls",
    )
    .bind(subject)
    .fetch_one(&pool)
    .await
    .expect("insert counter");
    assert_eq!(initial, 0);

    // Act: charge and partial refund succeed.
    let after_charge: i64 = sqlx::query_scalar(
        "UPDATE spend_counters
         SET spent_tool_calls = spent_tool_calls + 3
         WHERE subject_kind = 'org' AND subject_id = $1
           AND period = 'daily' AND period_start = '2026-11-05'
         RETURNING spent_tool_calls",
    )
    .bind(subject)
    .fetch_one(&pool)
    .await
    .expect("charge");
    assert_eq!(after_charge, 3);

    let after_refund: i64 = sqlx::query_scalar(
        "UPDATE spend_counters
         SET spent_tool_calls = spent_tool_calls - 2
         WHERE subject_kind = 'org' AND subject_id = $1
           AND period = 'daily' AND period_start = '2026-11-05'
         RETURNING spent_tool_calls",
    )
    .bind(subject)
    .fetch_one(&pool)
    .await
    .expect("refund");
    assert_eq!(after_refund, 1);

    // Assert: going below zero on UPDATE or INSERT is refused by the named CHECK.
    let underflow = sqlx::query(
        "UPDATE spend_counters
         SET spent_tool_calls = spent_tool_calls - 2
         WHERE subject_kind = 'org' AND subject_id = $1
           AND period = 'daily' AND period_start = '2026-11-05'",
    )
    .bind(subject)
    .execute(&pool)
    .await;
    assert_violates(
        underflow,
        CHECK,
        "spend_counters_spent_tool_calls_not_negative",
        "negative on update",
    );

    let negative_insert = sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start,
                                     spent_tool_calls)
         VALUES ('org', $1, 'daily', '2026-11-06', -1)",
    )
    .bind(subject)
    .execute(&pool)
    .await;
    assert_violates(
        negative_insert,
        CHECK,
        "spend_counters_spent_tool_calls_not_negative",
        "negative on insert",
    );
}

#[sqlx::test]
async fn budget_claims_accept_tool_calls_alone_and_reject_negative_or_empty(pool: PgPool) {
    // Arrange
    let gateway = Uuid::new_v4();
    let subject = Uuid::new_v4();
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id) VALUES ($1)")
        .bind(gateway)
        .execute(&pool)
        .await
        .expect("heartbeat");

    let insert =
        |day: &'static str, micros: Option<i64>, tokens: Option<i64>, tool_calls: Option<i64>| {
            sqlx::query(
                "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period,
                                        period_start, claim_micros, claim_tokens,
                                        claim_tool_calls)
             VALUES ($1, 'org', $2, 'daily', $3::date, $4, $5, $6)",
            )
            .bind(gateway)
            .bind(subject)
            .bind(day)
            .bind(micros)
            .bind(tokens)
            .bind(tool_calls)
            .execute(&pool)
        };

    // Act + Assert: tool_calls alone (including 0) satisfies something_claimed.
    insert("2026-12-01", None, None, Some(5))
        .await
        .expect("positive tool_calls claim");
    insert("2026-12-02", None, None, Some(0))
        .await
        .expect("zero tool_calls claim");

    // Older replica omitting claim_tool_calls leaves it NULL (unclaimed measure).
    let omitted: Option<i64> = sqlx::query_scalar(
        "INSERT INTO budget_claims (gateway_id, subject_kind, subject_id, period,
                                    period_start, claim_micros, claim_tokens)
         VALUES ($1, 'org', $2, 'daily', '2026-12-03', 100, NULL)
         RETURNING claim_tool_calls",
    )
    .bind(gateway)
    .bind(subject)
    .fetch_one(&pool)
    .await
    .expect("omitted claim_tool_calls");
    assert_eq!(omitted, None);

    // Negative claim_tool_calls is refused by its named CHECK.
    assert_violates(
        insert("2026-12-04", None, None, Some(-1)).await,
        CHECK,
        "budget_claims_tool_calls_not_negative",
        "negative claim_tool_calls",
    );

    // All three NULL is still refused by budget_claims_something_claimed.
    assert_violates(
        insert("2026-12-05", None, None, None).await,
        CHECK,
        "budget_claims_something_claimed",
        "all three measures NULL",
    );
}

#[sqlx::test]
async fn ledger_entries_record_tool_calls_on_reserve_and_settle_and_default_to_zero(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act + Assert: omitting tool_calls (model call / older replica) defaults to 0.
    let model_id = request_id();
    ledger_entry(&pool, t, &model_id, "reserve")
        .await
        .expect("model reserve");
    ledger_entry(&pool, t, &model_id, "settle")
        .await
        .expect("model settle");
    let model_counts: Vec<i64> = sqlx::query_scalar(
        "SELECT tool_calls FROM ledger_entries WHERE request_id = $1 ORDER BY kind",
    )
    .bind(&model_id)
    .fetch_all(&pool)
    .await
    .expect("select model tool_calls");
    assert_eq!(model_counts, vec![0, 0]);

    // A tool call reserves 1 and settles at 1 (complete / isError) or 0 (input_required / error).
    for settled in [1_i64, 0] {
        let id = request_id();
        sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                         membership_id, key_id, amount_micros, tokens,
                                         tool_calls)
             VALUES ($1, 'reserve', $2::timestamptz, $3, $4, $5, $6, 0, 0, 1)",
        )
        .bind(&id)
        .bind(STARTED_AT)
        .bind(t.org)
        .bind(t.team)
        .bind(t.membership)
        .bind(t.key)
        .execute(&pool)
        .await
        .expect("tool reserve");

        sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                         membership_id, key_id, amount_micros, tokens,
                                         tool_calls, outcome)
             VALUES ($1, 'settle', $2::timestamptz, $3, $4, $5, $6, 0, 0, $7, 'completed')",
        )
        .bind(&id)
        .bind(STARTED_AT)
        .bind(t.org)
        .bind(t.team)
        .bind(t.membership)
        .bind(t.key)
        .bind(settled)
        .execute(&pool)
        .await
        .expect("tool settle");

        let stored: (i64, i64) = (
            sqlx::query_scalar(
                "SELECT tool_calls FROM ledger_entries WHERE request_id = $1 AND kind = 'reserve'",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .expect("reserve count"),
            sqlx::query_scalar(
                "SELECT tool_calls FROM ledger_entries WHERE request_id = $1 AND kind = 'settle'",
            )
            .bind(&id)
            .fetch_one(&pool)
            .await
            .expect("settle count"),
        );
        assert_eq!(stored, (1, settled));
    }

    // Upper bound 10^15 is accepted.
    let max_id = request_id();
    sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                     membership_id, key_id, amount_micros, tokens, tool_calls)
         VALUES ($1, 'reserve', $2::timestamptz, $3, $4, $5, $6, 0, 0, 1000000000000000)",
    )
    .bind(&max_id)
    .bind(STARTED_AT)
    .bind(t.org)
    .bind(t.team)
    .bind(t.membership)
    .bind(t.key)
    .execute(&pool)
    .await
    .expect("upper bound reserve");

    // Out-of-range values on reserve and settle are refused by ledger_entries_tool_calls_range.
    for (case, value) in [
        ("negative reserve", -1_i64),
        ("over 10^15 reserve", 1_000_000_000_000_001),
    ] {
        let result = sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                         membership_id, key_id, amount_micros, tokens, tool_calls)
             VALUES ($1, 'reserve', $2::timestamptz, $3, $4, $5, $6, 0, 0, $7)",
        )
        .bind(request_id())
        .bind(STARTED_AT)
        .bind(t.org)
        .bind(t.team)
        .bind(t.membership)
        .bind(t.key)
        .bind(value)
        .execute(&pool)
        .await;
        assert_violates(result, CHECK, "ledger_entries_tool_calls_range", case);
    }

    let bad_settle_id = request_id();
    ledger_entry(&pool, t, &bad_settle_id, "reserve")
        .await
        .expect("reserve for bad settle");
    for (case, value) in [
        ("negative settle", -1_i64),
        ("over 10^15 settle", 1_000_000_000_000_001),
    ] {
        let result = sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                         membership_id, key_id, amount_micros, tokens,
                                         tool_calls, outcome)
             VALUES ($1, 'settle', $2::timestamptz, $3, $4, $5, $6, 0, 0, $7, 'completed')",
        )
        .bind(&bad_settle_id)
        .bind(STARTED_AT)
        .bind(t.org)
        .bind(t.team)
        .bind(t.membership)
        .bind(t.key)
        .bind(value)
        .execute(&pool)
        .await;
        assert_violates(result, CHECK, "ledger_entries_tool_calls_range", case);
    }
}
