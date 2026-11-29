//! Gateway keys: created once, stored only as a hash, revoked for good.

use garmr::{
    admin::{self, AdminError, EntityKind, NameUpdate},
    identity::{KEY_PREFIX, hash_key},
};
use sqlx::PgPool;
use time::{Duration, OffsetDateTime};

use crate::admin::fixtures::*;

#[sqlx::test]
async fn a_new_key_is_returned_once_and_stored_only_as_its_hash(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;

    // Act
    let (key, secret) = admin::create_key(&mut conn, &ctx(), t.membership, "laptop")
        .await
        .expect("key");

    // Assert
    assert!(secret.key().starts_with(KEY_PREFIX));
    let stored: Vec<u8> = sqlx::query_scalar("SELECT key_sha256 FROM keys WHERE id = $1")
        .bind(key.id)
        .fetch_one(&mut *conn)
        .await
        .expect("stored");
    assert_eq!(stored, hash_key(secret.key()));
    assert_eq!(key.status, "active");
    assert_eq!(key.label, "laptop");
    assert!(!format!("{key:?} {secret:?}").contains(secret.key()));
}

#[sqlx::test]
async fn key_audit_rows_never_hold_the_key_or_its_hash(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let hash = hash_key("sk-garmr-imported");

    // Act
    let (created, secret) = admin::create_key(&mut conn, &ctx(), t.membership, "laptop")
        .await
        .expect("create");
    admin::import_key(&mut conn, &ctx(), t.membership, "ci", hash)
        .await
        .expect("import");
    admin::revoke_key(&mut conn, &ctx(), created.id)
        .await
        .expect("revoke");

    // Assert
    let rows = audit_rows(&mut conn).await;
    let key_rows: Vec<_> = rows.iter().filter(|row| row.entity_kind == "key").collect();
    assert_eq!(
        key_rows
            .iter()
            .map(|row| row.action.as_str())
            .collect::<Vec<_>>(),
        ["key.create", "key.import", "key.revoke"]
    );
    for row in key_rows {
        let text = format!("{:?} {:?}", row.before, row.after);
        assert!(!text.contains(secret.key()), "{text}");
        assert!(!text.contains(&hex::encode(hash)), "{text}");
        assert!(
            !text.contains(&hex::encode(hash_key(secret.key()))),
            "{text}"
        );
        for document in [&row.before, &row.after].into_iter().flatten() {
            assert!(
                field_names(document)
                    .iter()
                    .all(|name| !name.contains("sha") && !name.contains("hash")),
                "{document}"
            );
        }
    }
}

#[sqlx::test]
async fn an_imported_hash_already_in_use_is_refused(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme").await;
    let globex = tenant(&mut conn, "globex").await;
    let hash = hash_key("sk-garmr-shared");
    admin::import_key(&mut conn, &ctx(), acme.membership, "ci", hash)
        .await
        .expect("first");

    // Act
    let result = admin::import_key(&mut conn, &ctx(), globex.membership, "ci", hash).await;

    // Assert
    assert!(
        matches!(&result, Err(AdminError::Conflict { constraint }) if constraint == "keys_sha256_unique"),
        "{result:?}"
    );
}

#[sqlx::test]
async fn no_key_is_issued_to_a_removed_membership_or_archived_developer(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let removed = tenant(&mut conn, "acme").await;
    admin::remove_membership(&mut conn, &ctx(), removed.membership)
        .await
        .expect("remove");
    let archived = tenant(&mut conn, "globex").await;
    admin::update_developer(
        &mut conn,
        &ctx(),
        archived.developer,
        admin::DeveloperUpdate {
            archived: Some(true),
            ..Default::default()
        },
    )
    .await
    .expect("archive");

    for (case, membership) in [
        ("removed membership", removed.membership),
        ("archived developer", archived.membership),
    ] {
        // Act
        let result = admin::create_key(&mut conn, &ctx(), membership, "laptop").await;

        // Assert
        assert!(
            matches!(result, Err(AdminError::Inactive(EntityKind::Membership))),
            "{case}: {result:?}"
        );
    }
    assert_eq!(count(&mut conn, "keys").await, 0);
}

#[sqlx::test]
async fn revoking_is_final_and_a_revoked_key_takes_no_new_expiry(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let (key, _) = admin::create_key(&mut conn, &ctx(), t.membership, "laptop")
        .await
        .expect("key");
    let revoked = admin::revoke_key(&mut conn, &ctx(), key.id)
        .await
        .expect("revoke");
    let before = audit_count(&mut conn).await;

    // Act
    let again = admin::revoke_key(&mut conn, &ctx(), key.id).await;
    let expiry = admin::set_key_expiry(
        &mut conn,
        &ctx(),
        key.id,
        Some(OffsetDateTime::now_utc() + Duration::days(1)),
    )
    .await;

    // Assert
    assert_eq!(revoked.status, "revoked");
    assert!(revoked.revoked_at.is_some());
    assert!(
        matches!(again, Err(AdminError::Inactive(EntityKind::Key))),
        "{again:?}"
    );
    assert!(
        matches!(expiry, Err(AdminError::Inactive(EntityKind::Key))),
        "{expiry:?}"
    );
    assert_eq!(audit_count(&mut conn).await, before);
}

