//! End users through the admin API (5b slice 3): a trusted key is issued
//! with `trusted`, and the org's end-user plan is a budget of scope
//! `end_user_plan`; each change writes one audit row.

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
async fn a_trusted_key_and_an_end_user_plan_are_made_and_audited_once_each(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let keys = format!("/admin/v1/memberships/{}/keys", tenant.membership);

    // Act
    let before = audit_rows(&pool).await;
    let trusted = call(
        &app,
        "POST",
        &keys,
        Some(json!({"label": "agent", "trusted": true})),
    )
    .await;
    let after_key = audit_rows(&pool).await;
    let plain = call(&app, "POST", &keys, Some(json!({"label": "laptop"}))).await;
    let plan = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{}/budgets", tenant.org),
        Some(json!({"scope": "end_user_plan", "period": "daily", "limit_usd": "2"})),
    )
    .await;
    let after_plan = audit_rows(&pool).await;

    // Assert
    assert_eq!(trusted.status, StatusCode::CREATED, "{trusted:?}");
    assert_eq!(trusted.body["key"]["trusted"], true);
    assert_eq!(plain.body["key"]["trusted"], false, "untrusted by default");
    assert_eq!(after_key, before + 1);
    assert_eq!(plan.status, StatusCode::CREATED, "{plan:?}");
    assert_eq!(plan.body["scope"], "end_user_plan");
    assert!(plan.body["end_user_id"].is_null());
    assert_eq!(after_plan, after_key + 2, "the second key and the plan");
}

#[sqlx::test]
async fn an_end_user_plan_aimed_at_a_team_is_a_400(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let before = audit_rows(&pool).await;

    // Act
    let refused = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{}/budgets", tenant.org),
        Some(json!({
            "scope": "end_user_plan",
            "team_id": tenant.team,
            "period": "daily",
            "limit_usd": "2",
        })),
    )
    .await;

    // Assert
    assert_eq!(refused.status, StatusCode::BAD_REQUEST, "{refused:?}");
    assert_eq!(audit_rows(&pool).await, before);
}
