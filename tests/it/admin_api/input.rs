//! Bad input gets a 4xx with a fixed message that never quotes the request.

use axum::http::StatusCode;
use serde_json::json;
use sqlx::PgPool;

use crate::admin_api::fixtures::{TOKEN, admin, call, request, send, tenant};

#[sqlx::test]
async fn an_unknown_field_is_a_400_that_does_not_echo_it(pool: PgPool) {
    // Act
    let reply = call(
        &admin(&pool),
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": "Acme", "sneaky_field": "x"})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.kind(), "invalid_request");
    assert!(!reply.message().contains("sneaky"), "{}", reply.message());
}

#[sqlx::test]
async fn a_body_over_64_kib_is_refused(pool: PgPool) {
    // Arrange
    let name = "a".repeat(70 * 1024);

    // Act
    let reply = call(
        &admin(&pool),
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": name})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(reply.kind(), "request_too_large");
}

#[sqlx::test]
async fn a_body_that_is_not_json_is_a_400(pool: PgPool) {
    // Arrange
    let bearer = format!("Bearer {TOKEN}");
    let cases = [
        request(
            "POST",
            "/admin/v1/orgs",
            Some(&bearer),
            Some("{not json".into()),
        ),
        // No Content-Type.
        axum::http::Request::post("/admin/v1/orgs")
            .header("authorization", &bearer)
            .body(axum::body::Body::from(r#"{"slug":"acme","name":"Acme"}"#))
            .unwrap(),
    ];

    for sent in cases {
        // Act
        let reply = send(&admin(&pool), sent).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
        assert_eq!(reply.kind(), "invalid_request");
    }
}

#[sqlx::test]
async fn a_bad_slug_is_a_400_naming_the_rule(pool: PgPool) {
    // Act
    let reply = call(
        &admin(&pool),
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "Not A Slug!", "name": "Acme"})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{reply:?}");
    assert_eq!(reply.kind(), "invalid_request");
    assert!(
        reply.message().contains("garmr_slug_format"),
        "{}",
        reply.message()
    );
    assert!(
        !reply.message().contains("Not A Slug"),
        "{}",
        reply.message()
    );
}

#[sqlx::test]
async fn a_bad_dollar_amount_is_a_400_that_does_not_echo_it(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;

    // Act
    let reply = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{}/budgets", tenant.org),
        Some(json!({"scope": "org", "period": "monthly", "limit_usd": "12.5.0"})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.message(),
        "limit_usd: amount must be digits with an optional decimal point, such as 12.50"
    );
}

#[sqlx::test]
async fn a_budget_target_must_match_its_scope(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;

    // Act: an org budget naming a team.
    let reply = call(
        &app,
        "POST",
        &format!("/admin/v1/orgs/{}/budgets", tenant.org),
        Some(json!({"scope": "org", "team_id": tenant.team, "period": "daily", "limit_tokens": 5})),
    )
    .await;

    // Assert: the message names the scopes by their public names.
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.kind(), "invalid_request");
    assert_eq!(
        reply.message(),
        "scope org and end_user_plan take no ids; team and team_default_member take team_id; \
         member takes membership_id; key takes key_id; end_user takes end_user_id"
    );
}

#[sqlx::test]
async fn member_scopes_must_be_aimed_at_a_membership_or_a_team(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;
    let path = format!("/admin/v1/orgs/{}/budgets", tenant.org);

    for (scope, aimed_at) in [
        ("member", json!({"team_id": tenant.team})),
        ("member", json!({})),
        (
            "team_default_member",
            json!({"membership_id": tenant.membership}),
        ),
        ("team_default_member", json!({})),
    ] {
        // Act
        let mut body = json!({"scope": scope, "period": "daily", "limit_tokens": 5});
        body.as_object_mut()
            .unwrap()
            .extend(aimed_at.as_object().unwrap().clone());
        let reply = call(&app, "POST", &path, Some(body.clone())).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{body}: {reply:?}");
        assert_eq!(
            reply.message(),
            "scope org and end_user_plan take no ids; team and team_default_member take team_id; \
             member takes membership_id; key takes key_id; end_user takes end_user_id",
            "{body}"
        );
    }
}

#[sqlx::test]
async fn a_membership_needs_a_member(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;

    // Act
    let reply = call(
        &app,
        "POST",
        &format!("/admin/v1/teams/{}/memberships", tenant.team),
        Some(json!({})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.kind(), "invalid_request");
    assert_eq!(reply.message(), "member_id is required");
}

#[sqlx::test]
async fn a_bad_id_or_page_is_a_400(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let paths = [
        "/admin/v1/memberships/not-a-uuid/keys",
        "/admin/v1/orgs?limit=0",
        "/admin/v1/orgs?limit=501",
        "/admin/v1/orgs?after=nope",
        "/admin/v1/orgs?colour=blue",
        "/admin/v1/audit?after=not-a-number",
    ];

    for path in paths {
        // Act
        let reply = call(&app, "GET", path, None).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(reply.kind(), "invalid_request", "{path}");
    }
}

#[sqlx::test]
async fn a_slug_already_taken_is_a_409(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let org = json!({"slug": "acme", "name": "Acme"});
    call(&app, "POST", "/admin/v1/orgs", Some(org.clone())).await;

    // Act
    let reply = call(&app, "POST", "/admin/v1/orgs", Some(org)).await;

    // Assert
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(reply.kind(), "conflict");
    assert_eq!(reply.message(), "already exists (orgs_slug_unique)");
}

#[sqlx::test]
async fn an_unknown_parent_is_a_404(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let missing = uuid::Uuid::new_v4();

    for (method, path, body) in [
        ("GET", format!("/admin/v1/orgs/{missing}/teams"), None),
        (
            "POST",
            format!("/admin/v1/orgs/{missing}/teams"),
            Some(json!({"slug": "payments", "name": "Payments"})),
        ),
        ("POST", format!("/admin/v1/keys/{missing}/revoke"), None),
    ] {
        // Act
        let reply = call(&app, method, &path, body).await;

        // Assert
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(reply.kind(), "not_found", "{path}");
    }
}

#[sqlx::test]
async fn an_empty_update_is_a_400(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let tenant = tenant(&app).await;

    // Act
    let reply = call(
        &app,
        "PATCH",
        &format!("/admin/v1/orgs/{}", tenant.org),
        Some(json!({})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.message(), "nothing to change");
}
