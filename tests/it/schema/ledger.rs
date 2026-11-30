//! The spend ledger and the counters budgets are checked against.

use sqlx::PgPool;

use crate::schema::fixtures::*;

const SETTLE_MATCHES_RESERVE: &str = "ledger_entries_settle_matches_reserve";

#[sqlx::test]
async fn a_request_gets_one_reserve_and_one_settle_entry(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let id = request_id();
    ledger_entry(&pool, t, &id, "reserve")
        .await
        .expect("reserve");
    ledger_entry(&pool, t, &id, "settle").await.expect("settle");

    for kind in ["reserve", "settle"] {
        // Act
        let result = ledger_entry(&pool, t, &id, kind).await;

        // Assert
        assert_violates(result, UNIQUE, "ledger_entries_pkey", kind);
    }
}

#[sqlx::test]
async fn a_replayed_settle_can_be_ignored(pool: PgPool) {
    // Arrange: the writer relies on this to apply each settle once.
    let t = tenant(&pool, "acme").await;
    let id = request_id();
    ledger_entry(&pool, t, &id, "reserve")
        .await
        .expect("reserve");
    let settle = "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                              membership_id, key_id, amount_micros, tokens,
                                              outcome)
                  VALUES ($1, 'settle', '2026-11-05T10:00:00Z', $2, $3, $4, $5, 9000, 800,
                          'completed')
                  ON CONFLICT (request_id, kind) DO NOTHING";
    let run = || {
        sqlx::query(settle)
            .bind(&id)
            .bind(t.org)
            .bind(t.team)
            .bind(t.membership)
            .bind(t.key)
            .execute(&pool)
    };
    let first = run().await.expect("first settle");

    // Act
    let replay = run().await.expect("replay");

    // Assert
    assert_eq!(first.rows_affected(), 1);
    assert_eq!(replay.rows_affected(), 0);
}

#[sqlx::test]
async fn a_ledger_entry_must_name_a_consistent_org_team_membership_and_key(pool: PgPool) {
    // Arrange
    let acme = tenant(&pool, "acme").await;
    let globex = tenant(&pool, "globex").await;
    let search = team(&pool, acme.org, "search").await;
    let cases = [
        (
            "key of another membership",
            Tenant {
                key: globex.key,
                ..acme
            },
            "ledger_entries_key_fk",
        ),
        (
            "team of another membership",
            Tenant {
                team: search,
                ..acme
            },
            "ledger_entries_membership_fk",
        ),
        (
            "org of another membership",
            Tenant {
                org: globex.org,
                ..acme
            },
            "ledger_entries_membership_fk",
        ),
    ];

    for (case, entry, constraint) in cases {
        // Act
        let result = ledger_entry(&pool, entry, &request_id(), "reserve").await;

        // Assert
        assert_violates(result, FOREIGN_KEY, constraint, case);
    }
}

#[sqlx::test]
async fn a_settle_needs_its_reserve(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = ledger_entry(&pool, t, &request_id(), "settle").await;

    // Assert
    assert_violates(result, FOREIGN_KEY, SETTLE_MATCHES_RESERVE, "orphan");
}

#[sqlx::test]
async fn a_settle_must_charge_whoever_its_reserve_charged(pool: PgPool) {
    // Arrange: each settle is a consistent row on its own; only the link to
    // the reserve can refuse it.
    let acme = tenant(&pool, "acme").await;
    let globex = tenant(&pool, "globex").await;
    let second_key = key(&pool, acme.membership, "ci", &random_hash())
        .await
        .expect("key");
    let id = request_id();
    ledger_entry(&pool, acme, &id, "reserve")
        .await
        .expect("reserve");
    let cases = [
        ("another org", globex),
        (
            "another key of the same developer",
            Tenant {
                key: second_key,
                ..acme
            },
        ),
    ];

    for (case, entry) in cases {
        // Act
        let result = ledger_entry(&pool, entry, &id, "settle").await;

        // Assert
        assert_violates(result, FOREIGN_KEY, SETTLE_MATCHES_RESERVE, case);
    }
}

