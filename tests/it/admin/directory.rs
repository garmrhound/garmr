//! Orgs, teams, developers and memberships.

use garmr::admin::{self, AdminError, EntityKind, NameUpdate, NewDeveloper};
use sqlx::{Acquire, PgPool};

use crate::admin::fixtures::*;

#[sqlx::test]
async fn creating_an_org_writes_one_audit_row_with_the_new_org(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;

    // Act
    let org = admin::create_org(&mut conn, &ctx(), "acme", "Acme")
        .await
        .expect("create");

    // Assert
    let rows = audit_rows(&mut conn).await;
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(
        (
            row.actor.as_str(),
            row.action.as_str(),
            row.entity_kind.as_str()
        ),
        ("test-admin", "org.create", "org")
    );
    assert_eq!(row.entity_id, org.id);
    assert_eq!(row.before, None);
    let after = row.after.as_ref().expect("after");
    assert_eq!(after["slug"], "acme");
    assert_eq!(after["name"], "Acme");
    assert_eq!(after["id"], org.id.to_string());
}

#[sqlx::test]
async fn renaming_an_org_records_before_and_after(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let org = admin::create_org(&mut conn, &ctx(), "acme", "Acme")
        .await
        .expect("create");

    // Act
    let renamed = admin::update_org(
        &mut conn,
        &ctx(),
        org.id,
        NameUpdate {
            name: Some("Acme Corp".into()),
            archived: None,
        },
    )
    .await
    .expect("update");

    // Assert
    assert_eq!(renamed.name, "Acme Corp");
    let rows = audit_rows(&mut conn).await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].action, "org.update");
    assert_eq!(rows[1].before.as_ref().expect("before")["name"], "Acme");
    assert_eq!(rows[1].after.as_ref().expect("after")["name"], "Acme Corp");
}

#[sqlx::test]
async fn archiving_and_restoring_set_and_clear_the_archive_time(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let archive = NameUpdate {
        name: None,
        archived: Some(true),
    };
    let restore = NameUpdate {
        name: None,
        archived: Some(false),
    };

    // Act
    let archived = admin::update_team(&mut conn, &ctx(), t.team, archive)
        .await
        .expect("archive");
    let restored = admin::update_team(&mut conn, &ctx(), t.team, restore)
        .await
        .expect("restore");

    // Assert
    assert!(archived.archived_at.is_some());
    assert_eq!(restored.archived_at, None);
}

#[sqlx::test]
async fn a_failed_change_writes_no_audit_row(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    admin::create_org(&mut conn, &ctx(), "acme", "Acme")
        .await
        .expect("first");
    let before = audit_count(&mut conn).await;

    // Act
    let result = admin::create_org(&mut conn, &ctx(), "acme", "Acme again").await;

    // Assert
    assert!(
        matches!(&result, Err(AdminError::Conflict { constraint }) if constraint == "orgs_slug_unique"),
        "{result:?}"
    );
    assert_eq!(audit_count(&mut conn).await, before);
    assert_eq!(count(&mut conn, "orgs").await, 1);
}

#[sqlx::test]
async fn a_value_the_schema_refuses_names_the_rule(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;

    // Act
    let result = admin::create_org(&mut conn, &ctx(), "Not A Slug", "Acme").await;

    // Assert
    assert!(
        matches!(&result, Err(AdminError::Invalid { constraint }) if constraint == "garmr_slug_format"),
        "{result:?}"
    );
    assert_eq!(audit_count(&mut conn).await, 0);
}

#[sqlx::test]
async fn changing_a_missing_entity_reports_not_found(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let missing = uuid::Uuid::new_v4();
    let rename = || NameUpdate {
        name: Some("x".into()),
        archived: None,
    };

    // Act
    let org = admin::update_org(&mut conn, &ctx(), missing, rename()).await;
    let team = admin::create_team(&mut conn, &ctx(), missing, "payments", "Payments").await;

    // Assert
    assert!(
        matches!(org, Err(AdminError::NotFound(EntityKind::Org))),
        "{org:?}"
    );
    assert!(
        matches!(team, Err(AdminError::NotFound(EntityKind::Org))),
        "{team:?}"
    );
}

