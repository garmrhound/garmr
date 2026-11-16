//! Orgs, teams, developers, memberships and keys.

use sqlx::PgPool;

use crate::schema::fixtures::*;

#[sqlx::test]
async fn membership_rejects_a_team_from_another_org(pool: PgPool) {
    // Arrange
    let acme = org(&pool, "acme").await;
    let globex = org(&pool, "globex").await;
    let globex_team = team(&pool, globex, "search").await;
    let alice = developer(&pool, acme, "alice").await;

    // Act
    let result = membership(&pool, acme, globex_team, alice).await;

    // Assert
    assert_violates(result, FOREIGN_KEY, "memberships_team_fk", "team");
}

#[sqlx::test]
async fn membership_rejects_a_developer_from_another_org(pool: PgPool) {
    // Arrange
    let acme = org(&pool, "acme").await;
    let globex = org(&pool, "globex").await;
    let acme_team = team(&pool, acme, "payments").await;
    let globex_dev = developer(&pool, globex, "bob").await;

    // Act
    let result = membership(&pool, acme, acme_team, globex_dev).await;

    // Assert
    assert_violates(result, FOREIGN_KEY, "memberships_developer_fk", "developer");
}

#[sqlx::test]
async fn a_developer_joins_a_team_once(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = membership(&pool, t.org, t.team, t.developer).await;

    // Assert
    assert_violates(result, UNIQUE, "memberships_once_per_team", "rejoin");
}

#[sqlx::test]
async fn a_developer_can_join_two_teams_in_the_same_org(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let search = team(&pool, t.org, "search").await;

    // Act
    let result = membership(&pool, t.org, search, t.developer).await;

    // Assert
    assert!(result.is_ok(), "{result:?}");
}

#[sqlx::test]
async fn key_requires_an_existing_membership(pool: PgPool) {
    // Arrange
    let missing = uuid::Uuid::new_v4();

    // Act
    let result = key(&pool, missing, "laptop", &random_hash()).await;

    // Assert
    assert_violates(result, FOREIGN_KEY, "keys_membership_fk", "missing");
}

#[sqlx::test]
async fn key_hashes_are_unique_across_orgs(pool: PgPool) {
    // Arrange
    let acme = tenant(&pool, "acme").await;
    let globex = tenant(&pool, "globex").await;
    let hash = random_hash();
    key(&pool, acme.membership, "ci", &hash)
        .await
        .expect("first key");

    // Act
    let result = key(&pool, globex.membership, "ci", &hash).await;

    // Assert
    assert_violates(result, UNIQUE, "keys_sha256_unique", "same hash");
}

#[sqlx::test]
async fn key_hash_must_be_a_sha256_digest(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    for length in [0, 31, 33] {
        // Act
        let result = key(&pool, t.membership, "ci", &vec![7; length]).await;

        // Assert
        assert_violates(
            result,
            CHECK,
            "keys_sha256_length",
            &format!("{length} bytes"),
        );
    }
}

#[sqlx::test]
async fn key_labels_are_unique_per_membership(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = key(&pool, t.membership, "laptop", &random_hash()).await;

    // Assert
    assert_violates(result, UNIQUE, "keys_label_unique", "same label");
}

#[sqlx::test]
async fn slugs_reject_malformed_and_uuid_shaped_text(pool: PgPool) {
    // Arrange
    let cases = [
        "Acme",
        "-acme",
        "acme-",
        "acme corp",
        "",
        "0b7e1d2c-3f4a-4b5c-8d6e-7f8091a2b3c4",
    ];

    for slug in cases {
        // Act
        let result = sqlx::query("INSERT INTO orgs (slug, name) VALUES ($1, 'Acme')")
            .bind(slug)
            .execute(&pool)
            .await;

        // Assert
        assert_violates(result, CHECK, "garmr_slug_format", slug);
    }
}

#[sqlx::test]
async fn names_reject_text_that_can_spoof_a_screen_or_a_log(pool: PgPool) {
    // Arrange
    let cases = [
        ("empty", String::new()),
        ("too long", "a".repeat(201)),
        ("leading space", " Acme".into()),
        ("trailing space", "Acme ".into()),
        ("newline", "Acme\nlevel=error".into()),
        ("escape", "Acme\u{1b}[31m".into()),
        ("C1 control", "Acme\u{85}".into()),
        ("bidi override", "\u{202e}nimda".into()),
        ("bidi isolate", "Acme\u{2066}".into()),
        ("zero-width space", "Ac\u{200b}me".into()),
        ("line separator", "Acme\u{2028}x".into()),
        ("byte order mark", "\u{feff}Acme".into()),
        ("only no-break spaces", "\u{a0}\u{a0}".into()),
        ("ideographic space only", "\u{3000}".into()),
        ("Hangul filler", "\u{3164}".into()),
        ("braille blank", "Ac\u{2800}me".into()),
        ("hidden tag text", "Acme\u{e0061}\u{e0064}".into()),
        ("variation selector", "Acme\u{fe0f}".into()),
        ("private use", "Acme\u{e000}".into()),
    ];

    for (case, name) in cases {
        // Act
        let result = sqlx::query("INSERT INTO orgs (slug, name) VALUES ('acme', $1)")
            .bind(&name)
            .execute(&pool)
            .await;

        // Assert
        assert_violates(result, CHECK, "garmr_name_display", case);
    }
}