#[sqlx::test]
async fn a_settle_must_keep_its_reserves_start_time(pool: PgPool) {
    // Arrange: the start time decides which periods are charged.
    let t = tenant(&pool, "acme").await;
    let id = request_id();
    ledger_entry(&pool, t, &id, "reserve")
        .await
        .expect("reserve");

    // Act
    let result = sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                     membership_id, key_id, amount_micros, tokens, outcome)
         VALUES ($1, 'settle', '2026-12-01T00:00:00Z', $2, $3, $4, $5, 0, 0, 'completed')",
    )
    .bind(&id)
    .bind(t.org)
    .bind(t.team)
    .bind(t.membership)
    .bind(t.key)
    .execute(&pool)
    .await;

    // Assert
    assert_violates(result, FOREIGN_KEY, SETTLE_MATCHES_RESERVE, "moved period");
}

#[sqlx::test]
async fn ledger_entries_reject_unsound_values(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let ids = format!("'{}', '{}', '{}', '{}'", t.org, t.team, t.membership, t.key);
    let id = request_id();
    // Columns: request_id, kind, started_at, amount, tokens, requested_model, flags.
    let row = |values: [&str; 7]| {
        let [request, kind, started, amount, tokens, model, flags] = values;
        format!(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                         membership_id, key_id, amount_micros, tokens,
                                         requested_model, flags)
             VALUES ('{request}', '{kind}', {started}, {ids}, {amount}, {tokens}, {model},
                     '{flags}')"
        )
    };
    let id = id.as_str();
    let cases = [
        (
            "negative amount",
            row([id, "reserve", "now()", "-1", "0", "NULL", "{}"]),
            "ledger_entries_amount_range",
        ),
        (
            "amount over $1 billion",
            row([
                id,
                "reserve",
                "now()",
                "1000000000000001",
                "0",
                "NULL",
                "{}",
            ]),
            "ledger_entries_amount_range",
        ),
        (
            "negative tokens",
            row([id, "reserve", "now()", "0", "-1", "NULL", "{}"]),
            "ledger_entries_tokens_range",
        ),
        (
            "unknown kind",
            row([id, "refund", "now()", "0", "0", "NULL", "{}"]),
            "ledger_entries_kind_known",
        ),
        (
            "foreign request id",
            row(["abc", "reserve", "now()", "0", "0", "NULL", "{}"]),
            "ledger_entries_request_id_format",
        ),
        (
            "infinite start",
            row([id, "reserve", "'infinity'", "0", "0", "NULL", "{}"]),
            "ledger_entries_times_finite",
        ),
        (
            "malformed model",
            row([id, "reserve", "now()", "0", "0", "'a b'", "{}"]),
            "ledger_entries_models_format",
        ),
        (
            "malformed flag",
            row([id, "reserve", "now()", "0", "0", "NULL", "{\"Over Limit\"}"]),
            "ledger_entries_flags_format",
        ),
        (
            "empty flag",
            row([id, "reserve", "now()", "0", "0", "NULL", "{\"\"}"]),
            "ledger_entries_flags_format",
        ),
        (
            "two flags in one",
            row([id, "reserve", "now()", "0", "0", "NULL", "{\"a,b\"}"]),
            "ledger_entries_flags_format",
        ),
        (
            "null flag",
            row([id, "reserve", "now()", "0", "0", "NULL", "{NULL}"]),
            "ledger_entries_flags_format",
        ),
    ];

    for (case, sql, constraint) in cases {
        // Act
        let result = exec(&pool, &sql).await;

        // Assert
        assert_violates(result, CHECK, constraint, case);
    }
}

#[sqlx::test]
async fn reserve_and_settle_entries_carry_only_their_own_fields(pool: PgPool) {
    // Arrange: usage and outcome are known only at settle.
    let t = tenant(&pool, "acme").await;
    let insert = |kind: &str, extra_column: &str, extra_value: &str| {
        format!(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                         membership_id, key_id, amount_micros, tokens
                                         {extra_column})
             VALUES ('{}', '{kind}', now(), '{}', '{}', '{}', '{}', 0, 0 {extra_value})",
            request_id(),
            t.org,
            t.team,
            t.membership,
            t.key
        )
    };
    let cases = [
        (
            "reserve with usage",
            insert("reserve", ", input_tokens", ", 5"),
        ),
        (
            "reserve with an outcome",
            insert("reserve", ", outcome", ", 'completed'"),
        ),
        (
            "reserve with a response model",
            insert("reserve", ", response_model", ", 'm'"),
        ),
    ];

    for (case, sql) in cases {
        // Act
        let result = exec(&pool, &sql).await;

        // Assert
        assert_violates(result, CHECK, "ledger_entries_fields_match_kind", case);
    }
}

