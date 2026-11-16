//! History tables accept new rows only. Spend counters can't be removed.

use sqlx::PgPool;

use crate::schema::fixtures::*;

/// Puts one row in every history table.
async fn one_row_each(pool: &PgPool) {
    let t = tenant(pool, "acme").await;
    budget(pool, t.org, "org", None, None)
        .await
        .expect("budget");
    ledger_entry(pool, t, &request_id(), "reserve")
        .await
        .expect("ledger");
    let inserts = [
        "INSERT INTO policies (org_id, on_budget_exhausted, effective_from, created_by)
         VALUES ($1, 'block', now(), 'test')",
        "INSERT INTO price_overrides (org_id, version, effective_from, discount_ppm, created_by)
         VALUES ($1, 1, now(), 100000, 'test')",
        "INSERT INTO admin_audit (actor, action, entity_kind, entity_id, after)
         VALUES ('test', 'org.create', 'org', $1, '{}')",
    ];
    for sql in inserts {
        sqlx::query(sql).bind(t.org).execute(pool).await.expect(sql);
    }
}

const HISTORY: [(&str, &str); 5] = [
    ("ledger_entries", "amount_micros = 0"),
    ("admin_audit", "actor = 'someone-else'"),
    ("budgets", "limit_micros = 1"),
    ("policies", "on_budget_exhausted = 'alert'"),
    ("price_overrides", "discount_ppm = 0"),
];

#[sqlx::test]
async fn history_rows_cannot_be_updated(pool: PgPool) {
    // Arrange
    one_row_each(&pool).await;

    for (table, change) in HISTORY {
        // Act
        let result = exec(&pool, &format!("UPDATE {table} SET {change}")).await;

        // Assert
        assert_eq!(sqlstate(result), FORBIDDEN, "{table}");
    }
}

#[sqlx::test]
async fn history_rows_cannot_be_deleted_or_truncated(pool: PgPool) {
    // Arrange
    one_row_each(&pool).await;

    for (table, _) in HISTORY {
        // Act
        let deleted = exec(&pool, &format!("DELETE FROM {table}")).await;
        // CASCADE, or Postgres refuses a referenced table before any trigger runs.
        let truncated = exec(&pool, &format!("TRUNCATE {table} CASCADE")).await;

        // Assert
        assert_eq!(sqlstate(deleted), FORBIDDEN, "DELETE {table}");
        assert_eq!(sqlstate(truncated), FORBIDDEN, "TRUNCATE {table}");
    }
}

#[sqlx::test]
async fn spend_counters_cannot_be_deleted_or_truncated(pool: PgPool) {
    // Arrange: removing a counter would reset what was spent.
    exec(
        &pool,
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start, spent_micros)
         VALUES ('org', gen_random_uuid(), 'daily', '2026-11-05', 100)",
    )
    .await
    .expect("insert");

    // Act
    let deleted = exec(&pool, "DELETE FROM spend_counters").await;
    let truncated = exec(&pool, "TRUNCATE spend_counters").await;

    // Assert
    assert_eq!(sqlstate(deleted), FORBIDDEN);
    assert_eq!(sqlstate(truncated), FORBIDDEN);
}

#[sqlx::test]
async fn the_refusal_names_the_operation_and_the_table(pool: PgPool) {
    // Arrange
    one_row_each(&pool).await;

    for (table, _) in HISTORY {
        // Act
        let error = exec(&pool, &format!("DELETE FROM {table}"))
            .await
            .expect_err("must fail");

        // Assert
        let message = error.as_database_error().expect("database error").message();
        assert_eq!(message, format!("garmr: DELETE is not allowed on {table}"));
    }
}

#[sqlx::test]
async fn audit_documents_never_hold_a_key_hash(pool: PgPool) {
    // Arrange: wherever the field sits, and whatever its case.
    let documents = [
        r#"{"key_sha256": "ab12"}"#,
        r#"{"key": {"label": "laptop", "Key_SHA256": "ab12"}}"#,
        r#"{"keys": [{"hash": "ab12"}]}"#,
        // A scalar before the field once made the check give up silently.
        r#"{"a": 1, "b": {"key_sha256": "ab12"}}"#,
        r#"{"a": [1, {"key_sha256": "ab12"}]}"#,
        r#"[1, {"hash": "ab12"}]"#,
        r#"{"label": "laptop", "status": "active", "expires_at": null, "hash": "ab12"}"#,
    ];

    for document in documents {
        for column in ["before", "after"] {
            // Act
            let result = sqlx::query(audited(&format!(
                "INSERT INTO admin_audit (actor, action, entity_kind, entity_id, {column})
                 VALUES ('test', 'key.create', 'key', gen_random_uuid(), $1::jsonb)"
            )))
            .bind(document)
            .execute(&pool)
            .await;

            // Assert
            assert_violates(
                result,
                CHECK,
                "admin_audit_no_key_hashes",
                &format!("{column}: {document}"),
            );
        }
    }
}

#[sqlx::test]
async fn audit_documents_without_a_hash_are_accepted(pool: PgPool) {
    // Arrange: an ordinary key audit document, nested and with scalars.
    let document = r#"{"id": "k1", "label": "laptop", "status": "revoked",
                       "membership": {"team": "payments", "developer": "alice"},
                       "tags": [1, "x", {"note": "rotated"}]}"#;

    // Act
    let result = sqlx::query(
        "INSERT INTO admin_audit (actor, action, entity_kind, entity_id, before, after)
         VALUES ('test', 'key.revoke', 'key', gen_random_uuid(), $1::jsonb, $1::jsonb)",
    )
    .bind(document)
    .execute(&pool)
    .await;

    // Assert
    assert!(result.is_ok(), "{result:?}");
}

#[sqlx::test]
async fn audit_rows_are_bounded_and_well_formed(pool: PgPool) {
    // Arrange
    let large = format!(r#"{{"name": "{}"}}"#, "x".repeat(20_000));
    let insert = |values: &str| {
        format!(
            "INSERT INTO admin_audit (actor, action, entity_kind, entity_id, request_id, after)
             VALUES ({values})"
        )
    };
    let id = "gen_random_uuid()";
    let cases = [
        (
            "control character in actor",
            insert(&format!(
                "E'admin\\n', 'org.create', 'org', {id}, NULL, NULL"
            )),
            "admin_audit_actor_display",
        ),
        (
            "action with spaces",
            insert(&format!("'test', 'org create', 'org', {id}, NULL, NULL")),
            "admin_audit_action_format",
        ),
        (
            "entity kind in capitals",
            insert(&format!("'test', 'org.create', 'Org', {id}, NULL, NULL")),
            "admin_audit_entity_kind_format",
        ),
        (
            "request id with a newline",
            insert(&format!(
                "'test', 'org.create', 'org', {id}, E'req\\nx', NULL"
            )),
            "admin_audit_request_id_format",
        ),
        (
            "document over 16 KiB",
            insert(&format!(
                "'test', 'org.create', 'org', {id}, NULL, '{large}'::jsonb"
            )),
            "admin_audit_documents_size",
        ),
    ];

    for (case, sql, constraint) in cases {
        // Act
        let result = exec(&pool, &sql).await;

        // Assert
        assert_violates(result, CHECK, constraint, case);
    }
}
