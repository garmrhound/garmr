//! `scripts/audit/audit.py report` and `compare` (`docs/audit.md`): the
//! verdicts the audit prints and writes into the doc, from results files of
//! the tests' own. Only Python runs here: no gateway, stub or database.

use std::{path::Path, process::Command};

use serde_json::{Value, json};

use crate::stub_upstream::harness::{python3_reads_toml, scratch_dir};

const AUDIT_SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/audit/audit.py");
const DOC_START: &str = "<!-- audit:results:start -->";
const DOC_END: &str = "<!-- audit:results:end -->";

fn header() -> Value {
    json!({
        "kind": "run", "results_version": 2, "date": "2026-11-16", "commit": "0123456789ab",
        "machine": "Test machine, 4 cores", "postgres": "17", "python": "3.11",
        "burst": 200, "steady": 1000, "concurrency": 16, "members": 10,
        "catalogs": {"anthropic": "2026-11-05", "openai": "2026-11-07"},
    })
}

/// A burst that a hard cap held: 25 of 200 admitted, counted and true
/// spend both $0.4532, none charged below its true cost.
fn burst(strategy: &str) -> Value {
    json!({
        "scenario": "cache-heavy", "strategy": strategy, "format": "messages", "kind": "burst",
        "requests": 200, "admitted": 25, "refused": 175, "failed": 0, "busy_retried": 0,
        "cap_micros": 1_000_000, "spent_micros": 453_200, "recorded": 25, "unjoined": 0,
        "largest_charge_micros": 19_000, "true_usd": "0.4532", "largest_true_usd": "0.019",
        "below_true": 0, "uncertain": 0,
    })
}

/// A steady load recorded at exactly its true cost.
fn steady(strategy: &str) -> Value {
    json!({
        "scenario": "cache-heavy", "strategy": strategy, "format": "messages", "kind": "steady",
        "requests": 1000, "admitted": 1000, "refused": 0, "failed": 0, "busy_retried": 0,
        "joined": 1000, "unjoined": 0, "recorded_micros": 18_000_000, "true_usd": "18",
        "exact": 1000, "lowest_ratio": "1", "highest_ratio": "1", "uncertain": 0,
        "uncertain_recorded_micros": 0, "uncertain_true_usd": "0", "charged_below_true": 0,
        "flags": [],
    })
}

fn ledger(strategy: &str) -> Value {
    json!({
        "scenario": "cache-heavy", "strategy": strategy, "kind": "ledger",
        "admitted": 1025, "settles": 1025, "unsettled_holds": 0, "mismatched_counters": 0,
    })
}

/// A run in which every criterion is met.
fn clean_run() -> Vec<Value> {
    let mut lines = vec![header()];
    for strategy in ["strict", "loose"] {
        lines.extend([burst(strategy), steady(strategy), ledger(strategy)]);
    }
    lines
}

/// The line of `kind` under `strategy` in `lines`, to change.
fn line<'a>(lines: &'a mut [Value], kind: &str, strategy: &str) -> &'a mut Value {
    lines
        .iter_mut()
        .find(|line| line["kind"] == kind && line["strategy"] == strategy)
        .expect("the run has the line")
}

fn write_results(dir: &Path, name: &str, lines: &[Value]) -> String {
    let path = dir.join(name);
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(&path, text).expect("results written");
    path.to_str().expect("utf-8 path").to_owned()
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn audit(args: &[&str]) -> Ran {
    let output = Command::new("python3")
        .arg("-I")
        .arg(AUDIT_SCRIPT)
        .args(args)
        .output()
        .expect("python3 runs");
    Ran {
        code: output.status.code(),
        stdout: String::from_utf8(output.stdout).expect("utf-8 stdout"),
        stderr: String::from_utf8(output.stderr).expect("utf-8 stderr"),
    }
}

fn report(lines: &[Value]) -> Ran {
    let dir = scratch_dir();
    let results = write_results(&dir, "results.jsonl", lines);
    let ran = audit(&["report", &results]);
    let _ = std::fs::remove_dir_all(&dir);
    ran
}

/// The table row that starts with `start`.
fn row<'a>(stdout: &'a str, start: &str) -> &'a str {
    stdout
        .lines()
        .find(|line| line.starts_with(start))
        .unwrap_or_else(|| panic!("no row starting {start:?} in:\n{stdout}"))
}

/// The acceptance line that starts with `start`.
fn criterion<'a>(stdout: &'a str, start: &str) -> &'a str {
    row(stdout, &format!("- **{start}"))
}

