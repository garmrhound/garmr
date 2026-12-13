//! `scripts/stub-upstream.py`, the stdlib-only fake Anthropic and OpenAI
//! that the first-run check and the benchmark put behind Garmr: the real
//! binary, in durable mode with a seed, meters what the stub reports for
//! both wire formats, streamed and not. `demo.rs` runs `scripts/demo.sh`,
//! the binary in ephemeral mode, with no database. `dense_input.rs` runs
//! only `scripts/audit/dense_input.py`, no gateway.
//!
//! Skipped, with a message, where `python3` is missing. Each
//! `#[sqlx::test]` gets a fresh database (migrations applied), which the
//! spawned gateway then uses. Needs the compose Postgres.

mod audit_harness;
mod audit_report;
mod decisions;
mod demo;
mod dense_input;
mod harness;
mod scenarios;

use std::time::{Duration, Instant};

use garmr::keygen::GeneratedKey;
use harness::{
    database_url, free_port, python3_available, scratch_dir, spawn_gateway, spawn_stub,
    wait_healthy, write_config,
};
use serde_json::{Value, json};
use sqlx::PgPool;

/// The stub's fixed counts (see the script's header).
const ANTHROPIC_INPUT: i64 = 12;
const ANTHROPIC_OUTPUT: i64 = 7;
const CHAT_INPUT: i64 = 11;
const CHAT_OUTPUT: i64 = 5;
const SETTLE_TIMEOUT: Duration = Duration::from_secs(15);
/// Written into a prompt so a test can check no log carries it.
const PROMPT_MARKER: &str = "prompt-marker-7f3c9a";

fn seed(key: &GeneratedKey) -> String {
    format!(
        r#"
[[orgs]]
slug = "stubco"
name = "Stub Co"

[[teams]]
org = "stubco"
slug = "core"
name = "Core"

[[members]]
org = "stubco"
slug = "dana"
display_name = "Dana"

[[memberships]]
org = "stubco"
team = "core"
member = "dana"

[[keys]]
org = "stubco"
team = "core"
member = "dana"
label = "laptop"
key_sha256 = "{hash}"

[[budgets]]
org = "stubco"
scope = "org"
period = "daily"
limit_usd = "100.00"

[[policies]]
org = "stubco"
enforcement = "strict"
"#,
        hash = key.sha256_hex()
    )
}

async fn send_messages(client: &reqwest::Client, port: u16, key: &str, stream: bool) -> String {
    let response = client
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .header("x-api-key", key)
        .header("anthropic-version", "2023-06-01")
        .json(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "stream": stream,
            "messages": [{"role": "user", "content": PROMPT_MARKER}],
        }))
        .send()
        .await
        .expect("gateway answers");
    assert_eq!(response.status(), 200, "messages stream={stream}");
    response.text().await.expect("body")
}

async fn send_chat(client: &reqwest::Client, port: u16, key: &str, stream: bool) -> String {
    let response = client
        .post(format!("http://127.0.0.1:{port}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({
            "model": "gpt-6-astra",
            "max_completion_tokens": 64,
            "stream": stream,
            "messages": [{"role": "user", "content": PROMPT_MARKER}],
        }))
        .send()
        .await
        .expect("gateway answers");
    assert_eq!(response.status(), 200, "chat stream={stream}");
    response.text().await.expect("body")
}

#[derive(Debug, PartialEq, Eq, sqlx::FromRow)]
struct Settle {
    provider: String,
    input_tokens: i64,
    output_tokens: i64,
    outcome: String,
    flags: Vec<String>,
    priced: bool,
}

