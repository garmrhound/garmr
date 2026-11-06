//! Logs never hold the admin token, a key or the database URL, at any level.

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use tracing::instrument::WithSubscriber;
use tracing_subscriber::fmt::MakeWriter;

use crate::fixtures::{TOKEN, admin, call, request, send, tenant};

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Captured {
    type Writer = Self;

    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

#[sqlx::test]
async fn logs_never_hold_the_admin_token_a_key_or_the_database_url(pool: PgPool) {
    // Arrange: everything logged, at every level.
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(captured.clone())
        .finish();
    let app = admin(&pool);
    let hash = "cd".repeat(32);

    // Act: a rejected login (with the token as a near miss), a new key, an
    // imported key, and a failed change. The subscriber goes with the
    // future, which may move between the runtime's threads.
    let secret = async {
        let near_miss = format!("Bearer {TOKEN}x");
        send(
            &app,
            request("GET", "/admin/v1/orgs", Some(&near_miss), None),
        )
        .await;
        let tenant = tenant(&app).await;
        let keys = format!("/admin/v1/memberships/{}/keys", tenant.membership);
        let created = call(&app, "POST", &keys, Some(json!({"label": "laptop"}))).await;
        call(
            &app,
            "POST",
            &keys,
            Some(json!({"label": "moved", "key_sha256": hash})),
        )
        .await;
        call(&app, "POST", &keys, Some(json!({"label": "laptop"}))).await;
        // A database failure, logged every time (the rejection line above
        // is throttled across the process).
        let closed = PgPoolOptions::new().connect_lazy_with((*pool.connect_options()).clone());
        closed.close().await;
        let failed = call(&admin(&closed), "GET", "/admin/v1/orgs", None).await;
        assert_eq!(
            failed.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{failed:?}"
        );
        created.body["secret"].as_str().unwrap().to_owned()
    }
    .with_subscriber(subscriber)
    .await;

    // Assert
    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("admin request failed in the database"),
        "{logs}"
    );
    assert!(!logs.contains(TOKEN), "the admin token was logged");
    assert!(!logs.contains(&secret), "a key was logged");
    assert!(!logs.contains(&hash), "a key hash was logged");
    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL for the tests");
    assert!(!logs.contains(&url), "the database URL was logged");
    let password = url::Url::parse(&url).unwrap().password().map(str::to_owned);
    if let Some(password) = password.filter(|password| password.len() > 3) {
        assert!(
            !logs.contains(&password),
            "the database password was logged"
        );
    }
}

#[sqlx::test]
async fn logs_never_hold_an_admin_key_or_its_hash(pool: PgPool) {
    // Arrange: everything logged, at every level.
    let captured = Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(captured.clone())
        .finish();
    let app = admin(&pool);

    // Act: issue a key, use it, send a near miss, then make the key's own
    // lookup fail (logged every time; the rejection line is throttled).
    let secret = async {
        let issued = call(
            &app,
            "POST",
            "/admin/v1/admin-keys",
            Some(json!({"name": "ci"})),
        )
        .await;
        let secret = issued.body["secret"].as_str().unwrap().to_owned();
        let bearer = format!("Bearer {secret}");
        let near_miss = format!("Bearer {secret}x");
        send(&app, request("GET", "/admin/v1/orgs", Some(&bearer), None)).await;
        send(
            &app,
            request("GET", "/admin/v1/orgs", Some(&near_miss), None),
        )
        .await;
        let closed = PgPoolOptions::new().connect_lazy_with((*pool.connect_options()).clone());
        closed.close().await;
        let failed = send(
            &admin(&closed),
            request("GET", "/admin/v1/orgs", Some(&bearer), None),
        )
        .await;
        assert_eq!(
            failed.status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{failed:?}"
        );
        secret
    }
    .with_subscriber(subscriber)
    .await;

    // Assert
    let logs = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
    assert!(
        logs.contains("admin request failed in the database"),
        "{logs}"
    );
    assert!(!logs.contains(&secret), "an admin key was logged");
    let hash = hex::encode(garmr::identity::hash_key(&secret));
    assert!(!logs.contains(&hash), "an admin key hash was logged");
}