#[sqlx::test]
async fn names_accept_ordinary_text_in_any_script(pool: PgPool) {
    // Arrange
    let names = [
        "Acme Corp",
        "Zürich Ops",
        "東京チーム",
        "Équipe d'été",
        "O'Brien & Co",
    ];

    for (index, name) in names.iter().enumerate() {
        // Act
        let result = sqlx::query("INSERT INTO orgs (slug, name) VALUES ($1, $2)")
            .bind(format!("org-{index}"))
            .bind(name)
            .execute(&pool)
            .await;

        // Assert
        assert!(result.is_ok(), "{name}: {result:?}");
    }
}

#[sqlx::test]
async fn developer_emails_must_look_like_an_address(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let cases = [
        "alice",
        "alice@",
        "@example.com",
        "a b@example.com",
        "alice@example.com\u{202e}",
    ];

    for email in cases {
        // Act
        let result = sqlx::query(
            "INSERT INTO developers (org_id, slug, display_name, email)
             VALUES ($1, 'alice', 'Alice', $2)",
        )
        .bind(org)
        .bind(email)
        .execute(&pool)
        .await;

        // Assert
        assert_violates(result, CHECK, "developers_email_format", email);
    }
}

#[sqlx::test]
async fn a_key_can_be_revoked_and_given_an_expiry(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = sqlx::query(
        "UPDATE keys SET status = 'revoked', revoked_at = now(),
                         expires_at = now() + interval '1 day'
         WHERE id = $1",
    )
    .bind(t.key)
    .execute(&pool)
    .await;

    // Assert
    assert_eq!(result.expect("update").rows_affected(), 1);
}

#[sqlx::test]
async fn a_revoked_key_needs_a_revocation_time(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = sqlx::query("UPDATE keys SET status = 'revoked' WHERE id = $1")
        .bind(t.key)
        .execute(&pool)
        .await;

    // Assert
    assert_violates(result, CHECK, "keys_revoked_at_matches_status", "no time");
}

#[sqlx::test]
async fn revoking_a_key_is_final(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    sqlx::query("UPDATE keys SET status = 'revoked', revoked_at = now() WHERE id = $1")
        .bind(t.key)
        .execute(&pool)
        .await
        .expect("revoke");
    let changes = [
        "UPDATE keys SET status = 'active', revoked_at = NULL WHERE id = $1",
        "UPDATE keys SET revoked_at = now() + interval '1 day' WHERE id = $1",
    ];

    for sql in changes {
        // Act
        let result = sqlx::query(sql).bind(t.key).execute(&pool).await;

        // Assert
        assert_eq!(sqlstate(result), FORBIDDEN, "{sql}");
    }
}

#[sqlx::test]
async fn a_key_keeps_its_hash_label_and_membership(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let search = team(&pool, t.org, "search").await;
    let other = membership(&pool, t.org, search, t.developer)
        .await
        .expect("second membership");
    let changes = [
        "UPDATE keys SET key_sha256 = decode(repeat('ab', 32), 'hex') WHERE id = $1",
        "UPDATE keys SET label = 'renamed' WHERE id = $1",
        "UPDATE keys SET created_at = now() - interval '1 year' WHERE id = $1",
        "UPDATE keys SET id = gen_random_uuid() WHERE id = $1",
    ];

    for sql in changes {
        // Act
        let result = sqlx::query(sql).bind(t.key).execute(&pool).await;

        // Assert
        assert_eq!(sqlstate(result), FORBIDDEN, "{sql}");
    }
    let moved = sqlx::query("UPDATE keys SET membership_id = $2 WHERE id = $1")
        .bind(t.key)
        .bind(other)
        .execute(&pool)
        .await;
    assert_eq!(sqlstate(moved), FORBIDDEN, "membership_id");
}

