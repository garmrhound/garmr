//! The stub's `--scenario` and `--truth` (the gateway audit's provider,
//! `docs/audit.md`): usage that follows from each request, the true cost of
//! each answer in a side file, and today's fixed counts unchanged without
//! them. The arithmetic is pinned with a scenario file of the test's own;
//! the shipped one (`scripts/audit/scenarios.toml`) must load, and the
//! gateway must record each certain answer at exactly the truth's cost.

use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use garmr::keygen::GeneratedKey;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::harness::{
    database_url, free_port, python3_available, python3_reads_toml, scratch_dir, spawn_gateway,
    spawn_stub, stub_refusal, wait_healthy, write_config,
};

/// Every request below is this size: 1,000 prompt tokens at 4 bytes each.
const BODY_BYTES: usize = 4_000;
const MAX_TOKENS: u64 = 1_000;
const SETTLE_TIMEOUT: Duration = Duration::from_secs(15);
const SHIPPED_SCENARIOS: [&str; 4] = [
    "cache-heavy",
    "reasoning",
    "over-estimate",
    "no-final-usage",
];

/// Scenario rules of the test's own, so the expected counts below follow
/// from this file alone.
const TEST_SCENARIOS: &str = r#"
variants = 10
step_bytes = 400

[cache-heavy.anthropic_messages]
model = "claude-opus-5-5"
body_bytes = 4000
max_tokens = 1000
stream = "alternate"
bytes_per_token = 4
cache_read_percent = 60
cache_write_5m_percent = 20
cache_write_1h_percent = 10
output_percent = 25

[cache-heavy.openai_chat]
model = "gpt-6-astra"
body_bytes = 4000
max_tokens = 1000
stream = "alternate"
bytes_per_token = 4
cached_percent = 60
cache_write_percent = 20
output_percent = 25
reasoning_percent = 40

[reasoning.anthropic_messages]
model = "claude-opus-5-5"
body_bytes = 4000
max_tokens = 1000
stream = "alternate"
bytes_per_token = 4
output_percent = 50

[reasoning.openai_chat]
model = "gpt-6-astra"
body_bytes = 4000
max_tokens = 1000
stream = "alternate"
bytes_per_token = 4
output_percent = 80
reasoning_percent = 75

[over-estimate.anthropic_messages]
model = "claude-opus-5-5"
body_bytes = 4000
max_tokens = 1000
stream = "alternate"
estimate_percent = 120
output_percent = 50

[over-estimate.openai_chat]
model = "gpt-6-astra"
body_bytes = 4000
max_tokens = 1000
stream = "alternate"
estimate_percent = 120
output_percent = 50

[no-final-usage.anthropic_messages]
model = "claude-opus-5-5"
body_bytes = 4000
max_tokens = 1000
stream = "always"
bytes_per_token = 4
output_percent = 50
final_usage = false

[no-final-usage.openai_chat]
model = "gpt-6-astra"
body_bytes = 4000
max_tokens = 1000
stream = "always"
bytes_per_token = 4
output_percent = 50
final_usage = false
"#;

/// The stub on `scenario` from [`TEST_SCENARIOS`], writing its truth file
/// in `dir`.
fn spawn_scenario(dir: &Path, scenario: &str) -> (crate::harness::Running, u16, PathBuf) {
    let file = dir.join("scenarios.toml");
    std::fs::write(&file, TEST_SCENARIOS).expect("scenarios written");
    let truth = dir.join("truth.jsonl");
    let (stub, port) = spawn_stub(
        &dir.join("stub.log"),
        &[
            "--scenario",
            scenario,
            "--scenarios",
            file.to_str().expect("utf-8 path"),
            "--truth",
            truth.to_str().expect("utf-8 path"),
        ],
    );
    (stub, port, truth)
}

/// A JSON body of exactly `bytes` bytes: `head`, padding, `tail`.
fn padded(head: &str, tail: &str, bytes: usize) -> String {
    let pad = bytes - head.len() - tail.len();
    format!("{head}{}{tail}", "x".repeat(pad))
}

