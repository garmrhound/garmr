//! `scripts/demo.sh`, the README's demo: the real binary in ephemeral mode
//! against the stub, five beats, each checked. Run here so the demo fails
//! CI the day its output stops being what it says. No database: ephemeral
//! mode keeps everything in memory. Skipped, with a message, where
//! `python3` is missing or has no `tomllib`.

use std::{
    path::PathBuf,
    process::{Command, Output},
};

use crate::stub_upstream::harness::{free_port, python3_reads_toml};

fn script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("scripts/demo.sh")
}

/// How many times the demo is started when its port was taken.
const PORT_ATTEMPTS: usize = 3;

/// Runs the demo on a free port with `burst` requests in beat 4. The port
/// is free when chosen but bound later by the gateway, so another test can
/// take it in between; only that failure is tried again, on a new port.
fn run_demo(burst: &str) -> Output {
    let mut output = run_demo_once(burst);
    for _ in 1..PORT_ATTEMPTS {
        if output.status.success() || !port_was_taken(&output) {
            break;
        }
        output = run_demo_once(burst);
    }
    output
}

/// Whether the demo failed because its gateway couldn't bind the port.
fn port_was_taken(output: &Output) -> bool {
    [&output.stdout, &output.stderr]
        .iter()
        .any(|text| String::from_utf8_lossy(text).contains("Address already in use"))
}

fn run_demo_once(burst: &str) -> Output {
    Command::new("bash")
        .arg(script())
        .env("GARMR_BIN", env!("CARGO_BIN_EXE_garmr"))
        .env("DEMO_PORT", free_port().to_string())
        .env("DEMO_BURST", burst)
        .env("DEMO_PAUSE", "0")
        // A contributor's own settings must not reach the demo's gateway:
        // with either of these it would refuse to start in ephemeral mode.
        .env("GARMR_CONFIG", "/nonexistent/garmr.toml")
        .env("DATABASE_URL", "postgres://nobody@127.0.0.1:1/none")
        .output()
        .expect("bash runs scripts/demo.sh")
}

#[test]
fn the_demo_runs_every_beat_and_each_matches_what_it_claims() {
    if !python3_reads_toml() {
        return;
    }

    // Act
    let output = run_demo("200");

    // Assert
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "the demo failed:\n{stdout}\n{stderr}"
    );
    for line in [
        "1. One command starts Garmr",
        "x-garmr-cost-usd: ",
        "x-garmr-budget-remaining-usd: ",
        "x-garmr-reason: budget_exhausted",
        "\"resets_at\": ",
        "it never reached the provider",
        "GARMR_DEV_KEY=$KEY GARMR_CONFIG=$WORK/garmr.toml",
        "--truth $WORK/truth.jsonl --answers-before $BEFORE",
        "sent at once     200 requests",
        "stub's answers   ",
        ": 1 before the burst, ",
        "Garmr counted    $",
        "garmr_store_mode{mode=\"ephemeral\"} 1",
        "Every beat matched what the demo says.",
        "x-should-retry: false",
        "# No API key, nothing billed: the provider here is a local stub",
        "# The provider never saw it: the stub's count did not move",
        "# Run it yourself: scripts/demo.sh, in github.com/garmrhound/garmr",
    ] {
        assert!(
            stdout.contains(line),
            "no '{line}' in the demo's output:\n{stdout}"
        );
    }
    assert!(!stdout.contains("sk-garmr-"), "the demo printed a key");
    assert!(!stderr.contains("sk-garmr-"), "the demo printed a key");
    assert!(
        !stdout.contains('\u{1b}'),
        "colour codes outside a terminal"
    );
}

#[test]
fn the_demo_fails_when_a_beat_proves_nothing() {
    if !python3_reads_toml() {
        return;
    }

    // Act: one request in the burst fits under the cap, so the cap refuses
    // nothing and beat 4 would show nothing.
    let output = run_demo("1");

    // Assert
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.contains("FAIL: the cap refused nothing"),
        "stderr:\n{stderr}"
    );
}
