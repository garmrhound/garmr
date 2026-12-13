//! `scripts/audit/dense_input.py` (handoff 10): the input estimate on dense
//! text beside a real token count. Its estimate must be admission's own for
//! every sample, and its report must read a results file. The count is a
//! manual live check; here both counters (Anthropic's API and Claude on
//! Vertex AI) answer from a wiremock stub on loopback.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use garmr::{
    budget::{RequestFacts, estimate::estimate},
    pricing::Limits,
};

use serde_json::Value;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{header, method, path},
};

use crate::stub_upstream::harness::{python3_available, scratch_dir};

const SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/audit/dense_input.py");
const SAMPLES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/audit/dense-input");
const SAMPLE_NAMES: [&str; 5] = ["base64", "chinese", "english", "japanese", "korean"];

/// No clamp: every sample is far below any model's window.
const NO_CLAMP: Limits = Limits {
    context_window: u64::MAX,
    max_output: 64,
};

/// The variables the script reads, none inherited from the test's own
/// environment.
const SCRIPT_ENV: [&str; 7] = [
    "ANTHROPIC_API_KEY",
    "VERTEX_PROJECT",
    "VERTEX_LOCATION",
    "VERTEX_TOKEN",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "DENSE_INPUT_TEST_HOST",
    "CLOUDSDK_CONFIG",
];

fn run(args: &[&str], key: Option<&str>) -> Output {
    match key {
        Some(key) => run_with(args, &[("ANTHROPIC_API_KEY", key)]),
        None => run_with(args, &[]),
    }
}

fn run_with(args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut command = Command::new("python3");
    command.arg("-I").arg(SCRIPT).args(args);
    for name in SCRIPT_ENV {
        command.env_remove(name);
    }
    command.envs(env.iter().copied());
    command.output().expect("run dense_input.py")
}

/// Runs the script off the runtime's threads, so the stub keeps answering.
async fn run_async(args: Vec<String>, env: Vec<(String, String)>) -> Output {
    tokio::task::spawn_blocking(move || {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        run_with(&args, &env)
    })
    .await
    .expect("script task")
}

fn result_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .expect("results file")
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON line"))
        .collect()
}

const VERTEX_COUNT_PATH: &str = "/v1/projects/test-project/locations/global/publishers/anthropic/models/count-tokens:rawPredict";
const TEST_TOKEN: &str = "ya29.not-a-real-token";

fn stdout(output: &Output) -> String {
    String::from_utf8(output.stdout.clone()).expect("utf-8 stdout")
}

fn stderr(output: &Output) -> String {
    String::from_utf8(output.stderr.clone()).expect("utf-8 stderr")
}

/// The body as the script sends it compactly in UTF-8: serde_json's compact
/// form has the same length (it escapes the same characters, and key order
/// changes no length).
fn compact_utf8(name: &str) -> Vec<u8> {
    let path = Path::new(SAMPLES).join(format!("{name}.json"));
    let text = std::fs::read_to_string(path).expect("sample");
    let body: serde_json::Value = serde_json::from_str(&text).expect("sample is JSON");
    serde_json::to_vec(&body).expect("serialise")
}

/// The same body with every non-ASCII character escaped as Python's
/// `json.dumps` does by default: `\uXXXX` per UTF-16 unit.
fn escaped_len(utf8: &[u8]) -> usize {
    let text = std::str::from_utf8(utf8).expect("utf-8 body");
    text.chars()
        .map(|c| if c.is_ascii() { 1 } else { 6 * c.len_utf16() })
        .sum()
}

/// Admission's input estimate for this body at this length.
fn garmr_estimate(body: &[u8], len: usize) -> u64 {
    let facts = RequestFacts::parse(body).expect("a Messages body Garmr reads");
    assert!(!facts.external_input, "a sample sized from its own bytes");
    estimate(&facts, len, NO_CLAMP, 0).input_tokens
}

/// `| sample | encoding | bytes | estimate |` rows of the estimate table.
fn estimate_rows(table: &str) -> Vec<(String, String, usize, u64)> {
    table
        .lines()
        .skip(2)
        .map(|row| {
            let cells: Vec<&str> = row.trim_matches('|').split('|').map(str::trim).collect();
            (
                cells[0].to_owned(),
                cells[1].to_owned(),
                cells[2].parse().expect("bytes"),
                cells[3].parse().expect("estimate"),
            )
        })
        .collect()
}

