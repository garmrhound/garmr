//! `garmr-callout/v1`, the contract (milestone 5c, task 1): the published
//! JSON Schema (`docs/callouts/garmr-callout-v1.schema.json`), the
//! fixtures every later task and `garmr callout test` reuse
//! (`tests/fixtures/callouts/`), and the field table in `docs/callouts.md`,
//! held to each other so none can drift.
//!
//! Fixture names say what each must be:
//! - `request-<case>.json`: a valid request; `request-invalid-<case>.json`
//!   one the schema refuses.
//! - `answer-ok-<case>.json`: a valid answer.
//! - `answer-deny-bad-reason-<case>.json`: invalid, but its `decision` is
//!   `"deny"`, so Garmr reads it as a denial with `callout_reason`
//!   `invalid_reason` (the plan's review follow-up: a malformed denial
//!   never admits, even under `on_failure = "skip"`).
//! - `answer-fail-<case>.json`: invalid with no readable denial, so a
//!   failure, which `on_failure` decides.
//! - a name containing `duplicate`: a key repeated, which `serde_json`'s
//!   `Value` would quietly collapse to its last value, so those are read
//!   as text here and judged by the guide's duplicate-key rule.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde_json::Value;

const CLASSES: [&str; 3] = ["metadata", "identity", "content"];

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read_json(path: &Path) -> Value {
    let text =
        fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|error| panic!("parse {}: {error}", path.display()))
}

fn schema() -> Value {
    read_json(&root().join("docs/callouts/garmr-callout-v1.schema.json"))
}

/// A validator for one of the schema's `$defs` (`request` or `answer`),
/// with every `$defs` beside it so its internal references resolve.
fn validator(def: &str) -> jsonschema::Validator {
    let schema = schema();
    let defs = schema["$defs"].clone();
    let mut sub = defs[def].clone();
    sub["$schema"] = schema["$schema"].clone();
    sub["$defs"] = defs;
    jsonschema::draft202012::new(&sub)
        .unwrap_or_else(|error| panic!("the schema's {def} doesn't compile: {error}"))
}

/// The fixtures whose file name starts with `prefix`, sorted, by name.
fn fixtures(prefix: &str) -> Vec<(String, Value)> {
    let dir = root().join("tests/fixtures/callouts");
    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with(prefix)
                        && name.ends_with(".json")
                        && !name.contains("duplicate")
                })
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let name = path
                .file_name()
                .and_then(|name| name.to_str())
                .expect("a UTF-8 name")
                .to_owned();
            (name, read_json(&path))
        })
        .collect()
}

fn errors(validator: &jsonschema::Validator, instance: &Value) -> Vec<String> {
    validator
        .iter_errors(instance)
        .map(|error| error.to_string())
        .collect()
}

#[test]
fn every_fixture_is_named_for_a_case_this_test_knows() {
    // Arrange
    let known = [
        "request-",
        "answer-ok-",
        "answer-deny-bad-reason-",
        "answer-fail-",
    ];

    // Act
    let unknown: Vec<String> = fixtures("")
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| !known.iter().any(|prefix| name.starts_with(prefix)))
        .collect();

    // Assert
    assert!(unknown.is_empty(), "fixtures no case checks: {unknown:?}");
}

#[test]
fn every_valid_request_fixture_matches_the_schema() {
    // Arrange
    let validator = validator("request");
    let valid: Vec<_> = fixtures("request-")
        .into_iter()
        .filter(|(name, _)| !name.starts_with("request-invalid-"))
        .collect();
    assert!(valid.len() >= 5, "the request fixtures are missing");

    // Act and assert
    for (name, request) in valid {
        let errors = errors(&validator, &request);
        assert!(errors.is_empty(), "{name}: {errors:#?}");
    }
}

#[test]
fn every_invalid_request_fixture_is_refused_by_the_schema() {
    // Arrange
    let validator = validator("request");
    let invalid = fixtures("request-invalid-");
    assert!(
        !invalid.is_empty(),
        "the invalid request fixtures are missing"
    );

    // Act and assert
    for (name, request) in invalid {
        assert!(
            !validator.is_valid(&request),
            "{name} should be refused by the schema"
        );
    }
}