#[sqlx::test]
async fn an_active_key_can_be_given_and_cleared_an_expiry(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let (key, _) = admin::create_key(&mut conn, &ctx(), t.membership, "laptop")
        .await
        .expect("key");
    let at = OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .expect("time")
        + Duration::days(30);

    // Act
    let set = admin::set_key_expiry(&mut conn, &ctx(), key.id, Some(at))
        .await
        .expect("set");
    let cleared = admin::set_key_expiry(&mut conn, &ctx(), key.id, None)
        .await
        .expect("clear");

    // Assert
    assert_eq!(set.expires_at, Some(at));
    assert_eq!(cleared.expires_at, None);
    let last = audit_rows(&mut conn).await.pop().expect("row");
    assert_eq!(last.action, "key.set_expiry");
    assert!(last.before.as_ref().expect("before")["expires_at"].is_string());
    assert!(last.after.as_ref().expect("after")["expires_at"].is_null());
}

#[sqlx::test]
async fn archiving_a_team_leaves_its_keys_alone(pool: PgPool) {
    // Arrange: the gateway checks the whole chain (Task 7), so keys stay
    // revocable on their own and come back if the team is restored.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let (key, _) = admin::create_key(&mut conn, &ctx(), t.membership, "laptop")
        .await
        .expect("key");

    // Act
    admin::update_team(
        &mut conn,
        &ctx(),
        t.team,
        NameUpdate {
            name: None,
            archived: Some(true),
        },
    )
    .await
    .expect("archive");

    // Assert
    let status: String = sqlx::query_scalar("SELECT status FROM keys WHERE id = $1")
        .bind(key.id)
        .fetch_one(&mut *conn)
        .await
        .expect("status");
    assert_eq!(status, "active");
}

#[sqlx::test]
async fn a_membership_holds_at_most_a_hundred_active_keys(pool: PgPool) {
    // Arrange: a cap keeps a removal's audit row (which lists revoked keys)
    // inside the audit size limit.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    for index in 0..admin::MAX_ACTIVE_KEYS_PER_MEMBERSHIP {
        admin::import_key(
            &mut conn,
            &ctx(),
            t.membership,
            &format!("key-{index}"),
            hash_key(&format!("sk-garmr-{index}")),
        )
        .await
        .expect("key");
    }

    // Act
    let over = admin::create_key(&mut conn, &ctx(), t.membership, "one-too-many").await;
    let removed = admin::remove_membership(&mut conn, &ctx(), t.membership).await;

    // Assert
    assert!(matches!(over, Err(AdminError::TooManyKeys)), "{over:?}");
    assert!(removed.is_ok(), "{removed:?}");
}

#[sqlx::test]
async fn issuing_keys_and_setting_budgets_together_never_deadlocks(pool: PgPool) {
    // Arrange: version writes lock org then membership; key issuing must not
    // lock them in the opposite order.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let limit =
        admin::BudgetLimit::new(Some(garmr::money::Micros::new(1_000_000)), None).expect("limit");

    for round in 0..20 {
        // Act
        let (mut keys_conn, mut budget_conn) = (conn_of(&pool).await, conn_of(&pool).await);
        let (key_ctx, budget_ctx, label) = (ctx(), ctx(), format!("k{round}"));
        let key = admin::create_key(&mut keys_conn, &key_ctx, t.membership, &label);
        let budget = admin::create_budget(
            &mut budget_conn,
            &budget_ctx,
            admin::NewBudget {
                org_id: t.org,
                target: admin::BudgetTarget::Developer(t.membership),
                period: garmr::period::Period::Daily,
                limit,
                effective_from: None,
            },
        );
        let (key, budget) = tokio::join!(key, budget);

        // Assert
        assert!(key.is_ok(), "round {round}: {key:?}");
        assert!(budget.is_ok(), "round {round}: {budget:?}");
    }
}

async fn conn_of(pool: &PgPool) -> sqlx::pool::PoolConnection<sqlx::Postgres> {
    pool.acquire().await.expect("connection")
}

#[sqlx::test]
async fn a_uuid_shaped_label_is_refused_for_imports_too(pool: PgPool) {
    // Arrange: the seed imports keys this way.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let label = "0f8e2a1c-1111-4222-8333-444455556666";

    // Act
    let refused = admin::import_key(&mut conn, &ctx(), t.membership, label, hash_key("sk-x")).await;

    // Assert
    assert!(
        matches!(&refused, Err(AdminError::Invalid { constraint }) if constraint == "keys_label_not_uuid"),
        "{refused:?}"
    );
    let rows = audit_rows(&mut conn).await;
    assert!(rows.iter().all(|row| row.entity_kind != "key"));
}
