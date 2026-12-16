//! The vocabulary freeze (milestone 4b, Task 9): a renamed input name is
//! read as an alias until Garmr 1.0 with one notice, a document that spells
//! one name both ways is refused, and output always uses the new names.
//!
//! One module per surface. A deprecation notice names the old spelling on
//! purpose, so the output scans skip it ([`is_deprecation_notice`]).

use std::{collections::HashMap, path::PathBuf, sync::LazyLock};

mod admin_api;
mod config;
mod gateway;
mod seed;

/// The admin API's test fixtures, shared with `admin_api`.
use crate::admin_api::fixtures;
/// The gateway test helpers, shared with the other integration tests.
use crate::common;

/// Everything the test binary logs at INFO or above, as JSON lines, from
/// any thread without a subscriber of its own (other modules' tests
/// included, under `cargo test`). One subscriber for the whole process,
/// because one per test would race with the others: tracing caches whether
/// a callsite is enabled from whichever thread first reaches it, and a
/// thread with no subscriber of its own caches "no". The only global
/// subscriber in the binary. Each test reads the lines of its own requests,
/// by request ID.
pub(crate) static LOG: LazyLock<fixtures::Captured> = LazyLock::new(|| {
    let captured = fixtures::Captured::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_max_level(tracing::Level::INFO)
        .with_writer(captured.clone())
        .finish();
    tracing::subscriber::set_global_default(subscriber)
        .expect("no other test in this binary sets a global subscriber");
    captured
});

/// Starts keeping the log. A test calls it before the requests whose lines
/// it reads.
pub(crate) fn watch_log() {
    LazyLock::force(&LOG);
}

/// Names renamed in the vocabulary freeze, as a scan for "output uses an old
/// name" looks for them. The last is the audit entry's key before
/// `changed_by`: quoted, so it is found as a JSON key and not as a word
/// ("actor" stays the request's actor type, milestone 6a).
const OLD_NAMES: [&str; 7] = [
    "per_developer",
    "on_unknown_model",
    "charge_reservation",
    "team_default_developer",
    "developer",
    "[upstream]",
    "\"actor\"",
];

/// Whether `line` is a deprecation notice: the one output allowed to name an
/// old spelling. Matches the notice text, and the structured log field.
fn is_deprecation_notice(line: &str) -> bool {
    line.contains("is deprecated") || line.contains("\"deprecated\":")
}

/// `text` without its deprecation notices.
fn without_notices(text: &str) -> String {
    text.lines()
        .filter(|line| !is_deprecation_notice(line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// The first old name `text` uses, ignoring deprecation notices.
fn old_name_in(text: &str) -> Option<&'static str> {
    let text = without_notices(text);
    OLD_NAMES.into_iter().find(|name| text.contains(name))
}

/// The `deprecated` field of each structured log line that has one.
fn logged_notices(stdout: &[u8]) -> Vec<String> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter_map(|entry| entry["fields"]["deprecated"].as_str().map(str::to_owned))
        .collect()
}

/// An environment of `pairs`, for the config's injected lookups.
fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + use<> {
    let map: HashMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    move |name| map.get(name).cloned()
}

/// A fresh, empty directory in the temp directory.
fn empty_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("garmr-aliases-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    dir
}

/// `text` written to `garmr.toml` in a fresh directory.
fn temp_file(text: &str) -> PathBuf {
    let path = empty_dir().join("garmr.toml");
    std::fs::write(&path, text).unwrap();
    path
}

#[test]
fn a_notice_is_recognised_by_its_text_or_its_log_field() {
    // Assert
    assert!(is_deprecation_notice(
        "  - [upstream] is deprecated: use a [[providers]] entry"
    ));
    assert!(is_deprecation_notice(
        r#"{"fields":{"message":"x","deprecated":"[upstream]"}}"#
    ));
    assert!(!is_deprecation_notice("listen 127.0.0.1:8080"));
}

#[test]
fn old_names_are_found_outside_notices_only() {
    // Arrange
    let text = "providers\n  - [upstream] is deprecated: use a [[providers]] entry\nper_developer";

    // Act + Assert
    assert_eq!(old_name_in(text), Some("per_developer"));
    assert_eq!(old_name_in("a\n[upstream] is deprecated\nb"), None);
}

#[test]
fn the_audit_entry_s_old_key_is_an_old_name_but_changed_by_is_not() {
    // Act + Assert
    assert_eq!(
        old_name_in(r#"{"actor":"seed","action":"org.create"}"#),
        Some("\"actor\"")
    );
    assert_eq!(old_name_in(r#"{"changed_by":"seed"}"#), None);
    assert_eq!(old_name_in("the request's actor type"), None);
}
