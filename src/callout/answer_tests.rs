use std::{fs, path::Path};

use super::*;

/// Every answer fixture, by file name, as raw bytes (repeated keys kept).
fn fixtures() -> Vec<(String, Vec<u8>)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/callouts");
    let mut found: Vec<(String, Vec<u8>)> = fs::read_dir(&dir)
        .expect("the fixtures directory")
        .map(|entry| entry.expect("an entry").path())
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            name.starts_with("answer-")
                .then(|| (name, fs::read(&path).expect("a fixture")))
        })
        .collect();
    found.sort();
    found
}

#[test]
fn every_answer_fixture_reads_as_its_name_says() {
    // Arrange
    let fixtures = fixtures();
    assert!(fixtures.len() >= 14, "the answer fixtures are missing");

    for (name, body) in fixtures {
        // Act
        let reading = read(200, &body);

        // Assert
        if name == "answer-ok-allow.json" {
            assert_eq!(reading, Reading::Allow, "{name}");
        } else if name == "answer-ok-deny.json" {
            assert_eq!(
                reading,
                Reading::Deny {
                    reason: "outside_office_hours".to_owned(),
                    valid: true
                },
                "{name}"
            );
        } else if name.starts_with("answer-deny-bad-reason-") {
            assert_eq!(
                reading,
                Reading::Deny {
                    reason: INVALID_REASON.to_owned(),
                    valid: false
                },
                "{name}"
            );
        } else {
            assert!(name.starts_with("answer-fail-"), "unknown case {name}");
            assert!(
                matches!(reading, Reading::Failure(_)),
                "{name}: {reading:?}"
            );
        }
    }
}

#[test]
fn a_repeated_decision_with_a_deny_is_a_denial_in_either_order() {
    // Arrange
    let bodies: [&[u8]; 3] = [
        br#"{"decision": "deny", "decision": "allow"}"#,
        br#"{"decision": "allow", "decision": "deny"}"#,
        br#"{"decision": "deny", "reason": "x", "decision": "allow"}"#,
    ];

    for body in bodies {
        // Act and assert
        assert_eq!(
            read(200, body),
            Reading::Deny {
                reason: INVALID_REASON.to_owned(),
                valid: false
            },
            "{}",
            String::from_utf8_lossy(body)
        );
    }
}

#[test]
fn a_deny_answer_reads_the_same_with_its_keys_in_either_order_or_escaped() {
    // Arrange
    let expected = Reading::Deny {
        reason: "banned_model".to_owned(),
        valid: true,
    };

    // Act and assert
    assert_eq!(
        read(200, br#"{"reason": "banned_model", "decision": "deny"}"#),
        expected
    );
    assert_eq!(
        read(
            200,
            br#"{"decision": "d\u0065ny", "reason": "banned_model"}"#
        ),
        expected
    );
    assert_eq!(
        read(
            200,
            br#"{"d\u0065cision": "deny", "r\u0065ason": "banned_model"}"#
        ),
        expected
    );
}

#[test]
fn a_status_other_than_200_is_a_failure_even_when_the_body_denies() {
    // Arrange
    let deny = br#"{"decision": "deny", "reason": "banned_model"}"#;

    for status in [201, 204, 302, 400, 403, 500, 503] {
        // Act and assert
        assert_eq!(read(status, deny), Reading::Failure(Failure::Status));
    }
}

#[test]
fn an_answer_over_the_cap_is_a_failure_and_one_at_it_is_read() {
    // Arrange: a valid denial padded with whitespace to the cap, then one
    // byte more.
    let deny = br#"{"decision": "deny", "reason": "banned_model"}"#;
    let mut at_cap = deny.to_vec();
    at_cap.resize(MAX_ANSWER_BYTES, b' ');
    let mut over_cap = at_cap.clone();
    over_cap.push(b' ');

    // Act and assert
    assert!(matches!(
        read(200, &at_cap),
        Reading::Deny { valid: true, .. }
    ));
    assert_eq!(read(200, &over_cap), Reading::Failure(Failure::TooLarge));
}

#[test]
fn reason_codes_follow_the_pattern_and_the_reserved_one_is_refused() {
    // Arrange
    let long = "a".repeat(64);
    let too_long = "a".repeat(65);

    // Act and assert
    for good in [
        "denied",
        "a",
        "outside_office_hours",
        "rule_42",
        long.as_str(),
    ] {
        assert!(is_reason(good), "{good}");
    }
    for bad in [
        "",
        too_long.as_str(),
        "Denied",
        "not allowed",
        "a-b",
        "é",
        INVALID_REASON,
    ] {
        assert!(!is_reason(bad), "{bad}");
    }
}

#[test]
fn an_allow_with_anything_else_is_a_failure_never_an_allow() {
    // Arrange
    let bodies: [&[u8]; 5] = [
        br#"{"decision": "allow", "reason": "ok"}"#,
        br#"{"decision": "allow", "decision": "allow"}"#,
        br#"{"decision": "Allow"}"#,
        br#"{"allow": true}"#,
        br#"{"decision": "allow"} trailing"#,
    ];

    for body in bodies {
        // Act
        let reading = read(200, body);

        // Assert
        assert!(
            matches!(reading, Reading::Failure(_)),
            "{}: {reading:?}",
            String::from_utf8_lossy(body)
        );
    }
}

#[test]
fn a_deny_read_before_the_body_goes_wrong_is_still_a_denial() {
    // Arrange: each body breaks after its deny, so a parse that gives up
    // there must not turn the denial into a failure that `skip` admits.
    let bodies: [&[u8]; 4] = [
        b"{\"decision\": \"deny\", \"x\": \"\xff\"}",
        br#"{"decision": "deny", "\ud800": 1}"#,
        br#"{"decision": "deny"} trailing"#,
        br#"{"decision": "deny", "reason": "x""#,
    ];

    for body in bodies {
        // Act and assert
        assert_eq!(
            read(200, body),
            Reading::Deny {
                reason: INVALID_REASON.to_owned(),
                valid: false
            },
            "{}",
            String::from_utf8_lossy(body)
        );
    }
}

#[test]
fn a_body_that_breaks_before_any_deny_is_a_failure() {
    // Arrange
    let bodies: [&[u8]; 2] = [
        b"{\"x\": \"\xff\", \"decision\": \"deny\"}",
        br#"{"decision": "allow"} trailing"#,
    ];

    for body in bodies {
        // Act and assert
        assert_eq!(read(200, body), Reading::Failure(Failure::NotAnObject));
    }
}
