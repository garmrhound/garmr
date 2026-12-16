//! Key budgets through the admin API (5b slice 2): create, list and disable
//! a `key` budget, each change one audit row, and a key of another org or
//! one no longer active refused.

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::admin_api::fixtures::{Reply, Tenant, admin, call, tenant};

async fn audit_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM admin_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn last_action(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT action FROM admin_audit ORDER BY id DESC LIMIT 1")
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A key on the tenant's membership, made through the API.
async fn key_of(app: &Router, tenant: &Tenant, label: &str) -> String {
    let created = call(
        app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", tenant.membership),
        Some(json!({"label": label})),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    created.body["key"]["id"].as_str().unwrap().to_owned()
}

async fn key_budget(app: &Router, org: &str, key: &str) -> Reply {
    call(
        app,
        "POST",
        &format!("/admin/v1/orgs/{org}/budgets"),
        Some(json!({"scope": "key", "key_id": key, "period": "daily", "limit_usd": "2"})),
    )
    .await
}

/// A second org with its own team, member, membership and key.
async fn other_org_key(app: &Router) -> String {
    let id = |reply: Reply| {
        assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
        reply.id()
    };
    let org = id(call(
        app,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "globex", "name": "Globex"})),
    )
    .await);
    let team = id(call(
        app,
        "POST",
        &format!("/admin/v1/orgs/{org}/teams"),
        Some(json!({"slug": "ops", "name": "Ops"})),
    )
    .await);
    let member = id(call(
        app,
        "POST",
        &format!("/admin/v1/orgs/{org}/members"),
        Some(json!({"slug": "hank", "display_name": "Hank"})),
    )
    .await);
    let membership = id(call(
        app,
        "POST",
        &format!("/admin/v1/teams/{team}/memberships"),
        Some(json!({"member_id": member})),
    )
    .await);
    key_of(
        app,
        &Tenant {
            org,
            team,
            membership,
        },
        "globex-ci",
    )
    .await
}

#[sqlx::test]
async fn a_key_budget_is_created_listed_and_disabled_each_change_audited_once(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let key = key_of(&app, &tenant, "ci").await;
    let orgs = format!("/admin/v1/orgs/{}", tenant.org);

    // Act: create
    let before = audit_rows(&pool).await;
    let created = key_budget(&app, &tenant.org, &key).await;

    // Assert
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    assert_eq!(created.body["scope"], "key");
    assert_eq!(created.body["key_id"], key.as_str());
    assert_eq!(created.body["membership_id"], tenant.membership.as_str());
    assert_eq!(audit_rows(&pool).await, before + 1);
    assert_eq!(last_action(&pool).await, "budget.create");

    // Act: list
    let listed = call(&app, "GET", &format!("{orgs}/budgets"), None).await;

    // Assert
    assert_eq!(listed.status, StatusCode::OK, "{listed:?}");
    let rows: Vec<&Value> = listed.body["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["scope"] == "key")
        .collect();
    assert_eq!(rows.len(), 1, "{listed:?}");
    assert_eq!(rows[0]["key_id"], key.as_str());

    // Act: disable
    let before = audit_rows(&pool).await;
    let disabled = call(
        &app,
        "POST",
        &format!("{orgs}/budgets/disable"),
        Some(json!({"scope": "key", "key_id": key, "period": "daily"})),
    )
    .await;

    // Assert
    assert!(disabled.status.is_success(), "{disabled:?}");
    assert_eq!(disabled.body["scope"], "key");
    assert_eq!(disabled.body["key_id"], key.as_str());
    assert_eq!(audit_rows(&pool).await, before + 1);
    assert_eq!(last_action(&pool).await, "budget.disable");
}

#[sqlx::test]
async fn a_key_budget_for_another_orgs_key_is_not_found_and_writes_nothing(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let foreign = other_org_key(&app).await;
    let before = audit_rows(&pool).await;

    // Act
    let refused = key_budget(&app, &tenant.org, &foreign).await;

    // Assert
    assert_eq!(refused.status, StatusCode::NOT_FOUND, "{refused:?}");
    assert_eq!(refused.kind(), "not_found");
    assert_eq!(audit_rows(&pool).await, before);
}

#[sqlx::test]
async fn a_key_budget_for_a_revoked_key_is_refused_as_inactive(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let key = key_of(&app, &tenant, "ci").await;
    let revoked = call(&app, "POST", &format!("/admin/v1/keys/{key}/revoke"), None).await;
    assert!(revoked.status.is_success(), "{revoked:?}");
    let before = audit_rows(&pool).await;

    // Act
    let refused = key_budget(&app, &tenant.org, &key).await;

    // Assert
    assert_eq!(refused.status, StatusCode::CONFLICT, "{refused:?}");
    assert_eq!(refused.kind(), "inactive");
    assert_eq!(audit_rows(&pool).await, before);
}

#[sqlx::test]
async fn a_key_budget_under_an_archived_team_or_member_is_refused_as_inactive(pool: PgPool) {
    // Arrange: one tenant's team archived, the other's member archived;
    // neither removes the membership or revokes the key.
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let key = key_of(&app, &tenant, "ci").await;
    let member: String =
        sqlx::query_scalar("SELECT developer_id::text FROM memberships WHERE id = $1::uuid")
            .bind(&tenant.membership)
            .fetch_one(&pool)
            .await
            .unwrap();

    for (path, what) in [
        (format!("/admin/v1/teams/{}", tenant.team), "team"),
        (format!("/admin/v1/members/{member}"), "member"),
    ] {
        let archived = call(&app, "PATCH", &path, Some(json!({"archived": true}))).await;
        assert!(archived.status.is_success(), "{what}: {archived:?}");
        let before = audit_rows(&pool).await;

        // Act
        let refused = key_budget(&app, &tenant.org, &key).await;

        // Assert
        assert_eq!(refused.status, StatusCode::CONFLICT, "{what}: {refused:?}");
        assert_eq!(refused.kind(), "inactive", "{what}");
        assert_eq!(audit_rows(&pool).await, before, "{what}");

        let restored = call(&app, "PATCH", &path, Some(json!({"archived": false}))).await;
        assert!(restored.status.is_success(), "{what}: {restored:?}");
    }
}