fn messages_body(model: &str, stream: bool, bytes: usize) -> String {
    let head = format!(
        r#"{{"model":"{model}","max_tokens":{MAX_TOKENS},"stream":{stream},"messages":[{{"role":"user","content":""#
    );
    padded(&head, r#""}]}"#, bytes)
}

fn chat_body(model: &str, stream: bool, bytes: usize) -> String {
    let options = if stream {
        r#","stream_options":{"include_usage":true}"#
    } else {
        ""
    };
    let head = format!(
        r#"{{"model":"{model}","max_completion_tokens":{MAX_TOKENS},"stream":{stream}{options},"messages":[{{"role":"user","content":""#
    );
    padded(&head, r#""}]}"#, bytes)
}

/// A response straight from the stub: its request ID and body text.
struct Answer {
    request_id: String,
    text: String,
}

async fn post(client: &reqwest::Client, url: &str, body: String, id_header: &str) -> Answer {
    let response = client
        .post(url)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
        .expect("stub answers");
    assert_eq!(response.status(), 200, "{url}");
    let request_id = response.headers()[id_header]
        .to_str()
        .expect("ASCII")
        .to_owned();
    Answer {
        request_id,
        text: response.text().await.expect("body"),
    }
}

async fn messages(client: &reqwest::Client, port: u16, stream: bool) -> Answer {
    let url = format!("http://127.0.0.1:{port}/v1/messages");
    let body = messages_body("claude-opus-5-5", stream, BODY_BYTES);
    post(client, &url, body, "request-id").await
}

async fn chat(client: &reqwest::Client, port: u16, stream: bool) -> Answer {
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");
    let body = chat_body("gpt-6-astra", stream, BODY_BYTES);
    post(client, &url, body, "x-request-id").await
}

/// The `data:` payloads of a stream, `[DONE]` left out.
fn events(text: &str) -> Vec<Value> {
    text.lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).expect("event JSON"))
        .collect()
}

/// The truth file's line for `request_id`.
fn truth_for(truth: &Path, request_id: &str) -> Value {
    let text = std::fs::read_to_string(truth).expect("truth file");
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("truth JSON"))
        .find(|line| line["request_id"] == request_id)
        .unwrap_or_else(|| panic!("no truth line for {request_id}:\n{text}"))
}

/// Exact micro-dollars from a decimal USD string with at most six places.
fn micros(usd: &str) -> i64 {
    let (whole, fraction) = usd.split_once('.').unwrap_or((usd, ""));
    assert!(fraction.len() <= 6, "{usd} is not a whole number of micros");
    let fraction = format!("{fraction:0<6}");
    whole.parse::<i64>().expect("whole") * 1_000_000 + fraction.parse::<i64>().expect("fraction")
}

fn anthropic_cache_heavy() -> Value {
    json!({
        "input_tokens": 100,
        "cache_creation_input_tokens": 300,
        "cache_read_input_tokens": 600,
        "cache_creation": {"ephemeral_5m_input_tokens": 200, "ephemeral_1h_input_tokens": 100},
        "output_tokens": 250,
        "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
        "service_tier": "standard",
        "inference_geo": "global",
        "speed": "standard",
    })
}

fn chat_cache_heavy() -> Value {
    json!({
        "prompt_tokens": 1000,
        "completion_tokens": 250,
        "total_tokens": 1250,
        "prompt_tokens_details": {"cached_tokens": 600, "cache_write_tokens": 200, "audio_tokens": 0},
        "completion_tokens_details": {
            "reasoning_tokens": 100,
            "audio_tokens": 0,
            "accepted_prediction_tokens": 0,
            "rejected_prediction_tokens": 0,
        },
    })
}