#[test]
fn a_request_field_the_schema_does_not_name_is_ignored_not_refused() {
    // Arrange: a v1 service ignores fields it doesn't know, so Garmr can
    // add one in a later v1 without breaking any service.
    let validator = validator("request");
    let (_, request) = fixtures("request-future-field")
        .pop()
        .expect("request-future-field.json");

    // Act and assert
    assert!(validator.is_valid(&request));
}

#[test]
fn every_valid_answer_fixture_matches_the_schema() {
    // Arrange
    let validator = validator("answer");
    let ok = fixtures("answer-ok-");
    assert_eq!(ok.len(), 2, "one allow and one deny");

    // Act and assert
    for (name, answer) in ok {
        let errors = errors(&validator, &answer);
        assert!(errors.is_empty(), "{name}: {errors:#?}");
    }
}

#[test]
fn a_malformed_denial_is_invalid_but_still_reads_as_a_denial() {
    // Arrange
    let validator = validator("answer");
    let bad = fixtures("answer-deny-bad-reason-");
    assert!(bad.len() >= 4, "the malformed denial fixtures are missing");

    // Act and assert
    for (name, answer) in bad {
        assert!(
            !validator.is_valid(&answer),
            "{name} should be refused by the schema"
        );
        assert_eq!(
            answer["decision"], "deny",
            "{name}: a malformed denial must still say deny, or it isn't one"
        );
    }
}

#[test]
fn an_answer_with_no_readable_denial_is_invalid_and_a_failure() {
    // Arrange
    let validator = validator("answer");
    let failures = fixtures("answer-fail-");
    assert!(failures.len() >= 5, "the failure fixtures are missing");

    // Act and assert
    for (name, answer) in failures {
        assert!(
            !validator.is_valid(&answer),
            "{name} should be refused by the schema"
        );
        assert_ne!(
            answer.get("decision"),
            Some(&Value::from("deny")),
            "{name}: an answer that says deny belongs with the malformed denials"
        );
    }
}

#[test]
fn every_request_field_has_one_data_class() {
    // Arrange
    let schema = schema();
    let properties = schema["$defs"]["request"]["properties"]
        .as_object()
        .expect("request properties");

    // Act
    let unclassed: Vec<&String> = properties
        .iter()
        .filter(|(_, field)| {
            !field["x-garmr-class"]
                .as_str()
                .is_some_and(|class| CLASSES.contains(&class))
        })
        .map(|(name, _)| name)
        .collect();

    // Assert
    assert!(
        unclassed.is_empty(),
        "request fields with no x-garmr-class of {CLASSES:?}: {unclassed:?}"
    );
}

#[test]
fn every_fixture_request_field_is_one_the_schema_names() {
    // Arrange: the schema is open to new fields for services, but Garmr's
    // own requests carry only fields it names, so the class table covers
    // everything a callout can receive.
    let schema = schema();
    let named = schema["$defs"]["request"]["properties"]
        .as_object()
        .expect("request properties");

    // Act and assert
    for (name, request) in fixtures("request-") {
        if name.starts_with("request-invalid-") || name == "request-future-field.json" {
            continue;
        }
        for field in request.as_object().expect("an object").keys() {
            assert!(
                named.contains_key(field),
                "{name}: {field} isn't in the schema"
            );
        }
    }
}

/// The rows of the table between `<!-- request-fields:start -->` and
/// `<!-- request-fields:end -->` in `docs/callouts.md`: field to class.
fn documented_classes() -> BTreeMap<String, String> {
    let path = root().join("docs/callouts.md");
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));
    let start = text
        .find("<!-- request-fields:start -->")
        .expect("the request-fields:start marker");
    let end = text
        .find("<!-- request-fields:end -->")
        .expect("the request-fields:end marker");
    text[start..end]
        .lines()
        .filter_map(|line| {
            let cells: Vec<&str> = line
                .trim()
                .strip_prefix('|')?
                .split('|')
                .map(str::trim)
                .collect();
            let field = cells.first()?.strip_prefix('`')?.strip_suffix('`')?;
            let class = cells.get(1)?.trim_matches('`');
            Some((field.to_owned(), class.to_owned()))
        })
        .collect()
}

#[test]
fn the_docs_class_table_equals_the_schema() {
    // Arrange
    let schema = schema();
    let from_schema: BTreeMap<String, String> = schema["$defs"]["request"]["properties"]
        .as_object()
        .expect("request properties")
        .iter()
        .map(|(name, field)| {
            (
                name.clone(),
                field["x-garmr-class"].as_str().unwrap_or("?").to_owned(),
            )
        })
        .collect();

    // Act
    let from_docs = documented_classes();

    // Assert
    assert_eq!(
        from_docs, from_schema,
        "docs/callouts.md's field table and the schema disagree"
    );
}

