//! Admin service keys over HTTP: issued once, they open the admin API until
//! revoked or expired, and every change made with one names it.

use axum::http::{
    HeaderValue, StatusCode,
    header::{AUTHORIZATION, CACHE_CONTROL},
};
use garmr::{admin::ADMIN_KEY_PREFIX, identity::hash_key};
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};

use crate::admin_api::fixtures::{TOKEN, admin, call, call_as, request, send};

const ADMIN_KEYS: &str = "/admin/v1/admin-keys";

/// A pool that can't hand out a connection: Postgres is "down".
async fn closed(pool: &PgPool) -> PgPool {
    let closed = PgPoolOptions::new().connect_lazy_with((*pool.connect_options()).clone());
    closed.close().await;
    closed
}

/// Issues an admin key called `name` with the bootstrap token: (id, secret).
async fn issue(app: &axum::Router, name: &str) -> (String, String) {
    let reply = call(app, "POST", ADMIN_KEYS, Some(json!({"name": name}))).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{reply:?}");
    let id = reply.body["key"]["id"].as_str().expect("id").to_owned();
    let secret = reply.body["secret"].as_str().expect("secret").to_owned();
    (id, secret)
}

#[sqlx::test]
async fn an_unknown_or_malformed_admin_key_gets_401(pool: PgPool) {
    // Arrange: a real key, so the table isn't empty.
    let app = admin(&pool);
    let (_, secret) = issue(&app, "ci").await;
    let cases = [
        ("unknown", format!("{ADMIN_KEY_PREFIX}{}", "cd".repeat(32))),
        ("one character more", format!("{secret}x")),
        ("one character short", secret[..secret.len() - 1].to_owned()),
        ("not hex", format!("{ADMIN_KEY_PREFIX}{}", "z".repeat(64))),
        ("upper case", secret.to_uppercase()),
    ];

    for (case, token) in cases {
        // Act
        let reply = call_as(&app, &token, "GET", "/admin/v1/orgs", None).await;

        // Assert
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{case}");
        assert_eq!(reply.kind(), "authentication_error", "{case}");
    }
}

#[sqlx::test]
async fn an_admin_key_works_only_as_the_one_bearer_token(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let (_, secret) = issue(&app, "ci").await;
    let bearer = HeaderValue::from_str(&format!("Bearer {secret}")).unwrap();
    let mut in_x_api_key = request("GET", "/admin/v1/orgs", None, None);
    in_x_api_key
        .headers_mut()
        .insert("x-api-key", secret.parse().unwrap());
    let basic = request(
        "GET",
        "/admin/v1/orgs",
        Some(&format!("Basic {secret}")),
        None,
    );
    let mut twice = request("GET", "/admin/v1/orgs", None, None);
    twice.headers_mut().append(AUTHORIZATION, bearer.clone());
    twice.headers_mut().append(AUTHORIZATION, bearer);

    for (case, sent) in [
        ("x-api-key", in_x_api_key),
        ("basic scheme", basic),
        ("two authorization headers", twice),
    ] {
        // Act
        let reply = send(&app, sent).await;

        // Assert
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{case}");
    }
}

#[sqlx::test]
async fn with_postgres_down_the_bootstrap_token_still_works_and_admin_keys_fail_closed(
    pool: PgPool,
) {
    // Arrange: `/catalog` needs no database, so only the login can fail.
    let (_, secret) = issue(&admin(&pool), "ci").await;
    let down = admin(&closed(&pool).await);
    let malformed = format!("{ADMIN_KEY_PREFIX}zz");

    // Act
    let bootstrap = call_as(&down, TOKEN, "GET", "/admin/v1/catalog", None).await;
    let key = call_as(&down, &secret, "GET", "/admin/v1/catalog", None).await;
    let not_a_key = call_as(&down, &malformed, "GET", "/admin/v1/catalog", None).await;

    // Assert: the bootstrap token needs no lookup; a key that can't be
    // checked is an error, never a login; a malformed one isn't looked up.
    assert_eq!(bootstrap.status, StatusCode::OK, "{bootstrap:?}");
    assert_eq!(key.status, StatusCode::INTERNAL_SERVER_ERROR, "{key:?}");
    assert_eq!(not_a_key.status, StatusCode::UNAUTHORIZED, "{not_a_key:?}");
}

