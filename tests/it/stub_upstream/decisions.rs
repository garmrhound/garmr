//! `main`'s wiring of the decision store (5a slice 5), in the real binary:
//! records are stored only in durable mode with `[admin]` and
//! `decision_retention_days` above 0 (0 by default), and a SIGTERM straight after a
//! request still stores that request's record, because `main` runs
//! `DecisionWriter::finish` in the shutdown flush (dropping the writer
//! instead would lose what it had queued).

use std::time::{Duration, Instant};

use garmr::keygen::GeneratedKey;
use serde_json::json;
use sqlx::PgPool;

use super::harness::{
    database_url, free_port, python3_available, scratch_dir, spawn_gateway_with, spawn_stub,
    wait_healthy, write_config,
};
use super::{PROMPT_MARKER, seed, settles};

/// A bootstrap admin token of the length the config asks for (32+ bytes).
const ADMIN_TOKEN: &str = "stub-test-admin-token-0123456789abcdef";

/// How the gateway's `[admin]` and retention are set for one run.
enum Store {
    /// `[admin]` and `decision_retention_days = 7`: decisions stored.
    On,
    /// A retention but no `[admin]` section: nothing serves the lookup, so
    /// nothing stored.
    NoAdmin,
    /// `[admin]` and no retention set: storing is off by default.
    Default,
}

/// Runs the real binary against the stub as `store` says, sends one
/// `/v1/messages` request, sends SIGTERM as soon as the answer is in, and
/// returns the request's ID and how many decision rows hold it once the
/// gateway has exited (with the ledger's settles, read after the exit).
async fn one_request_then_sigterm(pool: &PgPool, store: Store) -> (String, i64, usize) {
    let dir = scratch_dir();
    let (stub, stub_port) = spawn_stub(&dir.join("stub.log"), &[]);
    let key = GeneratedKey::generate().expect("key");
    let gateway_port = free_port();
    let config = write_config(&dir, stub_port, gateway_port, &seed(&key));
    let mut text = std::fs::read_to_string(&config).expect("config");
    // `write_config` ends inside `[database]`, so its keys go first.
    if !matches!(store, Store::Default) {
        text.push_str("decision_retention_days = 7\n");
    }
    if !matches!(store, Store::NoAdmin) {
        let admin_port = free_port();
        text.push_str(&format!(
            "\n[admin]\nlisten_addr = \"127.0.0.1:{admin_port}\"\n"
        ));
    }
    std::fs::write(&config, text).expect("config written");
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .expect("database name");
    let gateway_log = dir.join("gateway.log");
    let gateway = spawn_gateway_with(
        &config,
        &database_url(&database),
        &gateway_log,
        &[("GARMR_ADMIN_TOKEN", ADMIN_TOKEN)],
    );
    let client = reqwest::Client::new();
    wait_healthy(&client, gateway_port, &gateway_log).await;

    let response = client
        .post(format!("http://127.0.0.1:{gateway_port}/v1/messages"))
        .header("x-api-key", key.key())
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "messages": [{"role": "user", "content": PROMPT_MARKER}],
        }))
        .send()
        .await
        .expect("gateway answers");
    assert_eq!(response.status(), 200);
    let request_id = response
        .headers()
        .get("x-garmr-request-id")
        .and_then(|value| value.to_str().ok())
        .expect("a request ID")
        .to_string();
    response.bytes().await.expect("body");
    let gateway_exit = gateway.terminate();
    let stub_exit = stub.terminate();
    assert!(gateway_exit.success(), "gateway exit: {gateway_exit:?}");
    assert!(stub_exit.success(), "stub exit: {stub_exit:?}");

    // The gateway has exited: anything it was going to write is written.
    let stored: i64 =
        sqlx::query_scalar("SELECT count(*) FROM request_decisions WHERE request_id = $1")
            .bind(&request_id)
            .fetch_one(pool)
            .await
            .expect("decisions readable");
    let settled = settles(pool, 1).await.len();
    let _ = std::fs::remove_dir_all(&dir);
    (request_id, stored, settled)
}

#[sqlx::test]
async fn sigterm_straight_after_a_request_still_stores_its_decision_record(pool: PgPool) {
    if !python3_available() {
        return;
    }
    // Arrange, Act
    let started = Instant::now();
    let (request_id, stored, settled) = one_request_then_sigterm(&pool, Store::On).await;

    // Assert: stored by the shutdown flush, beside the request's settle,
    // well inside the shutdown deadline.
    assert_eq!(stored, 1, "{request_id}'s decision record stored");
    assert_eq!(settled, 1, "the request settled");
    assert!(started.elapsed() < Duration::from_secs(30));
}

#[sqlx::test]
async fn without_an_admin_section_the_real_binary_stores_no_decision_records(pool: PgPool) {
    if !python3_available() {
        return;
    }
    // Arrange, Act
    let (request_id, stored, settled) = one_request_then_sigterm(&pool, Store::NoAdmin).await;

    // Assert
    assert_eq!(
        stored, 0,
        "{request_id} stored with no admin lookup to read it"
    );
    assert_eq!(settled, 1, "the request still settled");
}

#[sqlx::test]
async fn by_default_the_real_binary_stores_no_decision_records(pool: PgPool) {
    if !python3_available() {
        return;
    }
    // Arrange, Act
    let (request_id, stored, settled) = one_request_then_sigterm(&pool, Store::Default).await;

    // Assert
    assert_eq!(stored, 0, "{request_id} stored with storage off by default");
    assert_eq!(settled, 1, "the request still settled");
}
