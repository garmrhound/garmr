use serde_json::Value;
use uuid::Uuid;

use super::*;

fn identity() -> Identity {
    Identity {
        key_id: Uuid::nil(),
        key_label: "ana-laptop".to_owned(),
        membership_id: Uuid::nil(),
        org_id: Uuid::nil(),
        org: "acme".to_owned(),
        team_id: Uuid::nil(),
        team: "search".to_owned(),
        developer_id: Uuid::nil(),
        developer: "ana".to_owned(),
    }
}

fn view() -> RequestView<'static> {
    RequestView {
        request_id: "req_garmr_0123456789abcdef0123456789abcdef",
        estimate: false,
        endpoint: Endpoint::ChatCompletions,
        provider: "openai",
        model: "gpt-4.1-mini",
        alias: None,
        cost_estimate: Some(Micros::new(12_000)),
    }
}

fn messages() -> Messages {
    Messages {
        omitted: 0,
        parts: vec![
            MessageText {
                role: Role::System,
                text: "You answer in one sentence.".to_owned(),
            },
            MessageText {
                role: Role::User,
                text: "What is a callout?".to_owned(),
            },
        ],
    }
}

fn json(projection: &Projection<'_>) -> Value {
    serde_json::from_slice(&projection.to_bytes().expect("under the cap")).expect("JSON")
}

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/callouts")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("JSON")
}

/// The schema's request definition, with its `$defs` beside it.
fn request_validator() -> jsonschema::Validator {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("docs/callouts/garmr-callout-v1.schema.json");
    let schema: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("schema")).expect("JSON");
    let mut sub = schema["$defs"]["request"].clone();
    sub["$defs"] = schema["$defs"].clone();
    jsonschema::draft202012::new(&sub).expect("the schema compiles")
}

#[test]
fn with_no_grants_only_the_metadata_fields_are_sent_exactly_as_the_fixture() {
    // Arrange
    let view = view();
    let identity = identity();
    let messages = messages();

    // Act
    let sent = json(&Projection::policy(
        &view,
        &identity,
        &messages,
        Grants::default(),
    ));

    // Assert
    assert_eq!(sent, fixture("request-metadata.json"));
}

#[test]
fn read_identity_adds_the_identity_and_nothing_else() {
    // Arrange
    let mut view = view();
    view.endpoint = Endpoint::Messages;
    view.provider = "anthropic";
    view.model = "claude-sonnet-4-5";
    view.cost_estimate = Some(Micros::new(48_300));
    let identity = identity();
    let messages = messages();
    let grants = Grants {
        identity: true,
        prompt: false,
    };

    // Act
    let sent = json(&Projection::policy(&view, &identity, &messages, grants));

    // Assert
    assert_eq!(sent, fixture("request-identity.json"));
}

#[test]
fn read_prompt_with_identity_and_an_alias_matches_the_content_fixture() {
    // Arrange
    let mut view = view();
    view.provider = "local";
    view.model = "llama3.2";
    view.alias = Some((
        "fast",
        vec![
            Target {
                provider: "local",
                model: "llama3.2",
            },
            Target {
                provider: "openai",
                model: "gpt-4.1-mini",
            },
        ],
    ));
    view.cost_estimate = Some(Micros::ZERO);
    let identity = identity();
    let messages = messages();
    let grants = Grants {
        identity: true,
        prompt: true,
    };

    // Act
    let sent = json(&Projection::policy(&view, &identity, &messages, grants));

    // Assert
    assert_eq!(sent, fixture("request-content.json"));
}

#[test]
fn an_unpriced_model_sends_a_null_estimate_and_an_estimate_call_says_so() {
    // Arrange
    let mut view = view();
    view.estimate = true;
    view.cost_estimate = None;
    let identity = identity();

    // Act
    let sent = json(&Projection::policy(
        &view,
        &identity,
        &Messages::default(),
        Grants::default(),
    ));

    // Assert
    assert_eq!(sent["cost_estimate_usd"], Value::Null);
    assert_eq!(sent["estimate"], Value::Bool(true));
}