#[sqlx::test]
async fn an_issued_admin_key_comes_with_its_secret_and_opens_the_admin_api(pool: PgPool) {
    // Arrange
    let app = admin(&pool);

    // Act
    let issued = call(&app, "POST", ADMIN_KEYS, Some(json!({"name": "ci"}))).await;
    let secret = issued.body["secret"].as_str().expect("secret").to_owned();
    let used = call_as(&app, &secret, "GET", "/admin/v1/orgs", None).await;

    // Assert
    assert_eq!(issued.status, StatusCode::CREATED, "{issued:?}");
    assert_eq!(issued.headers[CACHE_CONTROL], "no-store");
    assert!(secret.starts_with(ADMIN_KEY_PREFIX));
    assert_eq!(issued.body["key"]["name"], "ci");
    assert_eq!(issued.body["key"]["status"], "active");
    assert!(issued.body["key"].get("key_sha256").is_none());
    assert_eq!(used.status, StatusCode::OK, "{used:?}");
}

#[sqlx::test]
async fn a_revoked_admin_key_is_refused_on_its_next_request(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let (id, secret) = issue(&app, "ci").await;
    let before = call_as(&app, &secret, "GET", "/admin/v1/orgs", None).await;

    // Act
    let revoked = call(&app, "POST", &format!("{ADMIN_KEYS}/{id}/revoke"), None).await;
    let after = call_as(&app, &secret, "GET", "/admin/v1/orgs", None).await;

    // Assert
    assert_eq!(before.status, StatusCode::OK);
    assert_eq!(revoked.status, StatusCode::OK, "{revoked:?}");
    assert_eq!(revoked.body["status"], "revoked");
    assert_eq!(after.status, StatusCode::UNAUTHORIZED);
    assert_eq!(after.kind(), "authentication_error");
}