#[sqlx::test]
async fn a_settle_records_how_the_request_ended(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let id = request_id();
    ledger_entry(&pool, t, &id, "reserve")
        .await
        .expect("reserve");

    // Act
    let result = sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                     membership_id, key_id, amount_micros, tokens)
         VALUES ($1, 'settle', $2::timestamptz, $3, $4, $5, $6, 0, 0)",
    )
    .bind(&id)
    .bind(STARTED_AT)
    .bind(t.org)
    .bind(t.team)
    .bind(t.membership)
    .bind(t.key)
    .execute(&pool)
    .await;

    // Assert
    assert_violates(
        result,
        CHECK,
        "ledger_entries_fields_match_kind",
        "no outcome",
    );
}

#[sqlx::test]
async fn a_ledger_entry_can_only_name_an_override_of_its_own_org(pool: PgPool) {
    // Arrange
    let acme = tenant(&pool, "acme").await;
    let globex = tenant(&pool, "globex").await;
    sqlx::query(
        "INSERT INTO price_overrides (org_id, version, effective_from, discount_ppm, created_by)
         VALUES ($1, 7, now(), 100000, 'test')",
    )
    .bind(globex.org)
    .execute(&pool)
    .await
    .expect("globex override");

    for version in [7_i64, 999] {
        // Act
        let result = sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                                         membership_id, key_id, amount_micros, tokens,
                                         override_version)
             VALUES ($1, 'reserve', now(), $2, $3, $4, $5, 0, 0, $6)",
        )
        .bind(request_id())
        .bind(acme.org)
        .bind(acme.team)
        .bind(acme.membership)
        .bind(acme.key)
        .bind(version)
        .execute(&pool)
        .await;

        // Assert
        assert_violates(
            result,
            FOREIGN_KEY,
            "ledger_entries_override_fk",
            &format!("version {version}"),
        );
    }
}

#[sqlx::test]
async fn ledger_entries_record_every_pricing_detail(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let id = request_id();
    sqlx::query(
        "INSERT INTO price_overrides (org_id, version, effective_from, discount_ppm, created_by)
         VALUES ($1, 3, now(), 100000, 'test')",
    )
    .bind(t.org)
    .execute(&pool)
    .await
    .expect("override");
    ledger_entry(&pool, t, &id, "reserve")
        .await
        .expect("reserve");

    // Act
    let result = sqlx::query(
        "INSERT INTO ledger_entries (
             request_id, kind, started_at, org_id, team_id, membership_id, key_id,
             amount_micros, tokens, requested_model, response_model, input_tokens,
             output_tokens, cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
             web_search_requests, web_fetch_requests, service_tier, inference_geo, speed,
             catalog_version, override_version, outcome, flags)
         VALUES ($1, 'settle', '2026-11-05T10:00:00Z', $2, $3, $4, $5, 123456, 3000,
                 'claude-opus-5-5', 'claude-opus-5-5-20261001', 1000, 1500, 100, 200, 200, 2, 1,
                 'standard', 'us', 'fast', '2026-11-05', 3, 'completed',
                 '{exceeded_reservation}')",
    )
    .bind(&id)
    .bind(t.org)
    .bind(t.team)
    .bind(t.membership)
    .bind(t.key)
    .execute(&pool)
    .await;

    // Assert
    assert_eq!(result.expect("insert").rows_affected(), 1);
}