#[test]
fn the_script_sizes_every_sample_as_admission_does_in_both_encodings() {
    if !python3_available() {
        return;
    }
    // Arrange
    let mut expected = Vec::new();
    for name in SAMPLE_NAMES {
        let body = compact_utf8(name);
        for (encoding, len) in [("utf8", body.len()), ("escaped", escaped_len(&body))] {
            expected.push((
                name.to_owned(),
                encoding.to_owned(),
                len,
                garmr_estimate(&body, len),
            ));
        }
    }

    // Act
    let output = run(&["estimate"], None);

    // Assert
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(estimate_rows(&stdout(&output)), expected);
}

#[test]
fn the_cjk_samples_are_dense_and_escaping_doubles_their_bytes() {
    // Arrange: the bodies the handoff asks for, CJK as raw UTF-8.
    let english = compact_utf8("english");

    // Act + Assert
    assert_eq!(escaped_len(&english), english.len(), "ASCII only");
    for name in ["chinese", "japanese", "korean"] {
        let body = compact_utf8(name);
        let escaped = escaped_len(&body);
        assert!(
            escaped > body.len() * 17 / 10,
            "{name}: {escaped} vs {}",
            body.len()
        );
    }
}

fn write_results(dir: &Path, lines: &[&str]) -> PathBuf {
    let path = dir.join("results.jsonl");
    std::fs::write(&path, lines.join("\n") + "\n").expect("results file");
    path
}

const HEADER: &str = r#"{"kind":"header","results_version":1,"date":"2026-12-09","model":"claude-opus-5-5","counter":"a test counter"}"#;

#[test]
fn the_report_gives_each_ratio_and_names_the_largest() {
    if !python3_available() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let results = write_results(
        &dir,
        &[
            HEADER,
            r#"{"sample":"english","encoding":"utf8","bytes":300,"estimate":100,"input_tokens":80}"#,
            r#"{"sample":"chinese","encoding":"utf8","bytes":300,"estimate":100,"input_tokens":150}"#,
            r#"{"sample":"chinese","encoding":"escaped","bytes":600,"estimate":200,"input_tokens":150}"#,
        ],
    );

    // Act
    let output = run(&["report", results.to_str().expect("path")], None);

    // Assert
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("Counted 2026-12-09 with a test counter for claude-opus-5-5."),
        "{text}"
    );
    assert!(
        text.contains("| english | utf8 | 300 | 100 | 80 | 0.800 |"),
        "{text}"
    );
    assert!(
        text.contains("| chinese | utf8 | 300 | 100 | 150 | 1.500 |"),
        "{text}"
    );
    assert!(
        text.contains("| chinese | escaped | 600 | 200 | 150 | 0.750 |"),
        "{text}"
    );
    assert!(
        text.ends_with("Largest: chinese (utf8), 1.500 times the estimate.\n"),
        "{text}"
    );
}