#[test]
fn every_grant_combination_matches_the_published_schema() {
    // Arrange
    let validator = request_validator();
    let view = view();
    let identity = identity();
    let messages = messages();

    for (identity_grant, prompt) in [(false, false), (true, false), (false, true), (true, true)] {
        let grants = Grants {
            identity: identity_grant,
            prompt,
        };

        // Act
        let sent = json(&Projection::policy(&view, &identity, &messages, grants));

        // Assert
        let errors: Vec<String> = validator
            .iter_errors(&sent)
            .map(|e| e.to_string())
            .collect();
        assert!(errors.is_empty(), "{grants:?}: {errors:#?}");
        assert_eq!(sent.get("identity").is_some(), identity_grant, "{grants:?}");
        assert_eq!(sent.get("messages").is_some(), prompt, "{grants:?}");
    }
}

#[test]
fn the_estimate_is_six_decimal_places_and_never_negative() {
    // Arrange
    let cases = [
        (0, "0.000000"),
        (1, "0.000001"),
        (12_000, "0.012000"),
        (12_500_000, "12.500000"),
        (-5, "0.000000"),
    ];

    for (micros, expected) in cases {
        // Act and assert
        assert_eq!(six_places(Micros::new(micros)), expected);
    }
}

#[test]
fn a_projection_over_the_cap_is_refused_and_one_at_it_is_sent() {
    // Arrange: the fixed fields of this projection with one empty user
    // message, then text that fills exactly to the cap.
    let view = view();
    let identity = identity();
    let grants = Grants {
        identity: false,
        prompt: true,
    };
    let empty = Messages {
        parts: vec![MessageText {
            role: Role::User,
            text: String::new(),
        }],
        omitted: 0,
    };
    let base = Projection::policy(&view, &identity, &empty, grants)
        .to_bytes()
        .expect("small")
        .len();
    let at_cap = Messages {
        parts: vec![MessageText {
            role: Role::User,
            text: "a".repeat(MAX_PROJECTION_BYTES - base),
        }],
        omitted: 0,
    };
    let over_cap = Messages {
        parts: vec![MessageText {
            role: Role::User,
            text: "a".repeat(MAX_PROJECTION_BYTES - base + 1),
        }],
        omitted: 0,
    };

    // Act
    let at = Projection::policy(&view, &identity, &at_cap, grants).to_bytes();
    let over = Projection::policy(&view, &identity, &over_cap, grants).to_bytes();

    // Assert
    assert_eq!(at.map(|bytes| bytes.len()), Ok(MAX_PROJECTION_BYTES));
    assert_eq!(over, Err(ProjectionTooLarge));
}

#[test]
fn without_read_prompt_messages_are_never_sent_however_large() {
    // Arrange: the text alone would pass the cap, but it isn't granted.
    let view = view();
    let identity = identity();
    let huge = Messages {
        parts: vec![MessageText {
            role: Role::User,
            text: "a".repeat(MAX_PROJECTION_BYTES * 2),
        }],
        omitted: 0,
    };

    // Act
    let bytes = Projection::policy(&view, &identity, &huge, Grants::default()).to_bytes();

    // Assert
    let bytes = bytes.expect("messages are not part of it");
    assert!(bytes.len() < 1024);
}

#[test]
fn debug_never_shows_message_text() {
    // Arrange: Rosa's LOW 5 on #137, so a future `?projection` in a
    // tracing call can't log a prompt.
    let part = MessageText {
        role: Role::User,
        text: "a secret prompt".to_owned(),
    };
    let messages = Messages {
        parts: vec![part.clone()],
        omitted: 0,
    };

    // Act
    let shown = format!("{part:?} {messages:?}");

    // Assert
    assert!(!shown.contains("secret"), "{shown}");
    assert!(shown.contains("text_bytes: 15"), "{shown}");
}

#[test]
fn a_projections_debug_counts_what_it_carries_and_shows_none_of_it() {
    // Arrange
    let (view, identity, messages) = (view(), identity(), messages());
    let grants = Grants {
        identity: true,
        prompt: true,
    };

    // Act
    let shown = format!(
        "{:?}",
        Projection::policy(&view, &identity, &messages, grants)
    );

    // Assert
    for hidden in ["one sentence", "callout?", "ana", "acme", "search"] {
        assert!(!shown.contains(hidden), "{hidden} in {shown}");
    }
    assert!(shown.contains("messages: Some(2)"), "{shown}");
}
