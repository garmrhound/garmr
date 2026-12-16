//! The admin API can't hold the gateway's resources: its own small pool,
//! bounded statements, and a cap on requests in flight.

use std::{convert::Infallible, time::Duration};

use axum::{
    body::{Body, Bytes},
    http::{Request, StatusCode},
};
use garmr::{
    accept::{self, Limits},
    admin_api::{ADMIN_REQUEST_TIMEOUT, MAX_ADMIN_BODY_BYTES, MAX_CONCURRENT_ADMIN_REQUESTS},
    store::{ADMIN_CONNECTIONS, ADMIN_STATEMENT_TIMEOUT, PgStore},
};
use http_body_util::BodyExt;
use serde_json::Value;
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
};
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

#[tokio::test(start_paused = true)]
async fn a_request_whose_body_never_finishes_gets_503_after_the_timeout() {
    // Arrange: an authenticated request whose body never finishes arriving.
    // The bootstrap token is checked without the database, and the body is
    // never read whole, so a pool that never connects is enough.
    let pool = PgPool::connect_lazy("postgres://garmr@127.0.0.1:1/never").expect("lazy pool");
    let app = admin(&pool);
    let body = futures_util::stream::pending::<Result<Bytes, Infallible>>();
    let request = Request::post("/admin/v1/orgs")
        .header("authorization", format!("Bearer {TOKEN}"))
        .header("content-type", "application/json")
        .body(Body::from_stream(body))
        .unwrap();
    let started = tokio::time::Instant::now();

    // Act: time is paused, so it moves only to the next timer; without the
    // admin timeout, this outer bound fires instead.
    let response = tokio::time::timeout(ADMIN_REQUEST_TIMEOUT * 6, app.oneshot(request))
        .await
        .expect("the admin API answers before the outer bound")
        .unwrap();
    let waited = started.elapsed();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).expect("json");

    // Assert
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["type"], "unavailable", "{body}");
    assert!(
        waited >= ADMIN_REQUEST_TIMEOUT && waited < ADMIN_REQUEST_TIMEOUT + Duration::from_secs(1),
        "answered after {waited:?}, not the {ADMIN_REQUEST_TIMEOUT:?} timeout"
    );
}

#[tokio::test]
async fn a_request_that_cannot_log_in_never_takes_an_in_flight_slot() {
    // Arrange: every slot held by an authenticated request whose body never
    // finishes. The bootstrap token is checked without the database, so a
    // pool that never connects is enough.
    let pool = PgPool::connect_lazy("postgres://garmr@127.0.0.1:1/never").expect("lazy pool");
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
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(held.iter().all(|request| !request.is_finished()));
    let send = |path: &str, authorization: Option<&str>| {
        let mut request = Request::get(path);
        if let Some(value) = authorization {
            request = request.header("authorization", value);
        }
        let request = request.body(Body::empty()).unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: Value = serde_json::from_slice(&bytes).expect("json");
            (
                status,
                body["error"]["type"].as_str().unwrap_or("").to_owned(),
            )
        }
    };
    let key_shaped = format!("Bearer sk-garmr-admin-{}", "0".repeat(64));

    // Act
    let no_token = send("/admin/v1/orgs", None).await;
    let not_a_bearer = send("/admin/v1/orgs", Some("Basic dXNlcjpwYXNz")).await;
    let wrong_shape = send("/admin/v1/orgs", Some("Bearer sk-garmr-0123")).await;
    let no_route = send("/admin/v1/nowhere", None).await;
    let needs_a_lookup = send("/admin/v1/orgs", Some(&key_shaped)).await;

    // Assert: refused at once, as without the load; only a token that needs
    // the database to check still waits for a slot.
    let unauthorized = (StatusCode::UNAUTHORIZED, "authentication_error".to_owned());
    assert_eq!(no_token, unauthorized);
    assert_eq!(not_a_bearer, unauthorized);
    assert_eq!(wrong_shape, unauthorized);
    assert_eq!(no_route, (StatusCode::NOT_FOUND, "not_found".to_owned()));
    assert_eq!(
        needs_a_lookup,
        (StatusCode::SERVICE_UNAVAILABLE, "busy".to_owned())
    );
    for request in held {
        request.abort();
    }
}