/// Waits until `count` settles are written, then returns them.
async fn settles(pool: &PgPool, count: usize) -> Vec<Settle> {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let rows: Vec<Settle> = sqlx::query_as(
            "SELECT provider, input_tokens, output_tokens, outcome, flags,
                    amount_micros > 0 AS priced
             FROM ledger_entries WHERE kind = 'settle'
             ORDER BY provider, at",
        )
        .fetch_all(pool)
        .await
        .expect("ledger readable");
        if rows.len() >= count || Instant::now() >= deadline {
            return rows;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn metered(provider: &str, input_tokens: i64, output_tokens: i64) -> Settle {
    Settle {
        provider: provider.to_string(),
        input_tokens,
        output_tokens,
        outcome: "completed".to_string(),
        flags: Vec::new(),
        priced: true,
    }
}

#[sqlx::test]
async fn durable_gateway_meters_the_stubs_usage_for_both_formats_streamed_and_not(pool: PgPool) {
    if !python3_available() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, stub_port) = spawn_stub(&dir.join("stub.log"), &[]);
    let key = GeneratedKey::generate().expect("key");
    let gateway_port = free_port();
    let config = write_config(&dir, stub_port, gateway_port, &seed(&key));
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .expect("database name");
    let gateway_log = dir.join("gateway.log");
    let gateway = spawn_gateway(&config, &database_url(&database), &gateway_log);
    let client = reqwest::Client::new();
    wait_healthy(&client, gateway_port, &gateway_log).await;

    // Act
    let readyz = client
        .get(format!("http://127.0.0.1:{gateway_port}/readyz"))
        .send()
        .await
        .expect("readyz answers");
    let messages = send_messages(&client, gateway_port, key.key(), false).await;
    let messages_stream = send_messages(&client, gateway_port, key.key(), true).await;
    let chat = send_chat(&client, gateway_port, key.key(), false).await;
    let chat_stream = send_chat(&client, gateway_port, key.key(), true).await;
    let rows = settles(&pool, 4).await;
    let gateway_exit = gateway.terminate();
    let stub_exit = stub.terminate();

    // Assert: the stub answered in each format's shape...
    let messages: Value = serde_json::from_str(&messages).expect("messages JSON");
    assert_eq!(messages["usage"]["input_tokens"], ANTHROPIC_INPUT);
    assert!(messages_stream.contains("event: message_delta"));
    let chat: Value = serde_json::from_str(&chat).expect("chat JSON");
    assert_eq!(chat["usage"]["completion_tokens"], CHAT_OUTPUT);
    assert!(chat_stream.trim_end().ends_with("data: [DONE]"));
    // ...the gateway metered all four, exactly and priced...
    assert_eq!(
        rows,
        vec![
            metered("anthropic", ANTHROPIC_INPUT, ANTHROPIC_OUTPUT),
            metered("anthropic", ANTHROPIC_INPUT, ANTHROPIC_OUTPUT),
            metered("openai", CHAT_INPUT, CHAT_OUTPUT),
            metered("openai", CHAT_INPUT, CHAT_OUTPUT),
        ]
    );
    // ...it was ready, durable (no store header), and said so on stderr...
    assert_eq!(readyz.status(), reqwest::StatusCode::OK);
    assert!(!readyz.headers().contains_key("x-garmr-store"));
    let banner = std::fs::read_to_string(&gateway_log).expect("log");
    assert!(banner.contains("store      durable"), "{banner}");
    assert!(banner.contains("1 usable, from Postgres"), "{banner}");
    // ...and both stopped cleanly on SIGTERM, logging no prompt.
    assert!(gateway_exit.success(), "gateway exit: {gateway_exit:?}");
    assert!(stub_exit.success(), "stub exit: {stub_exit:?}");
    for log in ["gateway.log", "stub.log"] {
        let text = std::fs::read_to_string(dir.join(log)).expect("log");
        assert!(!text.contains(PROMPT_MARKER), "{log} carries a prompt");
        assert!(!text.contains(key.key()), "{log} carries the key");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// The metrics line `name value`, as a number; `None` if absent.
fn metric(text: &str, name: &str) -> Option<f64> {
    text.lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        .and_then(|value| value.parse().ok())
}

/// `garmr_far_zone_admissions_total` in a scrape, as a count.
fn metrics_after(text: &str) -> u64 {
    text.lines()
        .find_map(|line| line.strip_prefix("garmr_far_zone_admissions_total "))
        .and_then(|value| value.parse().ok())
        .expect("an integer far-zone counter")
}

#[sqlx::test]
async fn two_zone_strict_admits_from_memory_in_the_real_binary_and_says_so_on_metrics(
    pool: PgPool,
) {
    if !python3_available() {
        return;
    }
    // Arrange: the switch on, the shortest resync it allows (1 s), and a
    // metrics listener.
    let dir = scratch_dir();
    let (stub, stub_port) = spawn_stub(&dir.join("stub.log"), &[]);
    let key = GeneratedKey::generate().expect("key");
    let gateway_port = free_port();
    let metrics_port = free_port();
    let config = write_config(&dir, stub_port, gateway_port, &seed(&key));
    let mut text = std::fs::read_to_string(&config).expect("config");
    text.push_str(&format!(
        "two_zone_strict = true\nspend_resync_interval_ms = 1000\n\n\
         [metrics]\nlisten_addr = \"127.0.0.1:{metrics_port}\"\n"
    ));
    std::fs::write(&config, text).expect("config written");
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .expect("database name");
    let gateway_log = dir.join("gateway.log");
    let gateway = spawn_gateway(&config, &database_url(&database), &gateway_log);
    let client = reqwest::Client::new();
    wait_healthy(&client, gateway_port, &gateway_log).await;
    let scrape = || async {
        client
            .get(format!("http://127.0.0.1:{metrics_port}/metrics"))
            .send()
            .await
            .expect("metrics answer")
            .text()
            .await
            .expect("metrics text")
    };

    // Act: requests until one is admitted from memory (the far zone opens
    // two intervals after the first resync, and claims a budget the resync
    // after a request first wants it).
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    let mut sent = 0;
    let mut metrics = scrape().await;
    while metric(&metrics, "garmr_far_zone_admissions_total").unwrap_or(0.0) < 1.0
        && Instant::now() < deadline
    {
        send_messages(&client, gateway_port, key.key(), false).await;
        sent += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
        metrics = scrape().await;
    }
    let rows = settles(&pool, sent).await;
    // Every request is settled now, so the counter is final.
    let admitted = metrics_after(&scrape().await);
    let far_reserves: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ledger_entries
         WHERE kind = 'reserve' AND 'far_zone' = ANY (flags)",
    )
    .fetch_one(&pool)
    .await
    .expect("ledger readable");
    let gateway_exit = gateway.terminate();
    let stub_exit = stub.terminate();

    // Assert: admitted from memory, each such request settled with its own
    // reserve, every request metered, and the far zone on /metrics. Whether
    // it is open, and its claims, are a moment's state (a stalled resync
    // fences it), so only their presence is checked.
    assert!(
        admitted >= 1,
        "no far-zone admission after {sent} requests:\n{metrics}"
    );
    assert_eq!(
        far_reserves,
        i64::try_from(admitted).expect("small"),
        "one far_zone reserve per request admitted from memory"
    );
    for gauge in ["garmr_far_zone_open", "garmr_far_zone_claims"] {
        assert!(metric(&metrics, gauge).is_some(), "{gauge}: {metrics}");
    }
    assert_eq!(
        metric(&metrics, "garmr_budget_claim_failures_total"),
        Some(0.0),
        "{metrics}"
    );
    assert_eq!(rows.len(), sent, "every request settled");
    assert!(
        rows.iter()
            .all(|row| *row == metered("anthropic", ANTHROPIC_INPUT, ANTHROPIC_OUTPUT)),
        "{rows:?}"
    );
    let log = std::fs::read_to_string(&gateway_log).expect("log");
    assert!(log.contains("two_zone_strict is on"), "{log}");
    assert!(gateway_exit.success(), "gateway exit: {gateway_exit:?}");
    assert!(stub_exit.success(), "stub exit: {stub_exit:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[sqlx::test]
async fn with_two_zone_strict_off_the_real_binary_admits_nothing_from_memory(pool: PgPool) {
    if !python3_available() {
        return;
    }
    // Arrange: the same gateway, seed and 1 s resync as the test above,
    // with the switch left at its default (off).
    let dir = scratch_dir();
    let (stub, stub_port) = spawn_stub(&dir.join("stub.log"), &[]);
    let key = GeneratedKey::generate().expect("key");
    let gateway_port = free_port();
    let metrics_port = free_port();
    let config = write_config(&dir, stub_port, gateway_port, &seed(&key));
    let mut text = std::fs::read_to_string(&config).expect("config");
    text.push_str(&format!(
        "spend_resync_interval_ms = 1000\n\n\
         [metrics]\nlisten_addr = \"127.0.0.1:{metrics_port}\"\n"
    ));
    std::fs::write(&config, text).expect("config written");
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(&pool)
        .await
        .expect("database name");
    let gateway_log = dir.join("gateway.log");
    let gateway = spawn_gateway(&config, &database_url(&database), &gateway_log);
    let client = reqwest::Client::new();
    wait_healthy(&client, gateway_port, &gateway_log).await;

    // Act: requests for longer than the switch on needs to admit from
    // memory (two intervals to open, one more to claim).
    let until = Instant::now() + Duration::from_secs(5);
    let mut sent = 0;
    while Instant::now() < until {
        send_messages(&client, gateway_port, key.key(), false).await;
        sent += 1;
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let rows = settles(&pool, sent).await;
    let metrics = client
        .get(format!("http://127.0.0.1:{metrics_port}/metrics"))
        .send()
        .await
        .expect("metrics answer")
        .text()
        .await
        .expect("metrics text");
    let (reserves, far_reserves): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE 'far_zone' = ANY (flags))
         FROM ledger_entries WHERE kind = 'reserve'",
    )
    .fetch_one(&pool)
    .await
    .expect("ledger readable");
    let claims: i64 = sqlx::query_scalar("SELECT count(*) FROM budget_claims")
        .fetch_one(&pool)
        .await
        .expect("claims readable");
    let gateway_exit = gateway.terminate();
    let stub_exit = stub.terminate();

    // Assert: every request reserved in Postgres, none from memory, no
    // claim ever written, and no far zone on /metrics or in the banner.
    assert_eq!(rows.len(), sent, "every request settled");
    assert_eq!(
        reserves,
        i64::try_from(sent).expect("small"),
        "one Postgres reserve per request"
    );
    assert_eq!(far_reserves, 0, "nothing admitted from memory");
    assert_eq!(claims, 0, "no budget claim written");
    assert!(!metrics.contains("garmr_far_zone"), "{metrics}");
    assert!(!metrics.contains("garmr_budget_claim"), "{metrics}");
    let log = std::fs::read_to_string(&gateway_log).expect("log");
    assert!(log.contains("two_zone_strict off"), "{log}");
    assert!(!log.contains("two_zone_strict is on"), "{log}");
    assert!(gateway_exit.success(), "gateway exit: {gateway_exit:?}");
    assert!(stub_exit.success(), "stub exit: {stub_exit:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stub_sends_a_chat_usage_chunk_only_when_include_usage_is_true() {
    if !python3_available() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port) = spawn_stub(&dir.join("stub.log"), &[]);
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    let body = |include_usage: bool| {
        json!({
            "model": "gpt-6-astra",
            "stream": true,
            "stream_options": {"include_usage": include_usage},
            "messages": [{"role": "user", "content": "hi"}],
        })
    };

    // Act
    let with_usage = client.post(&url).json(&body(true)).send().await.unwrap();
    let with_usage_type = with_usage.headers()["content-type"].clone();
    let with_usage = with_usage.text().await.unwrap();
    let without = client.post(&url).json(&body(false)).send().await.unwrap();
    let without = without.text().await.unwrap();
    stub.terminate();

    // Assert
    assert!(
        with_usage_type
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert!(with_usage.contains(r#""completion_tokens": 5"#));
    assert!(with_usage.trim_end().ends_with("data: [DONE]"));
    assert!(!without.contains("completion_tokens"));
    assert!(without.trim_end().ends_with("data: [DONE]"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stub_sends_anthropic_usage_in_message_start_and_message_delta() {
    if !python3_available() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port) = spawn_stub(&dir.join("stub.log"), &[]);
    let client = reqwest::Client::new();

    // Act
    let text = client
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .json(&json!({
            "model": "claude-opus-5-5",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}],
        }))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    stub.terminate();

    // Assert
    let events: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).expect("event JSON"))
        .collect();
    let start = events.first().expect("events");
    assert_eq!(start["type"], "message_start");
    assert_eq!(start["message"]["model"], "claude-opus-5-5");
    assert_eq!(start["message"]["usage"]["input_tokens"], ANTHROPIC_INPUT);
    assert_eq!(start["message"]["usage"]["output_tokens"], 1);
    let delta = events
        .iter()
        .find(|event| event["type"] == "message_delta")
        .expect("message_delta");
    assert_eq!(delta["usage"]["output_tokens"], ANTHROPIC_OUTPUT);
    assert_eq!(events.last().unwrap()["type"], "message_stop");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stub_waits_delay_ms_before_answering() {
    if !python3_available() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port) = spawn_stub(&dir.join("stub.log"), &["--delay-ms", "200"]);
    let client = reqwest::Client::new();
    let started = Instant::now();

    // Act
    let status = client
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .json(&json!({"model": "claude-opus-5-5", "max_tokens": 8, "messages": []}))
        .send()
        .await
        .unwrap()
        .status();
    let elapsed = started.elapsed();
    stub.terminate();

    // Assert
    assert_eq!(status, 200);
    assert!(elapsed >= Duration::from_millis(200), "took {elapsed:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn stub_refuses_a_body_that_is_not_json_and_an_unknown_path() {
    if !python3_available() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port) = spawn_stub(&dir.join("stub.log"), &[]);
    let client = reqwest::Client::new();

    // Act
    let bad_body = client
        .post(format!("http://127.0.0.1:{port}/v1/messages"))
        .body("not json")
        .send()
        .await
        .unwrap()
        .status();
    let unknown = client
        .post(format!("http://127.0.0.1:{port}/v1/embeddings"))
        .body("{}")
        .send()
        .await
        .unwrap()
        .status();
    stub.terminate();

    // Assert
    assert_eq!(bad_body, 400);
    assert_eq!(unknown, 404);
    let _ = std::fs::remove_dir_all(&dir);
}