#[sqlx::test]
async fn nothing_new_goes_under_an_archived_parent(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let bob = admin::create_developer(
        &mut conn,
        &ctx(),
        t.org,
        NewDeveloper {
            slug: "bob".into(),
            display_name: "Bob".into(),
            email: Some("bob@example.com".into()),
        },
    )
    .await
    .expect("bob");
    let archive = || NameUpdate {
        name: None,
        archived: Some(true),
    };
    admin::update_team(&mut conn, &ctx(), t.team, archive())
        .await
        .expect("archive team");

    // Act
    let joined = admin::add_membership(&mut conn, &ctx(), t.team, bob.id).await;
    admin::update_org(&mut conn, &ctx(), t.org, archive())
        .await
        .expect("archive org");
    let team = admin::create_team(&mut conn, &ctx(), t.org, "search", "Search").await;

    // Assert
    assert!(
        matches!(joined, Err(AdminError::Inactive(EntityKind::Team))),
        "{joined:?}"
    );
    assert!(
        matches!(team, Err(AdminError::Inactive(EntityKind::Org))),
        "{team:?}"
    );
}

#[sqlx::test]
async fn a_membership_cannot_cross_orgs(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme").await;
    let globex = tenant(&mut conn, "globex").await;
    let before = audit_count(&mut conn).await;

    // Act
    let result = admin::add_membership(&mut conn, &ctx(), acme.team, globex.developer).await;

    // Assert
    assert!(
        matches!(&result, Err(AdminError::BadReference { constraint }) if constraint == "memberships_developer_fk"),
        "{result:?}"
    );
    assert_eq!(audit_count(&mut conn).await, before);
}

#[sqlx::test]
async fn removing_a_membership_revokes_its_keys_in_one_audited_change(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let (laptop, _) = admin::create_key(&mut conn, &ctx(), t.membership, "laptop")
        .await
        .expect("key");
    let before = audit_count(&mut conn).await;

    // Act
    let removed = admin::remove_membership(&mut conn, &ctx(), t.membership)
        .await
        .expect("remove");

    // Assert
    assert!(removed.removed_at.is_some());
    let status: String = sqlx::query_scalar("SELECT status FROM keys WHERE id = $1")
        .bind(laptop.id)
        .fetch_one(&mut *conn)
        .await
        .expect("status");
    assert_eq!(status, "revoked");
    let rows = audit_rows(&mut conn).await;
    assert_eq!(rows.len() as i64, before + 1);
    let last = rows.last().expect("row");
    assert_eq!(last.action, "membership.remove");
    let after = last.after.as_ref().expect("after");
    assert_eq!(after["revoked_key_ids"][0], laptop.id.to_string());
}

#[sqlx::test]
async fn removing_a_membership_twice_is_refused(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    admin::remove_membership(&mut conn, &ctx(), t.membership)
        .await
        .expect("remove");

    // Act
    let again = admin::remove_membership(&mut conn, &ctx(), t.membership).await;

    // Assert
    assert!(
        matches!(again, Err(AdminError::Inactive(EntityKind::Membership))),
        "{again:?}"
    );
}

#[sqlx::test]
async fn changes_inside_a_rolled_back_transaction_leave_nothing(pool: PgPool) {
    // Arrange: the seed and the admin API may group changes in one transaction.
    let mut conn = conn(&pool).await;
    let mut tx = conn.begin().await.expect("begin");
    admin::create_org(&mut tx, &ctx(), "acme", "Acme")
        .await
        .expect("org");

    // Act
    tx.rollback().await.expect("rollback");

    // Assert
    assert_eq!(count(&mut conn, "orgs").await, 0);
    assert_eq!(audit_count(&mut conn).await, 0);
}

#[sqlx::test]
async fn a_failed_change_inside_a_transaction_leaves_earlier_changes_intact(pool: PgPool) {
    // Arrange: each change is its own savepoint inside the caller's transaction.
    let mut conn = conn(&pool).await;
    let mut tx = conn.begin().await.expect("begin");
    admin::create_org(&mut tx, &ctx(), "acme", "Acme")
        .await
        .expect("org");

    // Act
    let duplicate = admin::create_org(&mut tx, &ctx(), "acme", "Acme").await;
    let next = admin::create_org(&mut tx, &ctx(), "globex", "Globex").await;
    tx.commit().await.expect("commit");

    // Assert
    assert!(duplicate.is_err());
    assert!(next.is_ok(), "{next:?}");
    assert_eq!(count(&mut conn, "orgs").await, 2);
    assert_eq!(audit_count(&mut conn).await, 2);
}

#[sqlx::test]
async fn re_adding_a_removed_developer_restores_the_same_membership(pool: PgPool) {
    // Arrange: the old keys stay revoked, and the membership (with its
    // spend history) comes back, so leaving and rejoining resets nothing.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let (key, _) = admin::create_key(&mut conn, &ctx(), t.membership, "laptop")
        .await
        .expect("key");
    admin::remove_membership(&mut conn, &ctx(), t.membership)
        .await
        .expect("remove");

    // Act
    let restored = admin::add_membership(&mut conn, &ctx(), t.team, t.developer)
        .await
        .expect("restore");

    // Assert
    assert_eq!(restored.id, t.membership);
    assert_eq!(restored.removed_at, None);
    let status: String = sqlx::query_scalar("SELECT status FROM keys WHERE id = $1")
        .bind(key.id)
        .fetch_one(&mut *conn)
        .await
        .expect("status");
    assert_eq!(status, "revoked");
    let last = audit_rows(&mut conn).await.pop().expect("row");
    assert_eq!(last.action, "membership.restore");
    assert!(last.before.as_ref().expect("before")["removed_at"].is_string());
}