#[tokio::test]
async fn an_oversized_declared_body_is_a_413_before_it_arrives() {
    // Arrange: an authenticated request declaring one byte over 64 KiB whose
    // body never arrives, and an unauthenticated one with the same header.
    let pool = PgPool::connect_lazy("postgres://garmr@127.0.0.1:1/never").expect("lazy pool");
    let app = admin(&pool);
    let oversized = MAX_ADMIN_BODY_BYTES + 1;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(accept::serve(
        listener,
        app,
        Limits::default(),
        async move {
            let _ = stopped.await;
        },
    ));

    let send_raw = |head: String| async move {
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(head.as_bytes()).await.unwrap();
        let mut read = Vec::new();
        let mut buffer = [0_u8; 4096];
        let _ = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match client.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        read.extend_from_slice(&buffer[..n]);
                        if read.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
        })
        .await;
        String::from_utf8_lossy(&read).into_owned()
    };

    // Act
    let authed = send_raw(format!(
        "POST /admin/v1/orgs HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {TOKEN}\r\n\
         content-type: application/json\r\ncontent-length: {oversized}\r\n\r\n"
    ))
    .await;
    let unauthed = send_raw(format!(
        "POST /admin/v1/orgs HTTP/1.1\r\nhost: x\r\n\
         content-type: application/json\r\ncontent-length: {oversized}\r\n\r\n"
    ))
    .await;

    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;

    // Assert: authenticated gets 413 from headers (well before the 10 s
    // request timeout), unauthenticated still gets 401.
    assert!(
        authed.starts_with("HTTP/1.1 413 "),
        "a 413 from the headers: {authed}"
    );
    assert!(authed.contains("\"request_too_large\""), "{authed}");
    assert!(
        unauthed.starts_with("HTTP/1.1 401 "),
        "unauthenticated still gets 401: {unauthed}"
    );
}

#[tokio::test]
async fn both_transfer_encoding_and_content_length_close_the_admin_connection_after_the_answer() {
    // Arrange: a chunked body and a disagreeing content-length on /admin/v1,
    // behind Garmr's accept loop. Hyper reads by transfer-encoding and closes
    // the connection after answering (RFC 9112 section 6.3).
    let pool = PgPool::connect_lazy("postgres://garmr@127.0.0.1:1/never").expect("lazy pool");
    let app = admin(&pool);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let server = tokio::spawn(accept::serve(
        listener,
        app,
        Limits::default(),
        async move {
            let _ = stopped.await;
        },
    ));
    let body = r#"{"slug":"acme","name":"Acme"}"#;
    let head = format!(
        "POST /admin/v1/orgs HTTP/1.1\r\nhost: x\r\nauthorization: Bearer wrong-token\r\n\
         content-type: application/json\r\ntransfer-encoding: chunked\r\n\
         content-length: 4\r\n\r\n{:x}\r\n{body}\r\n0\r\n\r\n",
        body.len()
    );

    // Act
    let mut client = TcpStream::connect(addr).await.unwrap();
    client.write_all(head.as_bytes()).await.unwrap();
    let mut read = Vec::new();
    let mut buffer = [0_u8; 4096];
    let closed = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match client.read(&mut buffer).await {
                Ok(0) | Err(_) => return true,
                Ok(n) => read.extend_from_slice(&buffer[..n]),
            }
        }
    })
    .await
    .unwrap_or(false);
    let _ = stop.send(());
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    let answer = String::from_utf8_lossy(&read).into_owned();

    // Assert: one answer, then the connection closed.
    assert!(answer.starts_with("HTTP/1.1 401 "), "{answer}");
    assert_eq!(answer.matches("HTTP/1.1 ").count(), 1, "{answer}");
    assert!(closed, "the connection stayed open: {answer}");
}