#[sqlx::test]
async fn an_expired_admin_key_is_refused(pool: PgPool) {
    // Arrange: made two days ago, expired yesterday.
    let app = admin(&pool);
    let secret = format!("{ADMIN_KEY_PREFIX}{}", "ef".repeat(32));
    sqlx::query(
        "INSERT INTO admin_keys (name, key_sha256, created_by, created_at, expires_at)
         VALUES ('expired', $1, 'test', now() - interval '2 days', now() - interval '1 day')",
    )
    .bind(hash_key(&secret).as_slice())
    .execute(&pool)
    .await
    .expect("expired key");

    // Act
    let reply = call_as(&app, &secret, "GET", "/admin/v1/orgs", None).await;

    // Assert
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[sqlx::test]
async fn changes_made_with_an_admin_key_name_it_in_the_audit_log(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let (_, secret) = issue(&app, "ci").await;

    // Act
    let created = call_as(
        &app,
        &secret,
        "POST",
        "/admin/v1/orgs",
        Some(json!({"slug": "acme", "name": "Acme"})),
    )
    .await;

    // Assert
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    let actors: Vec<(String, String)> =
        sqlx::query_as("SELECT action, actor FROM admin_audit ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("audit");
    assert_eq!(
        actors,
        [
            ("admin_key.create".to_owned(), "bootstrap-admin".to_owned()),
            ("org.create".to_owned(), "admin-key:ci".to_owned()),
        ]
    );
}

#[sqlx::test]
async fn admin_key_lists_never_show_a_secret_or_hash(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    issue(&app, "ci").await;
    issue(&app, "laptop").await;

    // Act
    let first = call(&app, "GET", &format!("{ADMIN_KEYS}?limit=1"), None).await;
    let after = first.body["next_after"]
        .as_str()
        .expect("a next page")
        .to_owned();
    let second = call(
        &app,
        "GET",
        &format!("{ADMIN_KEYS}?limit=1&after={after}"),
        None,
    )
    .await;

    // Assert
    assert_eq!(first.status, StatusCode::OK, "{first:?}");
    let names: Vec<_> = [&first, &second]
        .iter()
        .flat_map(|page| page.body["data"].as_array().expect("data").clone())
        .map(|key| key["name"].as_str().expect("name").to_owned())
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(sorted, ["ci", "laptop"]);
    for page in [&first, &second] {
        let text = page.body.to_string();
        assert!(
            !text.contains("secret") && !text.contains("sha256"),
            "{text}"
        );
    }
}

#[sqlx::test]
async fn an_admin_key_may_be_issued_with_an_expiry_but_not_one_in_the_past(pool: PgPool) {
    // Arrange
    let app = admin(&pool);

    // Act
    let future = call(
        &app,
        "POST",
        ADMIN_KEYS,
        Some(json!({"name": "ci", "expires_at": "2099-01-01T00:00:00Z"})),
    )
    .await;
    let past = call(
        &app,
        "POST",
        ADMIN_KEYS,
        Some(json!({"name": "late", "expires_at": "2001-01-01T00:00:00Z"})),
    )
    .await;

    // Assert
    assert_eq!(future.status, StatusCode::CREATED, "{future:?}");
    assert_eq!(future.body["key"]["expires_at"], "2099-01-01T00:00:00Z");
    assert_eq!(past.status, StatusCode::BAD_REQUEST, "{past:?}");
    assert_eq!(past.kind(), "invalid_request");
}

#[sqlx::test]
async fn revoking_an_unknown_or_revoked_admin_key_says_so(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let (id, _) = issue(&app, "ci").await;
    call(&app, "POST", &format!("{ADMIN_KEYS}/{id}/revoke"), None).await;

    // Act
    let again = call(&app, "POST", &format!("{ADMIN_KEYS}/{id}/revoke"), None).await;
    let unknown = call(
        &app,
        "POST",
        &format!("{ADMIN_KEYS}/{}/revoke", uuid::Uuid::new_v4()),
        None,
    )
    .await;

    // Assert
    assert_eq!(again.status, StatusCode::CONFLICT, "{again:?}");
    assert_eq!(again.kind(), "inactive");
    assert_eq!(unknown.status, StatusCode::NOT_FOUND, "{unknown:?}");
}

#[sqlx::test]
async fn only_the_bootstrap_token_can_issue_admin_keys(pool: PgPool) {
    // Arrange: a leaked admin key must not be able to mint a backdoor.
    let app = admin(&pool);
    let (_, secret) = issue(&app, "ci").await;
    let audit_rows = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM admin_audit")
            .fetch_one(&pool)
            .await
            .expect("audit count")
    };
    let rows_before = audit_rows().await;

    // Act
    let reply = call_as(
        &app,
        &secret,
        "POST",
        ADMIN_KEYS,
        Some(json!({"name": "backdoor"})),
    )
    .await;

    // Assert
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "{reply:?}");
    assert_eq!(reply.kind(), "permission_error");
    assert!(reply.body.get("secret").is_none());
    assert_eq!(audit_rows().await, rows_before, "nothing was written");
    let listed = call(&app, "GET", ADMIN_KEYS, None).await;
    assert_eq!(listed.body["data"].as_array().expect("data").len(), 1);
}

#[sqlx::test]
async fn any_admin_key_can_revoke_an_admin_key(pool: PgPool) {
    // Arrange: a colleague's key revokes a leaked one, without the
    // bootstrap token.
    let app = admin(&pool);
    let (_, colleague) = issue(&app, "alice").await;
    let (leaked_id, leaked) = issue(&app, "ci").await;

    // Act
    let revoked = call_as(
        &app,
        &colleague,
        "POST",
        &format!("{ADMIN_KEYS}/{leaked_id}/revoke"),
        None,
    )
    .await;
    let after = call_as(&app, &leaked, "GET", "/admin/v1/orgs", None).await;

    // Assert
    assert_eq!(revoked.status, StatusCode::OK, "{revoked:?}");
    assert_eq!(after.status, StatusCode::UNAUTHORIZED);
    let actor: String =
        sqlx::query_scalar("SELECT actor FROM admin_audit WHERE action = 'admin_key.revoke'")
            .fetch_one(&pool)
            .await
            .expect("revoke audited");
    assert_eq!(actor, "admin-key:alice");
}
