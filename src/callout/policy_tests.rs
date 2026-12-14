use std::time::Duration;

use uuid::Uuid;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

use super::*;
use crate::{
    callout::{Endpoint, MessageText, Role},
    metrics::Exposition,
    money::Micros,
};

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

fn view(estimate: bool) -> RequestView<'static> {
    RequestView {
        request_id: "req_garmr_0123456789abcdef0123456789abcdef",
        estimate,
        endpoint: Endpoint::ChatCompletions,
        provider: "openai",
        model: "gpt-4.1-mini",
        alias: None,
        cost_estimate: Some(Micros::new(12_000)),
    }
}

/// A server answering every call with `template`, expecting `calls` calls.
async fn answering(template: ResponseTemplate, calls: u64) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(template)
        .expect(calls)
        .mount(&server)
        .await;
    server
}

fn entry(name: &str, server: &MockServer, on_failure: OnFailure, grants: Grants) -> PolicyEntry {
    let url = format!("{}/check", server.uri()).parse().expect("URL");
    let client = CalloutClient::new(url, Duration::from_millis(500), None).expect("client");
    PolicyEntry::new(name, on_failure, grants, client)
}

fn allow() -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_string(r#"{"decision":"allow"}"#)
}

fn deny(reason: &str) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .set_body_string(format!(r#"{{"decision":"deny","reason":"{reason}"}}"#))
}

fn metrics(names: &[&str]) -> Metrics {
    let metrics = Metrics::new(false);
    metrics.register_callouts(names.iter().map(|name| (*name, "policy")));
    metrics
}

fn calls(metrics: &Metrics, name: &str, outcome: &str) -> String {
    let mut out = Exposition::new();
    metrics.write(&mut out);
    let text = out.finish();
    let prefix = format!(
        "garmr_callout_calls_total{{name=\"{name}\",outcome=\"{outcome}\",slot=\"policy\"}} "
    );
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix).map(str::to_owned))
        .unwrap_or_else(|| panic!("no {prefix:?} in\n{text}"))
}

async fn run(
    callouts: &PolicyCallouts,
    estimate: bool,
    messages: &Messages,
    m: &Metrics,
) -> Verdict {
    callouts
        .run(&view(estimate), &identity(), Prompt::Text(messages), m)
        .await
}

#[tokio::test]
async fn every_entry_that_allows_lets_the_request_on_with_a_record_each() {
    // Arrange
    let (a, b) = (answering(allow(), 1).await, answering(allow(), 1).await);
    let callouts = PolicyCallouts::from_entries(vec![
        entry("first", &a, OnFailure::Deny, Grants::default()),
        entry("second", &b, OnFailure::Deny, Grants::default()),
    ]);
    let m = metrics(&["first", "second"]);

    // Act
    let verdict = run(&callouts, false, &Messages::default(), &m).await;

    // Assert
    assert!(verdict.refusal.is_none());
    assert!(!verdict.skipped);
    let outcomes: Vec<_> = verdict
        .records
        .iter()
        .map(|r| (&*r.name, r.outcome))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("first", CallOutcome::Allowed),
            ("second", CallOutcome::Allowed)
        ]
    );
    assert_eq!(calls(&m, "first", "allowed"), "1");
}

#[tokio::test]
async fn the_first_denial_ends_the_run_and_later_entries_are_never_called() {
    // Arrange
    let first = answering(deny("outside_office_hours"), 1).await;
    let second = answering(allow(), 0).await;
    let callouts = PolicyCallouts::from_entries(vec![
        entry("office-hours", &first, OnFailure::Skip, Grants::default()),
        entry("model-ban", &second, OnFailure::Deny, Grants::default()),
    ]);
    let m = metrics(&["office-hours", "model-ban"]);

    // Act
    let verdict = run(&callouts, false, &Messages::default(), &m).await;

    // Assert
    match verdict.refusal {
        Some(GatewayError::CalloutDenied { callout, reason }) => {
            assert_eq!(&*callout, "office-hours");
            assert_eq!(&*reason, "outside_office_hours");
        }
        other => panic!("expected a denial, got {other:?}"),
    }
    assert_eq!(verdict.records.len(), 1);
    assert_eq!(verdict.records[0].reason(), Some(ReasonCode::CalloutDenied));
    assert_eq!(calls(&m, "office-hours", "denied"), "1");
    second.verify().await;
}

