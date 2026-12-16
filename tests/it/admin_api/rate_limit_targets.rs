//! A key rate limit's target (5b slice 1): a key under an archived team or
//! member is inactive, as for a key budget.

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use crate::admin_api::fixtures::{admin, call, tenant};

async fn audit_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM admin_audit")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn a_key_rate_limit_under_an_archived_team_or_member_is_refused_as_inactive(pool: PgPool) {
    // Arrange: archiving a team or member removes no membership and
    // revokes no key.
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let created = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", tenant.membership),
        Some(json!({"label": "ci"})),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    let key = created.body["key"]["id"].as_str().unwrap().to_owned();
    let member: String =
        sqlx::query_scalar("SELECT developer_id::text FROM memberships WHERE id = $1::uuid")
            .bind(&tenant.membership)
            .fetch_one(&pool)
            .await
            .unwrap();
    let limit = json!({"scope": "key", "key_id": key, "requests_per_minute": 10});
    let path = format!("/admin/v1/orgs/{}/rate-limits", tenant.org);

    for (archive, what) in [
        (format!("/admin/v1/teams/{}", tenant.team), "team"),
        (format!("/admin/v1/members/{member}"), "member"),
    ] {
        let archived = call(&app, "PATCH", &archive, Some(json!({"archived": true}))).await;
        assert!(archived.status.is_success(), "{what}: {archived:?}");
        let before = audit_rows(&pool).await;

        // Act
        let refused = call(&app, "POST", &path, Some(limit.clone())).await;

        // Assert
        assert_eq!(refused.status, StatusCode::CONFLICT, "{what}: {refused:?}");
        assert_eq!(refused.kind(), "inactive", "{what}");
        assert_eq!(audit_rows(&pool).await, before, "{what}");

        let restored = call(&app, "PATCH", &archive, Some(json!({"archived": false}))).await;
        assert!(restored.status.is_success(), "{what}: {restored:?}");
    }

    // And with both restored, the same limit is accepted.
    let accepted = call(&app, "POST", &path, Some(limit)).await;
    assert_eq!(accepted.status, StatusCode::CREATED, "{accepted:?}");
}