#[sqlx::test]
async fn a_membership_can_be_removed_but_not_moved(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    team(&pool, t.org, "search").await;
    developer(&pool, t.org, "bob").await;
    let frozen = [
        "UPDATE memberships SET team_id = (SELECT id FROM teams WHERE slug = 'search') WHERE id = $1",
        "UPDATE memberships SET developer_id = (SELECT id FROM developers WHERE slug = 'bob') WHERE id = $1",
        "UPDATE memberships SET org_id = gen_random_uuid() WHERE id = $1",
        "UPDATE memberships SET created_at = now() - interval '1 year' WHERE id = $1",
    ];

    // Act
    let removed = sqlx::query("UPDATE memberships SET removed_at = now() WHERE id = $1")
        .bind(t.membership)
        .execute(&pool)
        .await;

    // Assert
    assert_eq!(removed.expect("remove").rows_affected(), 1);
    for sql in frozen {
        let result = sqlx::query(sql).bind(t.membership).execute(&pool).await;
        assert_eq!(sqlstate(result), FORBIDDEN, "{sql}");
    }
}

#[sqlx::test]
async fn orgs_teams_and_developers_can_be_renamed_and_archived(pool: PgPool) {
    // Arrange: one row in each table.
    tenant(&pool, "acme").await;
    let changes = [
        "UPDATE orgs SET name = 'Acme Corp', archived_at = now()",
        "UPDATE teams SET name = 'Payments EU', archived_at = now()",
        "UPDATE developers SET display_name = 'Alice B', email = 'alice@example.com',
                               archived_at = now()",
    ];

    for sql in changes {
        // Act
        let result = exec(&pool, sql).await;

        // Assert
        assert_eq!(result.expect(sql).rows_affected(), 1, "{sql}");
    }
}

#[sqlx::test]
async fn orgs_teams_and_developers_keep_their_slug_org_and_creation_time(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    org(&pool, "globex").await;
    let globex = "(SELECT id FROM orgs WHERE slug = 'globex')";
    let changes = [
        "UPDATE orgs SET slug = 'acme-2' WHERE id = $1".to_string(),
        "UPDATE orgs SET created_at = now() - interval '1 year' WHERE id = $1".to_string(),
        "UPDATE teams SET slug = 'billing' WHERE org_id = $1".to_string(),
        format!("UPDATE teams SET org_id = {globex} WHERE org_id = $1"),
        "UPDATE teams SET created_at = now() - interval '1 year' WHERE org_id = $1".to_string(),
        "UPDATE developers SET slug = 'alice-2' WHERE org_id = $1".to_string(),
        format!("UPDATE developers SET org_id = {globex} WHERE org_id = $1"),
        "UPDATE developers SET created_at = now() - interval '1 year' WHERE org_id = $1"
            .to_string(),
    ];

    for sql in changes {
        // Act
        let result = sqlx::query(audited(&sql)).bind(t.org).execute(&pool).await;

        // Assert
        assert_eq!(sqlstate(result), FORBIDDEN, "{sql}");
    }
}

#[sqlx::test]
async fn control_rows_cannot_be_deleted_or_truncated(pool: PgPool) {
    // Arrange: the trigger fires before any foreign key check, so even rows
    // with dependants are refused by the rule itself.
    tenant(&pool, "acme").await;
    let tables = ["keys", "memberships", "developers", "teams", "orgs"];

    for table in tables {
        // Act
        let deleted = exec(&pool, &format!("DELETE FROM {table}")).await;
        let truncated = exec(&pool, &format!("TRUNCATE {table} CASCADE")).await;

        // Assert
        assert_eq!(sqlstate(deleted), FORBIDDEN, "DELETE {table}");
        assert_eq!(sqlstate(truncated), FORBIDDEN, "TRUNCATE {table}");
    }
}

#[sqlx::test]
async fn columns_with_custom_types_read_back_as_plain_values(pool: PgPool) {
    // Arrange: slugs, names, models and rates use domains over text and bigint.
    let t = tenant(&pool, "acme").await;
    sqlx::query(
        "INSERT INTO price_overrides (org_id, model, version, effective_from, input_micros,
             output_micros, cache_write_5m_micros, cache_write_1h_micros, cache_read_micros,
             created_by)
         VALUES ($1, 'claude-opus-5-5', 1, now(), 4000000, 20000000, 5000000, 8000000, 400000,
                 'seed')",
    )
    .bind(t.org)
    .execute(&pool)
    .await
    .expect("override");

    // Act
    let row: (String, String, String, i64, String) = sqlx::query_as(
        "SELECT o.slug, o.name, p.model, p.input_micros, p.created_by
         FROM orgs o JOIN price_overrides p ON p.org_id = o.id",
    )
    .fetch_one(&pool)
    .await
    .expect("select");

    // Assert
    assert_eq!(
        row,
        (
            "acme".into(),
            "acme".into(),
            "claude-opus-5-5".into(),
            4_000_000,
            "seed".into()
        )
    );
}