#[tokio::test]
async fn a_malformed_denial_refuses_as_invalid_reason_even_under_skip() {
    // Arrange: a deny with an unknown field is malformed, still a denial.
    let server = answering(
        ResponseTemplate::new(200)
            .set_body_string(r#"{"decision":"deny","reason":"no","extra":1}"#),
        1,
    )
    .await;
    let callouts = PolicyCallouts::from_entries(vec![entry(
        "office-hours",
        &server,
        OnFailure::Skip,
        Grants::default(),
    )]);

    // Act
    let verdict = run(&callouts, false, &Messages::default(), &metrics(&[])).await;

    // Assert
    assert!(!verdict.skipped);
    match verdict.refusal {
        Some(GatewayError::CalloutDenied { reason, .. }) => assert_eq!(&*reason, "invalid_reason"),
        other => panic!("expected a denial, got {other:?}"),
    }
    assert_eq!(
        verdict.records[0].callout_reason.as_deref(),
        Some("invalid_reason")
    );
}

#[tokio::test]
async fn a_failure_under_deny_is_a_retryable_refusal() {
    // Arrange
    let server = answering(ResponseTemplate::new(500), 1).await;
    let callouts = PolicyCallouts::from_entries(vec![entry(
        "office-hours",
        &server,
        OnFailure::Deny,
        Grants::default(),
    )]);
    let m = metrics(&["office-hours"]);

    // Act
    let verdict = run(&callouts, false, &Messages::default(), &m).await;

    // Assert
    assert!(matches!(
        verdict.refusal,
        Some(GatewayError::CalloutUnavailable { .. })
    ));
    assert_eq!(verdict.records[0].outcome, CallOutcome::Failed);
    assert_eq!(calls(&m, "office-hours", "failed"), "1");
}

#[tokio::test]
async fn a_failure_under_skip_lets_the_request_on_flagged_and_the_next_entry_runs() {
    // Arrange
    let broken = answering(ResponseTemplate::new(503), 1).await;
    let next = answering(allow(), 1).await;
    let callouts = PolicyCallouts::from_entries(vec![
        entry("flaky", &broken, OnFailure::Skip, Grants::default()),
        entry("model-ban", &next, OnFailure::Deny, Grants::default()),
    ]);
    let m = metrics(&["flaky", "model-ban"]);

    // Act
    let verdict = run(&callouts, false, &Messages::default(), &m).await;

    // Assert
    assert!(verdict.refusal.is_none());
    assert!(verdict.skipped);
    assert_eq!(verdict.records[0].outcome, CallOutcome::Skipped);
    assert_eq!(verdict.records[1].outcome, CallOutcome::Allowed);
    assert_eq!(calls(&m, "flaky", "skipped"), "1");
}

#[tokio::test]
async fn a_projection_over_the_cap_is_refused_before_any_call_even_under_skip() {
    // Arrange: a read_prompt entry, and text past 1 MiB.
    let server = answering(allow(), 0).await;
    let callouts = PolicyCallouts::from_entries(vec![entry(
        "content-check",
        &server,
        OnFailure::Skip,
        Grants {
            identity: false,
            prompt: true,
        },
    )]);
    let messages = Messages {
        parts: vec![MessageText {
            role: Role::User,
            text: "a".repeat(crate::callout::MAX_PROJECTION_BYTES),
        }],
        omitted: 0,
    };
    let m = metrics(&["content-check"]);

    // Act
    let verdict = run(&callouts, false, &messages, &m).await;

    // Assert
    assert!(matches!(
        verdict.refusal,
        Some(GatewayError::CalloutRequestTooLarge { .. })
    ));
    assert!(!verdict.skipped);
    assert_eq!(calls(&m, "content-check", "too_large"), "1");
    server.verify().await;
}

/// The body of the one call `server` received.
async fn sent(server: &MockServer) -> String {
    let requests = server.received_requests().await.expect("recorded");
    String::from_utf8(requests[0].body.clone()).expect("UTF-8")
}

#[tokio::test]
async fn the_message_text_goes_only_to_entries_granted_read_prompt() {
    // Arrange
    let plain = answering(allow(), 1).await;
    let reader = answering(allow(), 1).await;
    let callouts = PolicyCallouts::from_entries(vec![
        entry("plain", &plain, OnFailure::Deny, Grants::default()),
        entry(
            "reader",
            &reader,
            OnFailure::Deny,
            Grants {
                identity: false,
                prompt: true,
            },
        ),
    ]);
    let messages = Messages {
        parts: vec![MessageText {
            role: Role::User,
            text: "the secret plan".to_owned(),
        }],
        omitted: 0,
    };

    // Act
    run(&callouts, false, &messages, &metrics(&[])).await;

    // Assert
    assert!(!sent(&plain).await.contains("the secret plan"));
    assert!(sent(&reader).await.contains("the secret plan"));
    assert!(callouts.needs_prompt());
}

#[tokio::test]
async fn calls_made_for_an_estimate_count_as_estimate() {
    // Arrange
    let server = answering(deny("no"), 1).await;
    let callouts = PolicyCallouts::from_entries(vec![entry(
        "office-hours",
        &server,
        OnFailure::Deny,
        Grants::default(),
    )]);
    let m = metrics(&["office-hours"]);

    // Act
    let verdict = run(&callouts, true, &Messages::default(), &m).await;

    // Assert: the estimate still reports the denial, counted apart.
    assert!(matches!(
        verdict.refusal,
        Some(GatewayError::CalloutDenied { .. })
    ));
    assert_eq!(calls(&m, "office-hours", "estimate"), "1");
    assert_eq!(calls(&m, "office-hours", "denied"), "0");
}

#[test]
fn no_entries_means_the_slot_does_nothing() {
    let callouts = PolicyCallouts::default();

    assert!(callouts.is_empty());
    assert!(!callouts.needs_prompt());
}

#[tokio::test]
async fn text_too_large_refuses_at_the_first_entry_that_reads_it_after_calling_those_before() {
    // Arrange: a metadata entry that allows, then one that reads the text.
    let first = answering(allow(), 1).await;
    let reader = answering(allow(), 0).await;
    let callouts = PolicyCallouts::from_entries(vec![
        entry("first", &first, OnFailure::Skip, Grants::default()),
        entry(
            "reader",
            &reader,
            OnFailure::Skip,
            Grants {
                identity: false,
                prompt: true,
            },
        ),
    ]);
    let m = metrics(&["first", "reader"]);

    // Act
    let verdict = callouts
        .run(&view(false), &identity(), Prompt::TooLarge, &m)
        .await;

    // Assert: the first was called; the reader refused under `skip` too,
    // with nothing sent to it.
    assert!(matches!(
        verdict.refusal,
        Some(GatewayError::CalloutRequestTooLarge { ref callout }) if &**callout == "reader"
    ));
    assert_eq!(
        verdict
            .records
            .iter()
            .map(|r| (&*r.name, r.outcome))
            .collect::<Vec<_>>(),
        [
            ("first", CallOutcome::Allowed),
            ("reader", CallOutcome::TooLarge)
        ]
    );
    assert_eq!(calls(&m, "reader", "too_large"), "1");
}