#[tokio::test]
async fn without_a_scenario_the_stub_reports_todays_fixed_usage() {
    if !python3_available() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port) = spawn_stub(&dir.join("stub.log"), &[]);
    let client = reqwest::Client::new();

    // Act
    let messages = messages(&client, port, false).await;
    let chat = chat(&client, port, false).await;
    stub.terminate();

    // Assert: the shapes the first-run check and the bench were built on.
    let messages: Value = serde_json::from_str(&messages.text).expect("JSON");
    assert_eq!(
        messages["usage"],
        json!({
            "input_tokens": 12,
            "cache_creation_input_tokens": 0,
            "cache_read_input_tokens": 0,
            "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": 0},
            "output_tokens": 7,
            "server_tool_use": {"web_search_requests": 0, "web_fetch_requests": 0},
            "service_tier": "standard",
        })
    );
    let chat: Value = serde_json::from_str(&chat.text).expect("JSON");
    assert_eq!(
        chat["usage"],
        json!({
            "prompt_tokens": 11,
            "completion_tokens": 5,
            "total_tokens": 16,
            "prompt_tokens_details": {"cached_tokens": 0, "audio_tokens": 0},
            "completion_tokens_details": {
                "reasoning_tokens": 0,
                "audio_tokens": 0,
                "accepted_prediction_tokens": 0,
                "rejected_prediction_tokens": 0,
            },
        })
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cache_heavy_reports_cache_reads_and_writes_and_records_each_true_cost() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port, truth) = spawn_scenario(&dir, "cache-heavy");
    let client = reqwest::Client::new();

    // Act
    let messages = messages(&client, port, false).await;
    let chat = chat(&client, port, false).await;
    stub.terminate();

    // Assert: 1,000 prompt tokens split 60/20/10 and the rest uncached, a
    // quarter of max_tokens out, the region and speed reported...
    let body: Value = serde_json::from_str(&messages.text).expect("JSON");
    assert_eq!(body["usage"], anthropic_cache_heavy());
    let line = truth_for(&truth, &messages.request_id);
    assert_eq!(line["usage"], anthropic_cache_heavy());
    assert_eq!(line["scenario"], "cache-heavy");
    assert_eq!(line["format"], "anthropic_messages");
    assert_eq!(line["model"], "claude-opus-5-5");
    assert_eq!(line["stream"], false);
    assert_eq!(line["final_usage"], true);
    assert_eq!(line["body_bytes"], BODY_BYTES);
    // ...at Opus 5.5's catalog rates: 100 × $4 + 200 × $5 + 100 × $8 +
    // 600 × $0.20 + 250 × $20 per million...
    assert_eq!(line["cost_usd"], "0.00732");
    assert_eq!(line["catalog_version"], "2026-11-05");
    // ...and OpenAI's cached and written tokens inside prompt_tokens, at
    // GPT-6 Astra's default tier: 200 × $10 + 600 × $1 + 200 × $12.50 +
    // 250 × $50 per million.
    let body: Value = serde_json::from_str(&chat.text).expect("JSON");
    assert_eq!(body["usage"], chat_cache_heavy());
    assert_eq!(body["service_tier"], "default");
    let line = truth_for(&truth, &chat.request_id);
    assert_eq!(line["usage"], chat_cache_heavy());
    assert_eq!(line["format"], "openai_chat");
    assert_eq!(line["cost_usd"], "0.0176");
    assert_eq!(line["catalog_version"], "2026-11-07");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn cache_heavy_streams_carry_the_same_counts_as_json() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port, truth) = spawn_scenario(&dir, "cache-heavy");
    let client = reqwest::Client::new();

    // Act
    let messages = messages(&client, port, true).await;
    let chat = chat(&client, port, true).await;
    stub.terminate();

    // Assert: message_start has the prompt's counts and one output token,
    // message_delta the final cumulative counts...
    let events_seen = events(&messages.text);
    let start = &events_seen[0]["message"]["usage"];
    assert_eq!(start["cache_read_input_tokens"], 600);
    assert_eq!(start["cache_creation"]["ephemeral_1h_input_tokens"], 100);
    assert_eq!(start["inference_geo"], "global");
    assert_eq!(start["output_tokens"], 1);
    let delta = events_seen
        .iter()
        .find(|event| event["type"] == "message_delta")
        .expect("message_delta");
    assert_eq!(delta["usage"]["output_tokens"], 250);
    assert_eq!(delta["usage"]["cache_creation_input_tokens"], 300);
    assert_eq!(truth_for(&truth, &messages.request_id)["stream"], true);
    // ...and the chat stream ends with the usage chunk.
    let chunks = events(&chat.text);
    assert_eq!(chunks.last().expect("chunks")["usage"], chat_cache_heavy());
    assert!(chat.text.trim_end().ends_with("data: [DONE]"));
    assert_eq!(truth_for(&truth, &chat.request_id)["cost_usd"], "0.0176");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reasoning_reports_reasoning_tokens_inside_completion_tokens() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port, truth) = spawn_scenario(&dir, "reasoning");
    let client = reqwest::Client::new();

    // Act
    let chat = chat(&client, port, false).await;
    let messages = messages(&client, port, false).await;
    stub.terminate();

    // Assert: 800 out (80% of the cap), 600 of them reasoning, no cache.
    let body: Value = serde_json::from_str(&chat.text).expect("JSON");
    let usage = &body["usage"];
    assert_eq!(usage["prompt_tokens"], 1000);
    assert_eq!(usage["completion_tokens"], 800);
    assert_eq!(usage["total_tokens"], 1800);
    assert_eq!(usage["completion_tokens_details"]["reasoning_tokens"], 600);
    assert_eq!(
        usage["prompt_tokens_details"],
        json!({"cached_tokens": 0, "audio_tokens": 0})
    );
    // 1,000 × $10 + 800 × $50 per million: reasoning is not counted twice.
    assert_eq!(truth_for(&truth, &chat.request_id)["cost_usd"], "0.05");
    // Anthropic's are ordinary counts: 1,000 in, 500 out.
    let body: Value = serde_json::from_str(&messages.text).expect("JSON");
    assert_eq!(body["usage"]["input_tokens"], 1000);
    assert_eq!(body["usage"]["output_tokens"], 500);
    assert_eq!(truth_for(&truth, &messages.request_id)["cost_usd"], "0.014");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn over_estimate_reports_input_at_120_percent_of_bytes_over_three() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port, truth) = spawn_scenario(&dir, "over-estimate");
    let client = reqwest::Client::new();

    // Act
    let messages = messages(&client, port, false).await;
    let chat = chat(&client, port, false).await;
    stub.terminate();

    // Assert: 4,000 bytes ÷ 3 is 1,334 tokens; 120% is 1,600.8, which is
    // rounded up to 1,610 (every count is a multiple of 10).
    let body: Value = serde_json::from_str(&messages.text).expect("JSON");
    assert_eq!(body["usage"]["input_tokens"], 1610);
    assert_eq!(body["usage"]["cache_read_input_tokens"], 0);
    assert_eq!(
        truth_for(&truth, &messages.request_id)["cost_usd"],
        "0.01644"
    );
    let body: Value = serde_json::from_str(&chat.text).expect("JSON");
    assert_eq!(body["usage"]["prompt_tokens"], 1610);
    assert_eq!(truth_for(&truth, &chat.request_id)["cost_usd"], "0.0411");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn no_final_usage_streams_leave_out_the_final_counts_but_record_them_as_truth() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let (stub, port, truth) = spawn_scenario(&dir, "no-final-usage");
    let client = reqwest::Client::new();

    // Act
    let messages = messages(&client, port, true).await;
    let chat = chat(&client, port, true).await;
    stub.terminate();

    // Assert: Anthropic's message_delta comes, with no usage in it...
    let events_seen = events(&messages.text);
    assert_eq!(events_seen[0]["message"]["usage"]["input_tokens"], 1000);
    assert_eq!(events_seen[0]["message"]["usage"]["output_tokens"], 1);
    let delta = events_seen
        .iter()
        .find(|event| event["type"] == "message_delta")
        .expect("message_delta");
    assert!(delta.get("usage").is_none(), "{delta}");
    assert_eq!(events_seen.last().expect("events")["type"], "message_stop");
    let line = truth_for(&truth, &messages.request_id);
    assert_eq!(line["final_usage"], false);
    assert_eq!(line["usage"]["output_tokens"], 500);
    assert_eq!(line["cost_usd"], "0.014");
    // ...and OpenAI's stream ends without its usage chunk, though asked.
    assert!(!chat.text.contains("prompt_tokens"), "{}", chat.text);
    assert!(chat.text.trim_end().ends_with("data: [DONE]"));
    let line = truth_for(&truth, &chat.request_id);
    assert_eq!(line["final_usage"], false);
    assert_eq!(line["cost_usd"], "0.035");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn every_shipped_scenario_loads() {
    if !python3_reads_toml() {
        return;
    }
    for scenario in SHIPPED_SCENARIOS {
        // Arrange
        let dir = scratch_dir();

        // Act: it starts only if the scenario file is valid for it.
        let (stub, _port) = spawn_stub(&dir.join("stub.log"), &["--scenario", scenario]);

        // Assert
        assert!(stub.terminate().success(), "{scenario}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn the_stub_refuses_an_unknown_scenario_and_a_truth_file_without_one() {
    if !python3_reads_toml() {
        return;
    }
    // Act
    let (unknown, unknown_err) = stub_refusal(&["--scenario", "no-such-scenario"]);
    let (lonely, lonely_err) = stub_refusal(&["--truth", "unused.jsonl"]);

    // Assert
    assert_eq!(unknown.code(), Some(2), "{unknown_err}");
    assert!(unknown_err.contains("no-such-scenario"), "{unknown_err}");
    assert_eq!(lonely.code(), Some(2), "{lonely_err}");
    assert!(lonely_err.contains("--scenario"), "{lonely_err}");
}

/// Writes `text` as a scenario file in a fresh directory; returns both.
fn scenario_file(text: &str) -> (PathBuf, PathBuf) {
    let dir = scratch_dir();
    let file = dir.join("scenarios.toml");
    std::fs::write(&file, text).expect("scenarios written");
    (dir, file)
}

#[test]
fn the_stub_refuses_a_scenario_whose_rates_could_split_a_micro_dollar() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: Opus 5's 5-minute write is $6.25 per million, so 10 tokens
    // cost 62.5 micro-dollars and a true cost could fall between two.
    let (dir, file) =
        scenario_file(&TEST_SCENARIOS.replacen("claude-opus-5-5", "claude-opus-5", 1));

    // Act
    let (status, stderr) = stub_refusal(&[
        "--scenario",
        "cache-heavy",
        "--scenarios",
        file.to_str().expect("utf-8 path"),
    ]);

    // Assert
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("claude-opus-5"), "{stderr}");
    assert!(stderr.contains("cache_write_5m"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_stub_refuses_a_scenario_without_a_table_for_each_format() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: cache-heavy without its openai_chat table.
    let (head, _) = TEST_SCENARIOS
        .split_once("[cache-heavy.openai_chat]")
        .expect("the test file has the table");
    let (dir, file) = scenario_file(head);

    // Act
    let (status, stderr) = stub_refusal(&[
        "--scenario",
        "cache-heavy",
        "--scenarios",
        file.to_str().expect("utf-8 path"),
    ]);

    // Assert
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("openai_chat"), "{stderr}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bytes_per_token_is_a_whole_number_of_at_least_one_not_a_percentage() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let reasoning = "[reasoning.anthropic_messages]\nmodel = \"claude-opus-5-5\"\n\
        body_bytes = 4000\nmax_tokens = 1000\nstream = \"alternate\"\nbytes_per_token = 4\n";
    let zero = TEST_SCENARIOS.replacen(reasoning, &reasoning.replace("= 4\n", "= 0\n"), 1);
    let large = TEST_SCENARIOS.replacen(reasoning, &reasoning.replace("= 4\n", "= 200\n"), 1);
    assert_ne!(zero, TEST_SCENARIOS, "the test file has the table");
    let (zero_dir, zero_file) = scenario_file(&zero);
    let (large_dir, large_file) = scenario_file(&large);

    // Act
    let (status, stderr) = stub_refusal(&[
        "--scenario",
        "reasoning",
        "--scenarios",
        zero_file.to_str().expect("utf-8 path"),
    ]);
    let (stub, _port) = spawn_stub(
        &large_dir.join("stub.log"),
        &[
            "--scenario",
            "reasoning",
            "--scenarios",
            large_file.to_str().expect("utf-8 path"),
        ],
    );

    // Assert: 0 is refused with what it must be; 200 bytes a token starts.
    assert_eq!(status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("bytes_per_token must be a whole number of at least 1"),
        "{stderr}"
    );
    assert!(stub.terminate().success());
    let _ = std::fs::remove_dir_all(&zero_dir);
    let _ = std::fs::remove_dir_all(&large_dir);
}

#[tokio::test]
async fn the_truth_file_starts_afresh_each_time_the_stub_starts() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: a line left over from an earlier run.
    let dir = scratch_dir();
    std::fs::write(dir.join("truth.jsonl"), "{\"request_id\": \"req_stale\"}\n")
        .expect("stale truth written");
    let (stub, port, truth) = spawn_scenario(&dir, "reasoning");
    let client = reqwest::Client::new();

    // Act
    let answer = messages(&client, port, false).await;
    stub.terminate();

    // Assert
    let lines = std::fs::read_to_string(&truth).expect("truth file");
    assert_eq!(lines.lines().count(), 1, "{lines}");
    assert!(!lines.contains("req_stale"), "{lines}");
    truth_for(&truth, &answer.request_id);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_chat_stream_that_did_not_ask_for_usage_is_recorded_without_its_final_usage() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: streamed, with no stream_options.
    let dir = scratch_dir();
    let (stub, port, truth) = spawn_scenario(&dir, "reasoning");
    let client = reqwest::Client::new();
    let head = format!(
        r#"{{"model":"gpt-6-astra","max_completion_tokens":{MAX_TOKENS},"stream":true,"messages":[{{"role":"user","content":""#
    );
    let url = format!("http://127.0.0.1:{port}/v1/chat/completions");

    // Act
    let answer = post(
        &client,
        &url,
        padded(&head, r#""}]}"#, BODY_BYTES),
        "x-request-id",
    )
    .await;
    stub.terminate();

    // Assert: no usage chunk was sent, and the truth says so.
    assert!(!answer.text.contains("prompt_tokens"), "{}", answer.text);
    let line = truth_for(&truth, &answer.request_id);
    assert_eq!(line["stream"], true);
    assert_eq!(line["final_usage"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

// --- Through the gateway ---

/// One org, team, member and key, with a budget that never binds.
fn seed(key: &GeneratedKey) -> String {
    format!(
        r#"
[[orgs]]
slug = "audit"
name = "Audit"

[[teams]]
org = "audit"
slug = "core"
name = "Core"

[[members]]
org = "audit"
slug = "ana"
display_name = "Ana"

[[memberships]]
org = "audit"
team = "core"
member = "ana"

[[keys]]
org = "audit"
team = "core"
member = "ana"
label = "laptop"
key_sha256 = "{hash}"

[[budgets]]
org = "audit"
scope = "org"
period = "daily"
limit_usd = "1000.00"
effective_from = 2026-01-01T00:00:00Z

[[policies]]
org = "audit"
enforcement = "strict"
effective_from = 2026-01-01T00:00:00Z
"#,
        hash = key.sha256_hex()
    )
}

/// A settle entry, by the provider's request ID.
#[derive(Debug, sqlx::FromRow)]
struct Settle {
    upstream_request_id: Option<String>,
    amount_micros: i64,
    outcome: String,
    flags: Vec<String>,
}

async fn settles(pool: &PgPool, count: usize) -> Vec<Settle> {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let rows: Vec<Settle> = sqlx::query_as(
            "SELECT upstream_request_id, amount_micros, outcome, flags
             FROM ledger_entries WHERE kind = 'settle'",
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

/// The gateway on `pool`'s database in front of the stub on the shipped
/// `scenario`, with a key; and the truth file's path.
struct Audited {
    dir: PathBuf,
    stub: crate::harness::Running,
    gateway: crate::harness::Running,
    port: u16,
    key: GeneratedKey,
    truth: PathBuf,
}

async fn audited(pool: &PgPool, scenario: &str, client: &reqwest::Client) -> Audited {
    let dir = scratch_dir();
    let truth = dir.join("truth.jsonl");
    let (stub, stub_port) = spawn_stub(
        &dir.join("stub.log"),
        &[
            "--scenario",
            scenario,
            "--truth",
            truth.to_str().expect("utf-8"),
        ],
    );
    let key = GeneratedKey::generate().expect("key");
    let port = free_port();
    let config = write_config(&dir, stub_port, port, &seed(&key));
    let database: String = sqlx::query_scalar("SELECT current_database()")
        .fetch_one(pool)
        .await
        .expect("database name");
    let log = dir.join("gateway.log");
    let gateway = spawn_gateway(&config, &database_url(&database), &log);
    wait_healthy(client, port, &log).await;
    Audited {
        dir,
        stub,
        gateway,
        port,
        key,
        truth,
    }
}

/// Sends one request through the gateway; returns the provider's request ID.
async fn through(
    client: &reqwest::Client,
    audited: &Audited,
    chat_format: bool,
    stream: bool,
) -> String {
    let url = |path: &str| format!("http://127.0.0.1:{}{path}", audited.port);
    let (request, path, id_header) = if chat_format {
        let request = client
            .post(url("/v1/chat/completions"))
            .bearer_auth(audited.key.key())
            .body(chat_body("gpt-6-astra", stream, BODY_BYTES));
        (request, "/v1/chat/completions", "x-request-id")
    } else {
        let request = client
            .post(url("/v1/messages"))
            .header("x-api-key", audited.key.key())
            .header("anthropic-version", "2023-06-01")
            .body(messages_body("claude-opus-5-5", stream, BODY_BYTES));
        (request, "/v1/messages", "request-id")
    };
    let response = request
        .header("content-type", "application/json")
        .send()
        .await
        .expect("gateway answers");
    assert_eq!(response.status(), 200, "{path} stream={stream}");
    let id = response.headers()[id_header]
        .to_str()
        .expect("ASCII")
        .to_owned();
    response.text().await.expect("body");
    id
}

impl Audited {
    fn stop(self) {
        assert!(self.gateway.terminate().success(), "gateway exit");
        assert!(self.stub.terminate().success(), "stub exit");
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[sqlx::test]
async fn the_gateway_records_each_cache_heavy_answer_at_exactly_its_true_cost(pool: PgPool) {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let client = reqwest::Client::new();
    let audited = audited(&pool, "cache-heavy", &client).await;

    // Act: both formats, JSON and streamed.
    let mut ids = Vec::new();
    for (chat_format, stream) in [(false, false), (false, true), (true, false), (true, true)] {
        ids.push(through(&client, &audited, chat_format, stream).await);
    }
    let rows = settles(&pool, ids.len()).await;
    let truth: Vec<Value> = ids.iter().map(|id| truth_for(&audited.truth, id)).collect();
    audited.stop();

    // Assert: each settle is the truth's cost to the micro-dollar, unflagged.
    assert_eq!(rows.len(), ids.len());
    for (id, line) in ids.iter().zip(&truth) {
        let row = rows
            .iter()
            .find(|row| row.upstream_request_id.as_deref() == Some(id.as_str()))
            .unwrap_or_else(|| panic!("no settle for {id}: {rows:?}"));
        let expected = micros(line["cost_usd"].as_str().expect("cost"));
        assert_eq!(row.amount_micros, expected, "{id}: {line}");
        assert_eq!(row.outcome, "completed", "{id}");
        assert!(row.flags.is_empty(), "{id}: {:?}", row.flags);
    }
}

#[sqlx::test]
async fn the_gateway_flags_a_chat_stream_with_no_usage_chunk_and_charges_at_least_its_true_cost(
    pool: PgPool,
) {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let client = reqwest::Client::new();
    let audited = audited(&pool, "no-final-usage", &client).await;

    // Act
    let id = through(&client, &audited, true, true).await;
    let rows = settles(&pool, 1).await;
    let line = truth_for(&audited.truth, &id);
    audited.stop();

    // Assert
    let row = rows.first().expect("one settle");
    assert!(
        row.flags.iter().any(|flag| flag == "usage_uncertain"),
        "{row:?}"
    );
    assert!(
        row.amount_micros >= micros(line["cost_usd"].as_str().expect("cost")),
        "{row:?} against {line}"
    );
}

/// The gap the audit found (docs/audit.md): the SSE parser counts a
/// `message_delta` as the final counts even when it carries no usage, so
/// the stream settles `completed` at message_start's one output token.
/// Un-ignore with the fix.
#[ignore = "known gap, docs/audit.md: a message_delta without usage is not flagged"]
#[sqlx::test]
async fn the_gateway_flags_a_messages_stream_whose_delta_has_no_usage_and_charges_at_least_its_true_cost(
    pool: PgPool,
) {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let client = reqwest::Client::new();
    let audited = audited(&pool, "no-final-usage", &client).await;

    // Act
    let id = through(&client, &audited, false, true).await;
    let rows = settles(&pool, 1).await;
    let line = truth_for(&audited.truth, &id);
    audited.stop();

    // Assert
    let row = rows.first().expect("one settle");
    assert!(
        row.flags.iter().any(|flag| flag == "usage_uncertain"),
        "{row:?}"
    );
    assert!(
        row.amount_micros >= micros(line["cost_usd"].as_str().expect("cost")),
        "{row:?} against {line}"
    );
}
