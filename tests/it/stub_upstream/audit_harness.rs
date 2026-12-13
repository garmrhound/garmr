//! `scripts/audit/audit_test.py`: the audit harness's own unit tests, the
//! stub ID read from the response body and each target's refusal statuses
//! (Gateway Audit Part Two, step A), and `--targets` end to end: the real
//! stub behind a fake gateway on a local port. No Garmr or database.

use std::process::Command;

use crate::stub_upstream::harness::python3_reads_toml;

const HARNESS_TESTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/audit/audit_test.py");

#[test]
fn the_audit_harness_joins_on_the_body_id_and_counts_each_targets_refusals() {
    // Arrange
    if !python3_reads_toml() {
        return;
    }

    // Act
    let output = Command::new("python3")
        .args(["-I", HARNESS_TESTS])
        .output()
        .expect("python3 runs");

    // Assert
    assert!(
        output.status.success(),
        "audit_test.py failed:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
