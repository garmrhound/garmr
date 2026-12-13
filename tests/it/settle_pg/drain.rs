//! A stream still open at the drain limit, end to end (#95's review,
//! MEDIUM 1): served by Garmr's own accept loop, cut when `serve` aborts
//! the connections still open, and settled by the writer's shutdown
//! flush, once, at its estimate and flagged, never logged as lost.
//!
//! Each link has its own test (`accept`'s abort drops the response body;
//! a dropped `MeteredBody` records once; the writer's `finish` writes
//! what was queued). This one runs the whole path in the order `main`
//! runs it: stop, drain, abort, then flush.

use std::{sync::Arc, time::Duration};

use garmr::{
    AppState,
    accept::{self, Limits},
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    provider::Upstream,
    store::{PgBudgetGate, PgStore, ledger},
};
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::oneshot,
    time::timeout,
};

use super::{ALICE_KEY, MODEL, cache, conn, fresh_outage, tenant};
use crate::common::{Step, scripted_upstream};

/// The drain limit: short, so the test doesn't wait production's 6 s.
const DRAIN_LIMIT: Duration = Duration::from_millis(300);

/// How long the test waits for something that should happen at once.
const PROMPTLY: Duration = Duration::from_secs(10);

/// A streamed request, as a client sends it on the wire.
fn streamed_request() -> String {
    let body = format!(r#"{{"model":"{MODEL}","max_tokens":1000,"stream":true,"messages":[]}}"#);
    format!(
        "POST /v1/messages HTTP/1.1\r\nhost: garmr\r\nx-api-key: {ALICE_KEY}\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The stream's first event: usage so far, then nothing more arrives.
fn message_start() -> String {
    format!(
        "event: message_start\ndata: {{\"type\":\"message_start\",\"message\":{{\"id\":\"msg_01\",\
         \"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"{MODEL}\",\
         \"stop_reason\":null,\"stop_sequence\":null,\"usage\":{{\"input_tokens\":25,\
         \"output_tokens\":1}}}}}}\n\n"
    )
}

/// Reads from `client` until `needle` has arrived.
async fn read_until(client: &mut TcpStream, needle: &str) -> String {
    let mut seen = Vec::new();
    let mut buffer = [0_u8; 4096];
    while !String::from_utf8_lossy(&seen).contains(needle) {
        let read = client.read(&mut buffer).await.expect("read");
        assert!(read > 0, "the connection closed before {needle:?} arrived");
        seen.extend_from_slice(&buffer[..read]);
    }
    String::from_utf8_lossy(&seen).into_owned()
}

#[sqlx::test]
async fn a_stream_cut_at_the_drain_limit_is_settled_in_the_flush_not_lost(pool: PgPool) {
    // Arrange: the real router, strict gate and ledger, served by the
    // accept loop, against an upstream whose stream starts and then hangs.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let upstream = scripted_upstream(
        "text/event-stream",
        vec![Step::Send(message_start()), Step::Hang],
    )
    .await;
    let source =
        format!("[server]\nlisten_addr = \"127.0.0.1:0\"\n[upstream]\nbase_url = \"{upstream}\"\n");
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".into()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .expect("config");
    let cache = cache(&pool).await;
    let store = PgStore::from_pool(pool.clone());
    let gate = PgBudgetGate::new(
        store.clone(),
        Arc::clone(&cache),
        10,
        Duration::from_secs(5),
        fresh_outage(),
    );
    let (sink, writer) = ledger(store, 16, fresh_outage());
    let upstream = Upstream::new(config.upstream.as_ref().unwrap()).expect("upstream");
    let state = AppState::new(cache, upstream, Arc::new(gate))
        .expect("state")
        .with_usage_sink(Arc::new(garmr::record::outbox::Outbox::gateway(
            None,
            Arc::new(sink),
        )));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("address");
    let (stop, stopped) = oneshot::channel::<()>();
    let limits = Limits {
        drain_limit: DRAIN_LIMIT,
        ..Limits::default()
    };
    let server = tokio::spawn(accept::serve(listener, build_app(state), limits, async {
        let _ = stopped.await;
    }));
    let mut client = TcpStream::connect(addr).await.expect("connect");
    client
        .write_all(streamed_request().as_bytes())
        .await
        .expect("send");
    let head = timeout(PROMPTLY, read_until(&mut client, "message_start"))
        .await
        .expect("the stream's first event arrives");
    assert!(head.starts_with("HTTP/1.1 200"), "streaming: {head}");
    let held: i64 =
        sqlx::query_scalar("SELECT amount_micros FROM ledger_entries WHERE kind = 'reserve'")
            .fetch_one(&pool)
            .await
            .expect("the strict hold was written at admission");

    // Act: stop as `main` does on the signal; the stream never ends, so
    // the drain runs out and `serve` aborts it; then the flush.
    stop.send(()).expect("server still running");
    timeout(PROMPTLY, server)
        .await
        .expect("serve returns at the drain limit")
        .expect("serve didn't panic");
    let mut rest = Vec::new();
    let closed = timeout(PROMPTLY, client.read_to_end(&mut rest)).await;
    writer.finish(Duration::from_secs(5)).await;

    // Assert: the client's connection was cut, and the request settled
    // exactly once, at its estimate, flagged as cut short.
    assert!(closed.is_ok(), "the aborted connection is closed");
    let settles: Vec<(i64, Vec<String>)> =
        sqlx::query_as("SELECT amount_micros, flags FROM ledger_entries WHERE kind = 'settle'")
            .fetch_all(&pool)
            .await
            .expect("settle entries");
    assert_eq!(settles.len(), 1, "one settlement, not lost: {settles:?}");
    let (amount, flags) = &settles[0];
    assert_eq!(*amount, held, "a cut stream counts its estimate");
    assert_eq!(
        flags,
        &["truncated", "counted_estimate"],
        "flagged as cut short and counted at its estimate"
    );
}