#[test]
fn a_clean_run_meets_every_criterion() {
    if !python3_reads_toml() {
        return;
    }
    // Act
    let ran = report(&clean_run());

    // Assert: dollars to four places, counted and true spend side by side.
    assert_eq!(ran.code, Some(0), "{}{}", ran.stdout, ran.stderr);
    let strict = row(&ran.stdout, "| cache-heavy | messages | strict | 25 |");
    assert!(
        strict.contains("| 0.4532 | 0.453x | 0.4532 | 0.453x | 0 |"),
        "{strict}"
    );
    assert!(strict.ends_with("| yes |"), "{strict}");
    assert!(row(&ran.stdout, "| cache-heavy | messages | loose | 25 |").ends_with("| reported |"));
    assert!(criterion(&ran.stdout, "Hard cap").contains(":** met."));
}

#[test]
fn a_strict_burst_whose_true_spend_passes_the_bound_is_not_met_though_its_counter_is_under_it() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: counted at half the cap, really 1.116 times it.
    let mut lines = clean_run();
    let burst = line(&mut lines, "burst", "strict");
    burst["spent_micros"] = json!(517_000);
    burst["true_usd"] = json!("1.116");

    // Act
    let ran = report(&lines);

    // Assert
    assert_eq!(ran.code, Some(2), "{}{}", ran.stdout, ran.stderr);
    let strict = row(&ran.stdout, "| cache-heavy | messages | strict | 25 |");
    assert!(strict.contains("| 0.517x | 1.1160 | 1.116x |"), "{strict}");
    assert!(strict.ends_with("| NO |"), "{strict}");
    let hard_cap = criterion(&ran.stdout, "Hard cap");
    assert!(hard_cap.contains("NOT met"), "{hard_cap}");
    assert!(hard_cap.contains("1.116x"), "{hard_cap}");
}

#[test]
fn a_strict_burst_with_a_request_charged_below_its_true_cost_is_not_met() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: within the bound, but the counter understates what was spent.
    let mut lines = clean_run();
    let burst = line(&mut lines, "burst", "strict");
    burst["below_true"] = json!(3);
    burst["true_usd"] = json!("0.5");

    // Act
    let ran = report(&lines);

    // Assert
    assert_eq!(ran.code, Some(2), "{}{}", ran.stdout, ran.stderr);
    let strict = row(&ran.stdout, "| cache-heavy | messages | strict | 25 |");
    assert!(strict.ends_with("| 3 | 1.050x | NO |"), "{strict}");
    assert!(criterion(&ran.stdout, "Hard cap").contains("NOT met"));
}

#[test]
fn a_strict_burst_with_a_failed_request_is_not_met_in_the_table_or_the_acceptance() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let mut lines = clean_run();
    let burst = line(&mut lines, "burst", "strict");
    burst["failed"] = json!(1);
    burst["refused"] = json!(174);

    // Act
    let ran = report(&lines);

    // Assert: the table and the acceptance line agree.
    assert_eq!(ran.code, Some(2), "{}{}", ran.stdout, ran.stderr);
    assert!(row(&ran.stdout, "| cache-heavy | messages | strict | 25 |").ends_with("| NO |"));
    assert!(criterion(&ran.stdout, "Hard cap").contains("NOT met"));
}

#[test]
fn a_steady_load_with_a_refused_request_is_not_met() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: the steady caps never bind, so a refusal is a bug (a leaked
    // hold, say), though the other 999 were exact.
    let mut lines = clean_run();
    let steady = line(&mut lines, "steady", "strict");
    steady["admitted"] = json!(999);
    steady["refused"] = json!(1);
    steady["joined"] = json!(999);
    steady["exact"] = json!(999);

    // Act
    let ran = report(&lines);

    // Assert
    assert_eq!(ran.code, Some(2), "{}{}", ran.stdout, ran.stderr);
    assert!(
        row(
            &ran.stdout,
            "| cache-heavy | messages | strict | 999 of 1000 |"
        )
        .ends_with("| NO |")
    );
    assert!(criterion(&ran.stdout, "Steady, `cache-heavy`").contains("NOT met"));
}

#[test]
fn a_steady_load_that_measured_nothing_is_not_met() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: every request refused, so nothing was joined, and "every
    // joined request exact" holds trivially.
    let mut lines = clean_run();
    let steady = line(&mut lines, "steady", "strict");
    for (field, value) in [
        ("admitted", json!(0)),
        ("refused", json!(1000)),
        ("joined", json!(0)),
        ("exact", json!(0)),
        ("recorded_micros", json!(0)),
        ("true_usd", json!("0")),
    ] {
        steady[field] = value;
    }

    // Act
    let ran = report(&lines);

    // Assert
    assert_eq!(ran.code, Some(2), "{}{}", ran.stdout, ran.stderr);
    assert!(
        row(
            &ran.stdout,
            "| cache-heavy | messages | strict | 0 of 1000 |"
        )
        .ends_with("| NO |")
    );
}