fn duplicate_fixtures() -> Vec<(String, String)> {
    let dir = root().join("tests/fixtures/callouts");
    let mut found: Vec<(String, String)> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .map(|entry| entry.expect("a directory entry").path())
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_owned();
            name.contains("duplicate").then(|| {
                let text = fs::read_to_string(&path).expect("a fixture");
                (name, text)
            })
        })
        .collect();
    found.sort();
    found
}

#[test]
fn a_repeated_decision_is_a_denial_if_any_copy_says_deny_and_a_failure_otherwise() {
    // Arrange: `Value` keeps the last copy of a key, so
    // `{"decision": "deny", "decision": "allow"}` would read as a valid
    // allow. The guide's rule: a repeated key makes the answer invalid; a
    // denial if any copy of `decision` is "deny", else a failure.
    let duplicates = duplicate_fixtures();
    assert_eq!(duplicates.len(), 2, "one of each kind");

    // Act and assert
    for (name, text) in duplicates {
        assert!(
            text.matches("\"decision\"").count() >= 2,
            "{name} must repeat decision"
        );
        let says_deny = text.contains("\"deny\"");
        if name.starts_with("answer-deny-bad-reason-") {
            assert!(says_deny, "{name}: a repeated denial must say deny");
        } else {
            assert!(name.starts_with("answer-fail-"), "{name}: an unknown case");
            assert!(!says_deny, "{name}: a failure must not say deny");
        }
    }
}

fn metadata_request() -> Value {
    fixtures("request-metadata")
        .pop()
        .expect("request-metadata.json")
        .1
}

#[test]
fn the_schema_accepts_the_request_ids_garmr_generates() {
    // Arrange
    let validator = validator("request");
    let mut request = metadata_request();

    for _ in 0..100 {
        // Act
        request["request_id"] = Value::from(garmr::request_id::RequestId::generate().as_str());

        // Assert
        let errors = errors(&validator, &request);
        assert!(errors.is_empty(), "{errors:#?}");
    }
}

#[test]
fn the_schema_accepts_exactly_the_provider_slugs_garmr_accepts() {
    // Arrange
    let validator = validator("request");
    let mut request = metadata_request();
    let long = "a".repeat(32);
    let too_long = "a".repeat(33);
    let cases = [
        "openai",
        "a",
        "local-vllm",
        "my_provider",
        "x9",
        long.as_str(),
        too_long.as_str(),
        "",
        "OpenAI",
        "Openai",
        "9lives",
        "-x",
        "_x",
        "a.b",
        "a b",
        "ollama:latest",
    ];

    for slug in cases {
        // Act
        request["provider"] = Value::from(slug);

        // Assert
        assert_eq!(
            validator.is_valid(&request),
            garmr::provider::is_valid(slug),
            "the schema and provider::is_valid disagree on {slug:?}"
        );
    }
}

#[test]
fn every_nested_field_in_garmrs_own_requests_is_one_the_schema_names() {
    // Arrange: the nested objects are open to new fields too, so the
    // fixtures are held to the names the schema gives them.
    let schema = schema();
    let props = &schema["$defs"]["request"]["properties"];
    let named = |value: &Value| -> Vec<String> {
        value
            .as_object()
            .expect("properties")
            .keys()
            .cloned()
            .collect()
    };
    let nested = [
        ("identity", named(&props["identity"]["properties"])),
        (
            "alias_targets",
            named(&props["alias_targets"]["items"]["properties"]),
        ),
        ("messages", named(&props["messages"]["items"]["properties"])),
    ];

    // Act and assert
    for (name, request) in fixtures("request-") {
        if name.starts_with("request-invalid-") {
            continue;
        }
        for (field, allowed) in &nested {
            let objects: Vec<&Value> = match &request[*field] {
                Value::Array(items) => items.iter().collect(),
                Value::Object(_) => vec![&request[*field]],
                _ => Vec::new(),
            };
            for object in objects {
                for key in object.as_object().expect("an object").keys() {
                    assert!(
                        allowed.contains(key),
                        "{name}: {field}.{key} isn't in the schema"
                    );
                }
            }
        }
    }
}
