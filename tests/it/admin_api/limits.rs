//! The admin API can't hold the gateway's resources: its own small pool,
//! bounded statements, and a cap on requests in flight.

use std::{convert::Infallible, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::{Request, StatusCode},
};
use garmr::{
    admin_api::MAX_CONCURRENT_ADMIN_REQUESTS,
    store::{ADMIN_CONNECTIONS, ADMIN_STATEMENT_TIMEOUT, PgStore},
};
use sqlx::PgPool;
use tower::ServiceExt;

use crate::admin_api::fixtures::{TOKEN, admin, call};

#[sqlx::test]
async fn the_admin_pool_is_small_and_bounds_every_statement(pool: PgPool) {
    // Arrange
    let admin_pool = PgStore::from_pool(pool).admin_pool();

    // Act
    let show = |setting: &'static str| {
        let admin_pool = admin_pool.clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT current_setting($1)")
                .bind(setting)
                .fetch_one(&admin_pool)
                .await
                .unwrap()
        }
    };

    // Assert
    assert_eq!(show("statement_timeout").await, ADMIN_STATEMENT_TIMEOUT);
    assert_eq!(show("lock_timeout").await, "2s");
    assert_eq!(
        show("idle_in_transaction_session_timeout").await,
        ADMIN_STATEMENT_TIMEOUT
    );
    assert_eq!(
        admin_pool.options().get_max_connections(),
        ADMIN_CONNECTIONS
    );
}

#[sqlx::test]
async fn requests_past_the_in_flight_cap_get_503(pool: PgPool) {
    // Arrange: requests whose bodies never finish arriving hold their slots.
    let app = admin(&pool);
    let stalled = || {
        let body = futures_util::stream::pending::<Result<Bytes, Infallible>>();
        Request::post("/admin/v1/orgs")
            .header("authorization", format!("Bearer {TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from_stream(body))
            .unwrap()
    };
    let held: Vec<_> = (0..MAX_CONCURRENT_ADMIN_REQUESTS)
        .map(|_| tokio::spawn(app.clone().oneshot(stalled())))
        .collect();

    // All of them in and waiting (a probe sent sooner could take a slot).
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(held.iter().all(|request| !request.is_finished()));

    // Act
    let reply = call(&app, "GET", "/admin/v1/orgs", None).await;

    // Assert
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.kind(), "busy");
    assert_eq!(reply.headers["retry-after"], "1");
    for request in held {
        request.abort();
    }
}