#[test]
fn a_hold_without_a_settle_fails_the_ledger() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let mut lines = clean_run();
    line(&mut lines, "ledger", "strict")["unsettled_holds"] = json!(3);

    // Act
    let ran = report(&lines);

    // Assert
    assert_eq!(ran.code, Some(2), "{}{}", ran.stdout, ran.stderr);
    assert_eq!(
        row(&ran.stdout, "| cache-heavy | strict | 1025 of 1025 |"),
        "| cache-heavy | strict | 1025 of 1025 | 3 | 0 | NO |"
    );
}

#[test]
fn two_runs_agree_when_overshoot_moves_by_less_than_one_request() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: loose bursts $0.0132 apart, under one request's $0.019.
    let dir = scratch_dir();
    let mut first = clean_run();
    let mut second = clean_run();
    for (lines, micros, usd) in [
        (&mut first, 3_623_200, "3.6232"),
        (&mut second, 3_610_000, "3.61"),
    ] {
        let loose = line(lines, "burst", "loose");
        loose["admitted"] = json!(200);
        loose["refused"] = json!(0);
        loose["spent_micros"] = json!(micros);
        loose["true_usd"] = json!(usd);
    }
    let first = write_results(&dir, "first.jsonl", &first);
    let second = write_results(&dir, "second.jsonl", &second);

    // Act
    let ran = audit(&["compare", &first, &second]);

    // Assert
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(ran.code, Some(0), "{}{}", ran.stdout, ran.stderr);
}

#[test]
fn a_loose_burst_that_moved_by_many_requests_is_reported_side_by_side_not_failed() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: a soft-cap burst let 184 then 200 through, $1.40 apart as
    // counted, far more than one request's $0.019.
    let dir = scratch_dir();
    let mut first = clean_run();
    let mut second = clean_run();
    for (lines, admitted, micros, usd) in [
        (&mut first, 184, 2_000_000, "2"),
        (&mut second, 200, 3_400_000, "3.4"),
    ] {
        let loose = line(lines, "burst", "loose");
        loose["admitted"] = json!(admitted);
        loose["refused"] = json!(200 - admitted);
        loose["spent_micros"] = json!(micros);
        loose["true_usd"] = json!(usd);
    }
    let first = write_results(&dir, "first.jsonl", &first);
    let second = write_results(&dir, "second.jsonl", &second);

    // Act
    let ran = audit(&["compare", &first, &second]);

    // Assert: the runs agree, and the loose burst is shown in both runs.
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(ran.code, Some(0), "{}{}", ran.stdout, ran.stderr);
    let reported: Vec<&str> = ran
        .stdout
        .lines()
        .filter(|line| line.starts_with("- loose, reported"))
        .collect();
    assert_eq!(
        reported,
        [
            "- loose, reported: cache-heavy loose messages: spend 2.0000 then 3.4000, \
             as counted and true (184 then 200 admitted)"
        ]
    );
}

#[test]
fn the_report_meets_repeatability_and_lists_loose_bursts_side_by_side() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: the loose burst moved by many requests between the runs.
    let dir = scratch_dir();
    let previous = clean_run();
    let mut current = clean_run();
    let loose = line(&mut current, "burst", "loose");
    loose["admitted"] = json!(200);
    loose["refused"] = json!(0);
    loose["spent_micros"] = json!(3_400_000);
    loose["true_usd"] = json!("3.4");
    let previous = write_results(&dir, "previous.jsonl", &previous);
    let current = write_results(&dir, "current.jsonl", &current);

    // Act
    let ran = audit(&["report", &current, "--previous", &previous]);

    // Assert: met, with the loose burst shown for both runs.
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(ran.code, Some(0), "{}{}", ran.stdout, ran.stderr);
    assert!(
        ran.stdout.contains(
            "- **Two runs agree (accuracy exactly, and under `strict` overshoot past the cap, \
             as counted and true, within one request):** met"
        ),
        "{}",
        ran.stdout
    );
    assert!(
        ran.stdout.contains(
            "  - cache-heavy loose messages: spend 0.4532 then 3.4000, as counted and true \
             (25 then 200 admitted)"
        ),
        "{}",
        ran.stdout
    );
}

