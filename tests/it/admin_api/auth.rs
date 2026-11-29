//! Only the admin token opens the admin API, and the two listeners serve
//! separate routes.

use axum::http::{StatusCode, header::WWW_AUTHENTICATE};
use garmr::request_id::REQUEST_ID_HEADER;
use sqlx::PgPool;

use crate::admin_api::{
    common::{self, ALICE_KEY},
    fixtures::{TOKEN, admin, call, request, send},
};

#[sqlx::test]
async fn requests_without_the_admin_token_get_401(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let bearer = |token: &str| format!("Bearer {token}");
    let cases = [
        ("no header", None),
        (
            "wrong token",
            Some(bearer("not-the-admin-token-0123456789abcdef")),
        ),
        ("a gateway key", Some(bearer(ALICE_KEY))),
        ("token one byte short", Some(bearer(&TOKEN[1..]))),
        ("basic scheme", Some(format!("Basic {TOKEN}"))),
    ];

    for (case, authorization) in cases {
        // Act
        let reply = send(
            &app,
            request("GET", "/admin/v1/orgs", authorization.as_deref(), None),
        )
        .await;

        // Assert
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{case}");
        assert_eq!(reply.kind(), "authentication_error", "{case}");
        assert_eq!(reply.headers[WWW_AUTHENTICATE], "Bearer", "{case}");
        assert!(reply.headers.contains_key(REQUEST_ID_HEADER), "{case}");
    }
}

#[sqlx::test]
async fn a_gateway_key_in_x_api_key_does_not_open_the_admin_api(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let mut sent = request("GET", "/admin/v1/orgs", None, None);
    sent.headers_mut()
        .insert("x-api-key", ALICE_KEY.parse().unwrap());

    // Act
    let reply = send(&app, sent).await;

    // Assert
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn the_admin_token_opens_the_admin_api(pool: PgPool) {
    // Act
    let reply = call(&admin(&pool), "GET", "/admin/v1/orgs", None).await;

    // Assert
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    assert_eq!(reply.body["data"], serde_json::json!([]));
}

#[tokio::test]
async fn admin_routes_do_not_exist_on_the_gateway() {
    // Arrange: a gateway, with the admin token and a gateway key.
    let gateway = common::gateway("http://127.0.0.1:9", "");
    for authorization in [format!("Bearer {TOKEN}"), format!("Bearer {ALICE_KEY}")] {
        // Act
        let reply = send(
            &gateway,
            request("GET", "/admin/v1/orgs", Some(&authorization), None),
        )
        .await;

        // Assert
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
    }
}

#[sqlx::test]
async fn gateway_routes_do_not_exist_on_the_admin_listener(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let bearer = format!("Bearer {TOKEN}");

    for (method, path) in [("POST", "/v1/messages"), ("GET", "/healthz")] {
        // Act
        let reply = send(
            &app,
            request(method, path, Some(&bearer), Some("{}".into())),
        )
        .await;

        // Assert
        assert_eq!(reply.status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(reply.kind(), "not_found", "{path}");
    }
}

#[sqlx::test]
async fn a_wrong_method_is_a_json_405_but_only_with_the_token(pool: PgPool) {
    // Arrange
    let app = admin(&pool);

    // Act
    let anonymous = send(&app, request("DELETE", "/admin/v1/orgs", None, None)).await;
    let admin = call(&app, "DELETE", "/admin/v1/orgs", None).await;

    // Assert: without the token, nothing says which methods exist.
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED);
    assert_eq!(admin.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(admin.kind(), "method_not_allowed");
}