#[sqlx::test]
async fn spend_counters_start_where_their_period_starts(pool: PgPool) {
    // Arrange: 2026-11-02 is a Monday.
    let cases = [
        ("daily", "2026-11-05", true),
        ("weekly", "2026-11-02", true),
        ("weekly", "2026-11-03", false),
        ("monthly", "2026-11-01", true),
        ("monthly", "2026-11-02", false),
        ("daily", "infinity", false),
        ("weekly", "infinity", false),
        ("monthly", "-infinity", false),
    ];

    for (period, start, valid) in cases {
        // Act
        let result = sqlx::query(
            "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
             VALUES ('team', gen_random_uuid(), $1, $2::date)",
        )
        .bind(period)
        .bind(start)
        .execute(&pool)
        .await;

        // Assert
        let case = format!("{period} {start}");
        if valid {
            assert!(result.is_ok(), "{case}: {result:?}");
        } else {
            assert_violates(result, CHECK, "spend_counters_period_start_aligned", &case);
        }
    }
}

#[sqlx::test]
async fn spend_counters_never_go_negative(pool: PgPool) {
    // Arrange
    exec(
        &pool,
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start,
                                     spent_micros, spent_tokens)
         VALUES ('org', gen_random_uuid(), 'daily', '2026-11-05', 100, 10)",
    )
    .await
    .expect("insert");
    let changes = [
        (
            "UPDATE spend_counters SET spent_micros = spent_micros - 101",
            "spend_counters_spent_micros_not_negative",
        ),
        (
            "UPDATE spend_counters SET spent_tokens = spent_tokens - 11",
            "spend_counters_spent_tokens_not_negative",
        ),
    ];

    for (sql, constraint) in changes {
        // Act
        let result = exec(&pool, sql).await;

        // Assert
        assert_violates(result, CHECK, constraint, sql);
    }
}

#[sqlx::test]
async fn spend_counters_take_charges_and_refunds(pool: PgPool) {
    // Arrange: a reserve upserts. A settle only ever adjusts a counter its
    // reserve created, so it updates: an upsert would check its proposed
    // (negative) insert row against `spent_micros >= 0` and fail.
    let reserve = "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start,
                                               spent_micros, spent_tokens)
                   VALUES ('membership', '00000000-0000-0000-0000-000000000001', 'monthly',
                           '2026-11-01', $1, $2)
                   ON CONFLICT (subject_kind, subject_id, period, period_start) DO UPDATE
                   SET spent_micros = spend_counters.spent_micros + EXCLUDED.spent_micros,
                       spent_tokens = spend_counters.spent_tokens + EXCLUDED.spent_tokens";
    for (micros, tokens) in [(5000_i64, 100_i64), (7000, 300)] {
        sqlx::query(reserve)
            .bind(micros)
            .bind(tokens)
            .execute(&pool)
            .await
            .expect("reserve");
    }

    // Act
    let after_refund: (i64, i64) = sqlx::query_as(
        "UPDATE spend_counters
         SET spent_micros = spent_micros + $1, spent_tokens = spent_tokens + $2
         WHERE subject_kind = 'membership'
           AND subject_id = '00000000-0000-0000-0000-000000000001'
           AND period = 'monthly' AND period_start = '2026-11-01'
         RETURNING spent_micros, spent_tokens",
    )
    .bind(-4000_i64)
    .bind(-150_i64)
    .fetch_one(&pool)
    .await
    .expect("settle below reservation");

    // Assert
    assert_eq!(after_refund, (8000, 250));
}

#[sqlx::test]
async fn spend_counters_keep_their_subject_and_period(pool: PgPool) {
    // Arrange: each change would also pass every CHECK, so only the trigger refuses.
    exec(
        &pool,
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start)
         VALUES ('org', gen_random_uuid(), 'daily', '2026-11-02')",
    )
    .await
    .expect("insert");
    let changes = [
        "UPDATE spend_counters SET subject_kind = 'team'",
        "UPDATE spend_counters SET subject_id = gen_random_uuid()",
        "UPDATE spend_counters SET period = 'weekly'",
        "UPDATE spend_counters SET period_start = '2026-11-09'",
    ];

    for sql in changes {
        // Act
        let result = exec(&pool, sql).await;

        // Assert
        assert_eq!(sqlstate(result), FORBIDDEN, "{sql}");
    }
}