#[test]
fn the_report_refuses_a_file_without_its_header_or_counts() {
    if !python3_available() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let headless = write_results(
        &dir,
        &[r#"{"sample":"english","encoding":"utf8","bytes":3,"estimate":1,"input_tokens":1}"#],
    );
    let uncounted_dir = scratch_dir();
    let uncounted = write_results(
        &uncounted_dir,
        &[
            HEADER,
            r#"{"sample":"english","encoding":"utf8","bytes":3,"estimate":1}"#,
        ],
    );

    // Act
    let no_header = run(&["report", headless.to_str().expect("path")], None);
    let no_count = run(&["report", uncounted.to_str().expect("path")], None);

    // Assert
    assert_eq!(no_header.status.code(), Some(1));
    assert!(stderr(&no_header).contains("no version 1 header"));
    assert_eq!(no_count.status.code(), Some(1));
    assert!(stderr(&no_count).contains("no token count or estimate"));
}

#[test]
fn count_needs_a_key_and_never_overwrites_results() {
    if !python3_available() {
        return;
    }
    // Arrange: both refusals come before any request is sent.
    let dir = scratch_dir();
    let existing = write_results(&dir, &[HEADER]);
    let out = existing.to_str().expect("path");

    // Act
    let keyless = run(&["count", "--out", out], None);
    let overwrite = run(&["count", "--out", out], Some("sk-ant-not-a-real-key"));

    // Assert
    assert_eq!(keyless.status.code(), Some(1));
    assert!(stderr(&keyless).contains("count needs ANTHROPIC_API_KEY"));
    assert_eq!(overwrite.status.code(), Some(1));
    assert!(stderr(&overwrite).contains("exists: a second run is written to a new file"));
    assert!(
        !stderr(&overwrite).contains("sk-ant-"),
        "never echoes the key"
    );
    assert_eq!(
        std::fs::read_to_string(&existing).expect("results"),
        format!("{HEADER}\n")
    );
}

#[tokio::test]
async fn count_via_vertex_asks_vertex_count_tokens_and_records_the_counter() {
    if !python3_available() {
        return;
    }
    // Arrange: Vertex's documented request (the model in the body, a bearer
    // token, the counter's own URL), answered with a fixed count.
    let stub = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path(VERTEX_COUNT_PATH))
        .and(header(
            "authorization",
            format!("Bearer {TEST_TOKEN}").as_str(),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"input_tokens": 777})),
        )
        .expect(SAMPLE_NAMES.len() as u64)
        .mount(&stub)
        .await;
    let out = scratch_dir().join("vertex.jsonl");

    // Act
    let output = run_async(
        vec![
            "count".into(),
            "--via".into(),
            "vertex".into(),
            "--out".into(),
            out.to_str().expect("path").into(),
        ],
        vec![
            ("VERTEX_PROJECT".into(), "test-project".into()),
            ("VERTEX_TOKEN".into(), TEST_TOKEN.into()),
            ("DENSE_INPUT_TEST_HOST".into(), stub.uri()),
        ],
    )
    .await;

    // Assert
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!stdout(&output).contains(TEST_TOKEN) && !stderr(&output).contains(TEST_TOKEN));
    let lines = result_lines(&out);
    assert_eq!(lines[0]["via"], "vertex");
    assert!(
        lines[0]["counter"].as_str().expect("counter").starts_with(
            "Vertex AI's POST publishers/anthropic/models/count-tokens:rawPredict (location global)"
        ),
        "{}",
        lines[0]
    );
    assert_eq!(lines.len(), 1 + SAMPLE_NAMES.len() * 2);
    for line in &lines[1..] {
        assert_eq!(line["counter"], "vertex", "{line}");
        assert_eq!(line["input_tokens"], 777, "{line}");
    }
    for request in stub.received_requests().await.expect("recorded") {
        let body: Value = serde_json::from_slice(&request.body).expect("JSON body");
        assert_eq!(
            body["model"], "claude-opus-5-5",
            "the model is named in the body"
        );
        assert!(body["messages"].is_array());
        assert!(body.get("max_tokens").is_none(), "the prompt only: {body}");
    }
}

#[tokio::test]
async fn count_via_anthropic_records_its_counter_on_every_line() {
    if !python3_available() {
        return;
    }
    // Arrange
    let stub = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .and(header("x-api-key", "sk-ant-not-a-real-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"input_tokens": 41})),
        )
        .expect(SAMPLE_NAMES.len() as u64)
        .mount(&stub)
        .await;
    let out = scratch_dir().join("anthropic.jsonl");

    // Act
    let output = run_async(
        vec![
            "count".into(),
            "--out".into(),
            out.to_str().expect("path").into(),
        ],
        vec![
            ("ANTHROPIC_API_KEY".into(), "sk-ant-not-a-real-key".into()),
            ("DENSE_INPUT_TEST_HOST".into(), stub.uri()),
        ],
    )
    .await;

    // Assert
    assert!(output.status.success(), "{}", stderr(&output));
    let lines = result_lines(&out);
    assert_eq!(lines[0]["via"], "anthropic");
    for line in &lines[1..] {
        assert_eq!(line["counter"], "anthropic", "{line}");
        assert_eq!(line["input_tokens"], 41, "{line}");
    }
}

/// Runs `count` against a counter that redirects to a second server, and
/// returns the script's output and how many requests the second one saw.
async fn count_through_a_redirect(status: u16, via: &str) -> (Output, usize, PathBuf) {
    let elsewhere = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"input_tokens": 5})),
        )
        .mount(&elsewhere)
        .await;
    let stub = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(status)
                .insert_header("location", format!("{}/count", elsewhere.uri()).as_str()),
        )
        .mount(&stub)
        .await;
    let out = scratch_dir().join(format!("redirected-{via}-{status}.jsonl"));
    let mut env = vec![("DENSE_INPUT_TEST_HOST".to_string(), stub.uri())];
    if via == "vertex" {
        env.push(("VERTEX_PROJECT".into(), "test-project".into()));
        env.push(("VERTEX_TOKEN".into(), TEST_TOKEN.into()));
    } else {
        env.push(("ANTHROPIC_API_KEY".into(), "sk-ant-not-a-real-key".into()));
    }
    let output = run_async(
        vec![
            "count".into(),
            "--via".into(),
            via.into(),
            "--out".into(),
            out.to_str().expect("path").into(),
        ],
        env,
    )
    .await;
    let seen = elsewhere.received_requests().await.expect("recorded").len();
    (output, seen, out)
}