#[test]
fn a_strict_spend_that_moved_under_the_cap_is_noted_once_when_counted_and_true_agree() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: 25 then 28 admitted, counted and true spend equal each time.
    let dir = scratch_dir();
    let first = clean_run();
    let mut second = clean_run();
    let strict = line(&mut second, "burst", "strict");
    strict["admitted"] = json!(28);
    strict["spent_micros"] = json!(520_000);
    strict["true_usd"] = json!("0.52");
    let first = write_results(&dir, "first.jsonl", &first);
    let second = write_results(&dir, "second.jsonl", &second);

    // Act
    let ran = audit(&["compare", &first, &second]);

    // Assert: not overshoot, so the runs agree; one note, not two.
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(ran.code, Some(0), "{}{}", ran.stdout, ran.stderr);
    let notes: Vec<&str> = ran
        .stdout
        .lines()
        .filter(|line| line.starts_with("- not overshoot"))
        .collect();
    assert_eq!(
        notes,
        [
            "- not overshoot: cache-heavy strict messages: spend 0.4532 then 0.5200, \
             as counted and true (25 then 28 admitted): not past the cap by more than \
             one request either time"
        ]
    );
}

#[test]
fn two_runs_disagree_when_a_line_of_the_earlier_run_is_missing() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: the second run has no loose burst, which compare no longer
    // bounds, so only its absence can tell.
    let dir = scratch_dir();
    let first = clean_run();
    let mut second = clean_run();
    second.retain(|line| !(line["kind"] == "burst" && line["strategy"] == "loose"));
    let first = write_results(&dir, "first.jsonl", &first);
    let second = write_results(&dir, "second.jsonl", &second);

    // Act
    let ran = audit(&["compare", &first, &second]);

    // Assert
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(ran.code, Some(2), "{}{}", ran.stdout, ran.stderr);
    assert!(
        ran.stdout
            .contains("- cache-heavy loose messages: not in the later run"),
        "{}",
        ran.stdout
    );
}

#[test]
fn two_runs_disagree_when_true_overshoot_moves_by_more_than_one_request() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange: the counter under the cap both times, true spend 1.02 then
    // 1.116 times it: $0.096 apart, against one request's $0.019.
    let dir = scratch_dir();
    let mut first = clean_run();
    let mut second = clean_run();
    for (lines, true_usd) in [(&mut first, "1.02"), (&mut second, "1.116")] {
        let burst = line(lines, "burst", "strict");
        burst["spent_micros"] = json!(517_000);
        burst["true_usd"] = json!(true_usd);
    }
    let first = write_results(&dir, "first.jsonl", &first);
    let second = write_results(&dir, "second.jsonl", &second);

    // Act
    let ran = audit(&["compare", &first, &second]);

    // Assert
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(ran.code, Some(2), "{}{}", ran.stdout, ran.stderr);
    assert!(
        ran.stdout.contains(
            "spend 1.0200 then 1.1160, true (25 then 25 admitted): overshoot 0.0200 then 0.1160"
        ),
        "{}",
        ran.stdout
    );
}

#[test]
fn the_report_rewrites_only_the_docs_results_block() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let results = write_results(&dir, "results.jsonl", &clean_run());
    let doc = dir.join("audit.md");
    std::fs::write(
        &doc,
        format!("# Before\n\n{DOC_START}\nstale results\n{DOC_END}\n\nAfter.\n"),
    )
    .expect("doc written");

    // Act
    let ran = audit(&["report", &results, "--doc", doc.to_str().expect("utf-8")]);

    // Assert
    let text = std::fs::read_to_string(&doc).expect("doc");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(ran.code, Some(0), "{}{}", ran.stdout, ran.stderr);
    assert!(
        text.starts_with(&format!("# Before\n\n{DOC_START}\n\n### 2026-11-16")),
        "{text}"
    );
    assert!(text.ends_with(&format!("{DOC_END}\n\nAfter.\n")), "{text}");
    assert!(!text.contains("stale results"), "{text}");
}

#[test]
fn the_report_refuses_a_doc_without_its_markers_and_leaves_it_alone() {
    if !python3_reads_toml() {
        return;
    }
    // Arrange
    let dir = scratch_dir();
    let results = write_results(&dir, "results.jsonl", &clean_run());
    let doc = dir.join("audit.md");
    std::fs::write(&doc, "# No markers\n").expect("doc written");

    // Act
    let ran = audit(&["report", &results, "--doc", doc.to_str().expect("utf-8")]);

    // Assert: a message, not a traceback, and the doc as it was.
    let text = std::fs::read_to_string(&doc).expect("doc");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(ran.code, Some(1), "{}{}", ran.stdout, ran.stderr);
    assert!(ran.stderr.contains(DOC_START), "{}", ran.stderr);
    assert!(!ran.stderr.contains("Traceback"), "{}", ran.stderr);
    assert_eq!(text, "# No markers\n");
}
