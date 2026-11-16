//! Admin service keys: the credentials for the admin API (milestone 2b).

use sqlx::{PgPool, postgres::PgQueryResult};

use crate::schema::fixtures::*;

/// Inserts an active admin key called `name` with `hash`, created by the bootstrap admin.
async fn insert_key(pool: &PgPool, name: &str, hash: &[u8]) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(
        "INSERT INTO admin_keys (name, key_sha256, created_by) VALUES ($1, $2, 'bootstrap-admin')",
    )
    .bind(name)
    .bind(hash)
    .execute(pool)
    .await
}

#[sqlx::test]
async fn admin_key_hash_must_be_32_bytes(pool: PgPool) {
    // Arrange
    let short = vec![0_u8; 31];

    // Act
    let result = insert_key(&pool, "ci", &short).await;

    // Assert
    assert_violates(result, CHECK, "admin_keys_sha256_length", "31 bytes");
}

#[sqlx::test]
async fn admin_key_hash_is_unique(pool: PgPool) {
    // Arrange
    let hash = random_hash();
    insert_key(&pool, "ci", &hash).await.expect("first key");

    // Act
    let result = insert_key(&pool, "laptop", &hash).await;

    // Assert
    assert_violates(result, UNIQUE, "admin_keys_sha256_unique", "same hash");
}

#[sqlx::test]
async fn admin_key_name_is_unique(pool: PgPool) {
    // Arrange
    insert_key(&pool, "ci", &random_hash())
        .await
        .expect("first key");

    // Act
    let result = insert_key(&pool, "ci", &random_hash()).await;

    // Assert
    assert_violates(result, UNIQUE, "admin_keys_name_unique", "same name");
}

#[sqlx::test]
async fn admin_key_name_must_be_display_text(pool: PgPool) {
    // Arrange: leading whitespace is not display text.
    // Act
    let result = insert_key(&pool, " ci", &random_hash()).await;

    // Assert
    assert_violates(result, CHECK, "garmr_name_display", "leading space");
}

#[sqlx::test]
async fn admin_key_status_is_active_or_revoked(pool: PgPool) {
    // Arrange
    insert_key(&pool, "ci", &random_hash()).await.expect("key");

    // Act
    let result = exec(&pool, "UPDATE admin_keys SET status = 'suspended'").await;

    // Assert
    assert_violates(result, CHECK, "admin_keys_status_known", "suspended");
}

#[sqlx::test]
async fn admin_key_revoked_time_matches_status(pool: PgPool) {
    // Arrange
    insert_key(&pool, "ci", &random_hash()).await.expect("key");

    // Act: revoked without a time, then a time without revoking.
    let revoked_without_time = exec(&pool, "UPDATE admin_keys SET status = 'revoked'").await;
    let time_without_revoke = exec(&pool, "UPDATE admin_keys SET revoked_at = now()").await;

    // Assert
    assert_violates(
        revoked_without_time,
        CHECK,
        "admin_keys_revoked_at_matches_status",
        "revoked, no time",
    );
    assert_violates(
        time_without_revoke,
        CHECK,
        "admin_keys_revoked_at_matches_status",
        "time, still active",
    );
}

#[sqlx::test]
async fn admin_key_expiry_must_follow_creation(pool: PgPool) {
    // Arrange
    let result = sqlx::query(
        "INSERT INTO admin_keys (name, key_sha256, created_by, expires_at)
         VALUES ('ci', $1, 'bootstrap-admin', now() - interval '1 day')",
    )
    .bind(random_hash())
    .execute(&pool)
    .await;

    // Act + Assert
    assert_violates(
        result,
        CHECK,
        "admin_keys_expiry_after_creation",
        "expired before it was made",
    );
}

#[sqlx::test]
async fn revoked_admin_key_stays_revoked(pool: PgPool) {
    // Arrange
    insert_key(&pool, "ci", &random_hash()).await.expect("key");
    exec(
        &pool,
        "UPDATE admin_keys SET status = 'revoked', revoked_at = now()",
    )
    .await
    .expect("revoke");

    // Act
    let reactivated = exec(
        &pool,
        "UPDATE admin_keys SET status = 'active', revoked_at = NULL",
    )
    .await;

    // Assert
    assert_eq!(sqlstate(reactivated), FORBIDDEN);
}

#[sqlx::test]
async fn admin_key_name_and_hash_cannot_change(pool: PgPool) {
    // Arrange
    insert_key(&pool, "ci", &random_hash()).await.expect("key");

    // Act
    let renamed = exec(&pool, "UPDATE admin_keys SET name = 'renamed'").await;
    let rehashed = exec(
        &pool,
        "UPDATE admin_keys SET key_sha256 = decode(repeat('ab', 32), 'hex')",
    )
    .await;

    // Assert
    assert_eq!(sqlstate(renamed), FORBIDDEN, "name");
    assert_eq!(sqlstate(rehashed), FORBIDDEN, "hash");
}

#[sqlx::test]
async fn admin_key_name_is_a_short_plain_identifier(pool: PgPool) {
    // Arrange: the audit actor is `admin-key:<name>` (actors hold 200), and
    // a name must not pass for another key's or another actor's.
    let accepted = ["ci", "ci-pipeline.v2_x", &"k".repeat(100)];
    let refused = [
        ("upper case", "CI"),
        ("a space", "ci bot"),
        ("a Cyrillic look-alike", "c\u{456}-bot"),
        ("a leading hyphen", "-ci"),
        ("an actor's punctuation", "admin-key:ci"),
        ("101 characters", &"k".repeat(101)),
    ];

    for name in accepted {
        // Act + Assert
        insert_key(&pool, name, &random_hash())
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
    for (case, name) in refused {
        // Act
        let result = insert_key(&pool, name, &random_hash()).await;

        // Assert
        assert_violates(result, CHECK, "admin_keys_name_format", case);
    }
}

#[sqlx::test]
async fn admin_key_expiry_is_set_once(pool: PgPool) {
    // Arrange: no API extends or clears it, so the schema doesn't either.
    insert_key(&pool, "ci", &random_hash()).await.expect("key");

    // Act
    let extended = exec(
        &pool,
        "UPDATE admin_keys SET expires_at = now() + interval '1 year'",
    )
    .await;

    // Assert
    assert_eq!(sqlstate(extended), FORBIDDEN);
}

#[sqlx::test]
async fn admin_keys_cannot_be_deleted_or_truncated(pool: PgPool) {
    // Arrange: a key is revoked, never removed, so the audit log can name it.
    insert_key(&pool, "ci", &random_hash()).await.expect("key");

    // Act
    let deleted = exec(&pool, "DELETE FROM admin_keys").await;
    let truncated = exec(&pool, "TRUNCATE admin_keys").await;

    // Assert
    assert_eq!(sqlstate(deleted), FORBIDDEN, "DELETE");
    assert_eq!(sqlstate(truncated), FORBIDDEN, "TRUNCATE");
}