#[sqlx::test]
async fn adding_a_current_member_again_is_a_conflict(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;

    // Act
    let result = admin::add_membership(&mut conn, &ctx(), t.team, t.developer).await;

    // Assert
    assert!(
        matches!(&result, Err(AdminError::Conflict { constraint }) if constraint == "memberships_once_per_team"),
        "{result:?}"
    );
}

#[sqlx::test]
async fn a_nul_character_is_bad_input_not_a_database_failure(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;

    // Act
    let result = admin::create_org(&mut conn, &ctx(), "acme", "Ac\0me").await;

    // Assert
    assert!(
        matches!(&result, Err(AdminError::Invalid { constraint }) if constraint == "malformed_value"),
        "{result:?}"
    );
}

#[sqlx::test]
async fn nothing_is_restored_under_an_archived_org(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let archive = || NameUpdate {
        name: None,
        archived: Some(true),
    };
    admin::update_team(&mut conn, &ctx(), t.team, archive())
        .await
        .expect("archive team");
    admin::update_org(&mut conn, &ctx(), t.org, archive())
        .await
        .expect("archive org");

    // Act
    let team = admin::update_team(
        &mut conn,
        &ctx(),
        t.team,
        NameUpdate {
            name: None,
            archived: Some(false),
        },
    )
    .await;
    let developer = admin::update_developer(
        &mut conn,
        &ctx(),
        t.developer,
        admin::DeveloperUpdate {
            archived: Some(false),
            ..Default::default()
        },
    )
    .await;

    // Assert
    assert!(
        matches!(team, Err(AdminError::Inactive(EntityKind::Org))),
        "{team:?}"
    );
    assert!(
        matches!(developer, Err(AdminError::Inactive(EntityKind::Org))),
        "even a developer that was never archived: {developer:?}"
    );
}

#[sqlx::test]
async fn an_empty_update_is_refused_and_a_no_op_writes_no_audit_row(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let archive = || NameUpdate {
        name: None,
        archived: Some(true),
    };
    admin::update_team(&mut conn, &ctx(), t.team, archive())
        .await
        .expect("archive");
    let before = audit_count(&mut conn).await;

    // Act
    let empty = admin::update_org(&mut conn, &ctx(), t.org, NameUpdate::default()).await;
    let again = admin::update_team(&mut conn, &ctx(), t.team, archive()).await;

    // Assert
    assert!(matches!(empty, Err(AdminError::NoChange)), "{empty:?}");
    assert!(again.is_ok(), "{again:?}");
    assert_eq!(audit_count(&mut conn).await, before);
}

#[sqlx::test]
async fn a_failed_change_just_before_commit_keeps_the_earlier_changes(pool: PgPool) {
    // Arrange: the failed savepoint's rollback must reach the server before
    // the caller's COMMIT, or Postgres would roll everything back.
    let mut conn = conn(&pool).await;
    let mut tx = conn.begin().await.expect("begin");
    admin::create_org(&mut tx, &ctx(), "acme", "Acme")
        .await
        .expect("org");
    let duplicate = admin::create_org(&mut tx, &ctx(), "acme", "Acme").await;

    // Act
    tx.commit().await.expect("commit");

    // Assert
    assert!(
        matches!(&duplicate, Err(AdminError::Conflict { constraint }) if constraint == "orgs_slug_unique"),
        "{duplicate:?}"
    );
    assert_eq!(count(&mut conn, "orgs").await, 1);
    assert_eq!(audit_count(&mut conn).await, 1);
}

#[sqlx::test]
async fn a_change_whose_audit_row_fails_is_rolled_back(pool: PgPool) {
    // Arrange: an admin caller the audit log refuses.
    let mut conn = conn(&pool).await;
    let bad_caller = admin::ChangeContext::new("admin\nlevel=error", None);

    // Act
    let result = admin::create_org(&mut conn, &bad_caller, "acme", "Acme").await;

    // Assert
    assert!(
        matches!(&result, Err(AdminError::Invalid { constraint }) if constraint == "admin_audit_actor_display"),
        "{result:?}"
    );
    assert_eq!(count(&mut conn, "orgs").await, 0);
}