#[tokio::test]
async fn a_redirect_fails_the_count_and_never_carries_the_token_elsewhere() {
    if !python3_available() {
        return;
    }
    // Arrange: each redirect status urllib would follow, on both counters.
    let cases = [
        (302, "vertex", "Vertex count-tokens answered 302"),
        (301, "vertex", "Vertex count-tokens answered 301"),
        (303, "anthropic", "count_tokens answered 303"),
        (307, "anthropic", "count_tokens answered 307"),
    ];

    for (status, via, message) in cases {
        // Act
        let (output, seen, out) = count_through_a_redirect(status, via).await;

        // Assert
        assert_eq!(output.status.code(), Some(1), "{via} {status}");
        assert!(stderr(&output).contains(message), "{}", stderr(&output));
        assert_eq!(seen, 0, "{via} {status}: the second server saw a request");
        assert!(!out.exists(), "no partial results file");
    }
}

#[tokio::test]
async fn a_vertex_error_names_only_its_status() {
    if !python3_available() {
        return;
    }
    // Arrange: a refusal whose body echoes the token.
    let stub = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(400).set_body_string(format!("bad request from {TEST_TOKEN}")),
        )
        .mount(&stub)
        .await;
    let out = scratch_dir().join("refused.jsonl");

    // Act
    let output = run_async(
        vec![
            "count".into(),
            "--via".into(),
            "vertex".into(),
            "--out".into(),
            out.to_str().expect("path").into(),
        ],
        vec![
            ("VERTEX_PROJECT".into(), "test-project".into()),
            ("VERTEX_TOKEN".into(), TEST_TOKEN.into()),
            ("DENSE_INPUT_TEST_HOST".into(), stub.uri()),
        ],
    )
    .await;

    // Assert
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("Vertex count-tokens answered 400"),
        "{}",
        stderr(&output)
    );
    assert!(!stderr(&output).contains(TEST_TOKEN));
    assert!(!out.exists(), "no partial results file");
}

#[test]
fn count_via_vertex_needs_a_project_and_a_loopback_test_host() {
    if !python3_available() {
        return;
    }
    // Arrange: every refusal comes before any request is sent.
    let out = scratch_dir().join("never.jsonl");
    let out = out.to_str().expect("path");
    let args = ["count", "--via", "vertex", "--out", out];

    // Act
    let no_project = run_with(&args, &[("VERTEX_TOKEN", TEST_TOKEN)]);
    let bad_project = run_with(
        &args,
        &[("VERTEX_PROJECT", "a/../b"), ("VERTEX_TOKEN", TEST_TOKEN)],
    );
    let remote_host = run_with(
        &args,
        &[
            ("VERTEX_PROJECT", "test-project"),
            ("VERTEX_TOKEN", TEST_TOKEN),
            ("DENSE_INPUT_TEST_HOST", "https://example.com"),
        ],
    );

    // Assert
    assert_eq!(no_project.status.code(), Some(1));
    assert!(stderr(&no_project).contains("count --via vertex needs VERTEX_PROJECT"));
    assert_eq!(bad_project.status.code(), Some(1));
    assert!(stderr(&bad_project).contains("VERTEX_PROJECT must be"));
    assert_eq!(remote_host.status.code(), Some(1));
    assert!(stderr(&remote_host).contains("DENSE_INPUT_TEST_HOST must be http://127.0.0.1:<port>"));
    assert!(!Path::new(out).exists());
}
