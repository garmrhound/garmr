//! Admin service keys: issued once, stored only as a hash, revoked for good,
//! and accepted only while active and unexpired.

use garmr::{
    admin::{self, ADMIN_KEY_PREFIX, AdminError, EntityKind},
    identity::{KEY_PREFIX, hash_key},
};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

use crate::admin::fixtures::*;

#[sqlx::test]
async fn a_new_admin_key_is_returned_once_and_stored_only_as_its_hash(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;

    // Act
    let (key, secret) = admin::create_admin_key(&mut conn, &ctx(), "ci", None)
        .await
        .expect("admin key");

    // Assert
    assert!(secret.key().starts_with(ADMIN_KEY_PREFIX));
    let stored: Vec<u8> = sqlx::query_scalar("SELECT key_sha256 FROM admin_keys WHERE id = $1")
        .bind(key.id)
        .fetch_one(&mut *conn)
        .await
        .expect("stored");
    assert_eq!(stored, hash_key(secret.key()));
    assert_eq!(key.name, "ci");
    assert_eq!(key.status, "active");
    assert_eq!(key.created_by, "test-admin");
    assert!(!format!("{key:?} {secret:?}").contains(secret.key()));
}

#[sqlx::test]
async fn admin_key_audit_rows_name_the_change_and_never_hold_the_key_or_its_hash(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;

    // Act
    let (key, secret) = admin::create_admin_key(&mut conn, &ctx(), "ci", None)
        .await
        .expect("create");
    admin::revoke_admin_key(&mut conn, &ctx(), key.id)
        .await
        .expect("revoke");

    // Assert
    let rows = audit_rows(&mut conn).await;
    let actions: Vec<_> = rows.iter().map(|row| row.action.as_str()).collect();
    assert_eq!(actions, ["admin_key.create", "admin_key.revoke"]);
    for row in &rows {
        assert_eq!(row.entity_kind, "admin_key");
        assert_eq!(row.entity_id, key.id);
        assert_eq!(row.actor, "test-admin");
        for document in [&row.before, &row.after].into_iter().flatten() {
            let fields = field_names(document);
            assert!(
                !fields
                    .iter()
                    .any(|field| field.contains("sha256") || field == "hash")
            );
            assert!(!document.to_string().contains(secret.key()));
        }
    }
}

#[sqlx::test]
async fn revoking_an_admin_key_is_final(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let (key, _) = admin::create_admin_key(&mut conn, &ctx(), "ci", None)
        .await
        .expect("create");
    let revoked = admin::revoke_admin_key(&mut conn, &ctx(), key.id)
        .await
        .expect("revoke");

    // Act
    let again = admin::revoke_admin_key(&mut conn, &ctx(), key.id).await;
    let unknown = admin::revoke_admin_key(&mut conn, &ctx(), uuid::Uuid::new_v4()).await;

    // Assert
    assert_eq!(revoked.status, "revoked");
    assert!(revoked.revoked_at.is_some());
    assert!(matches!(
        again,
        Err(AdminError::Inactive(EntityKind::AdminKey))
    ));
    assert!(matches!(
        unknown,
        Err(AdminError::NotFound(EntityKind::AdminKey))
    ));
}

#[sqlx::test]
async fn only_an_active_unexpired_admin_key_is_found(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let (active, active_secret) = admin::create_admin_key(&mut conn, &ctx(), "ci", None)
        .await
        .expect("active");
    let (revoked, revoked_secret) = admin::create_admin_key(&mut conn, &ctx(), "old", None)
        .await
        .expect("to revoke");
    admin::revoke_admin_key(&mut conn, &ctx(), revoked.id)
        .await
        .expect("revoke");
    let expired_secret = format!("{ADMIN_KEY_PREFIX}{}", "ab".repeat(32));
    sqlx::query(
        "INSERT INTO admin_keys (name, key_sha256, created_by, created_at, expires_at)
         VALUES ('expired', $1, 'test', now() - interval '2 days', now() - interval '1 day')",
    )
    .bind(hash_key(&expired_secret).as_slice())
    .execute(&mut *conn)
    .await
    .expect("expired");

    // Act
    let found = |presented: String| {
        let pool = pool.clone();
        async move {
            let mut conn = pool.acquire().await.expect("connection");
            admin::find_active_admin_key(&mut conn, &presented)
                .await
                .expect("lookup")
        }
    };

    // Assert
    assert_eq!(
        found(active_secret.key().to_owned()).await.map(|k| k.id),
        Some(active.id)
    );
    assert_eq!(
        found(revoked_secret.key().to_owned()).await,
        None,
        "revoked"
    );
    assert_eq!(found(expired_secret).await, None, "expired");
    let unknown = format!("{ADMIN_KEY_PREFIX}{}", "cd".repeat(32));
    assert_eq!(found(unknown).await, None, "unknown");
    let gateway_shaped = format!("{KEY_PREFIX}{}", "ab".repeat(32));
    assert_eq!(found(gateway_shaped).await, None, "a gateway key");
}

#[sqlx::test]
async fn an_admin_key_may_expire_but_not_in_the_past(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let tomorrow = OffsetDateTime::now_utc() + Duration::days(1);
    let yesterday = OffsetDateTime::now_utc() - Duration::days(1);

    // Act
    let expiring = admin::create_admin_key(&mut conn, &ctx(), "ci", Some(tomorrow)).await;
    let past = admin::create_admin_key(&mut conn, &ctx(), "late", Some(yesterday)).await;

    // Assert
    let (key, _) = expiring.expect("future expiry");
    assert!(key.expires_at.is_some());
    assert!(matches!(
        past,
        Err(AdminError::Invalid { constraint }) if constraint == "admin_keys_expiry_after_creation"
    ));
}

#[sqlx::test]
async fn admin_key_names_are_unique_short_and_plain(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    admin::create_admin_key(&mut conn, &ctx(), "ci", None)
        .await
        .expect("first");

    // Act
    let duplicate = admin::create_admin_key(&mut conn, &ctx(), "ci", None).await;
    let too_long = admin::create_admin_key(&mut conn, &ctx(), &"k".repeat(101), None).await;
    let look_alike = admin::create_admin_key(&mut conn, &ctx(), "c\u{456}", None).await;

    // Assert
    assert!(matches!(
        duplicate,
        Err(AdminError::Conflict { constraint }) if constraint == "admin_keys_name_unique"
    ));
    for refused in [too_long, look_alike] {
        assert!(matches!(
            refused,
            Err(AdminError::Invalid { constraint }) if constraint == "admin_keys_name_format"
        ));
    }
}

#[sqlx::test]
async fn a_token_not_shaped_exactly_like_an_admin_key_is_not_found(pool: PgPool) {
    // Arrange: an active key, and near misses of its secret.
    let mut conn = conn(&pool).await;
    let (_, secret) = admin::create_admin_key(&mut conn, &ctx(), "ci", None)
        .await
        .expect("key");
    let near_misses = [
        format!("{}x", secret.key()),
        secret.key()[..secret.key().len() - 1].to_owned(),
        secret.key().to_uppercase(),
        format!("{ADMIN_KEY_PREFIX}{}", "z".repeat(64)),
        ADMIN_KEY_PREFIX.to_owned(),
    ];

    for presented in near_misses {
        // Act
        let found = admin::find_active_admin_key(&mut conn, &presented)
            .await
            .expect("lookup");

        // Assert
        assert_eq!(found, None, "{presented}");
    }
}
