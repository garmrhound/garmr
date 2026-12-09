//! `scripts/audit/dense_input.py` (handoff 10): the input estimate on dense
//! text beside a real token count. These tests run only the parts with no
//! network: its estimate must be admission's own for every sample, and its
//! report must read a results file. The count itself is a manual live check.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

use garmr::{
    budget::{RequestFacts, estimate::estimate},
    pricing::Limits,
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

fn run(args: &[&str], key: Option<&str>) -> Output {
    let mut command = Command::new("python3");
    command.arg("-I").arg(SCRIPT).args(args);
    command.env_remove("ANTHROPIC_API_KEY");
    if let Some(key) = key {
        command.env("ANTHROPIC_API_KEY", key);
    }
    command.output().expect("run dense_input.py")
}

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
