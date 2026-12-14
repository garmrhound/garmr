//! Settling a forwarded model nothing prices ([`Admission::unpriced`]):
//! real tokens, $0, flagged `unpriced`, so it can be back-priced later.

use std::{sync::Arc, time::Duration};

use axum::http::StatusCode;

use super::*;
use crate::{
    budget::{Estimate, test_support::admission},
    identity::test_support::alice,
    pricing::{Catalog, PriceBook, UNPRICED_FLAG},
    record::BodyEnd,
};

const FORWARDED: &str = "gpt-5.4-nano";

/// A strict ticket for a forwarded model OpenAI's catalog doesn't list:
/// 1,016 tokens held, $0.
fn unpriced_ticket() -> Admission {
    Admission {
        started_at: time::macros::utc_datetime!(2026-11-15 12:00),
        estimate: Estimate {
            input_tokens: 1_000,
            output_tokens: 16,
            web_searches: 0,
            web_fetches: 0,
        },
        estimated_cost: Micros::ZERO,
        held: Micros::ZERO,
        held_tokens: 1_016,
        model_listed: false,
        unpriced: true,
        prices: Some(Arc::new(PriceBook::new(
            Arc::new(Catalog::built_in_named("openai").expect("catalog")),
            Vec::new(),
        ))),
        ..admission()
    }
}

/// A completed, certain 200 for the forwarded model, reporting `model`.
fn completed(model: &str, input: u64, output: u64) -> UsageRecord {
    UsageRecord {
        request_id: "req_garmr_1".into(),
        identity: Arc::new(alice()),
        provider: Some("openai".into()),
        model: Some(FORWARDED.into()),
        alias: None,
        response_model: Some(model.into()),
        status: Some(StatusCode::OK),
        upstream_status: Some(StatusCode::OK),
        stream: false,
        usage: Some(Usage {
            input_tokens: input,
            output_tokens: output,
            ..Usage::OPENAI_ZERO
        }),
        outcome: Some(StreamOutcome::Completed),
        body_end: Some(BodyEnd::Complete),
        usage_uncertain: false,
        latency: Duration::from_millis(5),
        admission: Some(unpriced_ticket()),
        upstream_request_id: Some("req_up".into()),
        decisions: Vec::new(),
        #[cfg(feature = "mcp")]
        tool_call_outcome: None,
    }
}

#[test]
fn a_completed_unpriced_request_counts_its_real_tokens_at_nothing_and_is_flagged() {
    // Arrange: the response names a dated snapshot, also unlisted.
    let record = completed("gpt-5.4-nano-2026-03-17", 12, 5);

    // Act
    let settled = budget_spend(&record).expect("settled");

    // Assert
    assert_eq!(settled.outcome, SettleOutcome::Completed);
    assert_eq!(settled.amount, Micros::ZERO);
    assert_eq!(settled.tokens, 17);
    assert_eq!(settled.flags, [UNPRICED_FLAG]);
    assert!(settled.notes.unpriced);
    assert_eq!(settled.override_version, None);
}

#[test]
fn an_uncertain_unpriced_stream_counts_the_token_estimate_and_is_still_flagged() {
    // Arrange: a stream that ended with no usage chunk.
    let record = UsageRecord {
        stream: true,
        usage: None,
        usage_uncertain: true,
        ..completed(FORWARDED, 0, 0)
    };

    // Act
    let settled = budget_spend(&record).expect("settled");

    // Assert: the 1,016 held tokens, $0, flagged for back-pricing.
    assert_eq!(settled.outcome, SettleOutcome::Incomplete);
    assert_eq!(settled.amount, Micros::ZERO);
    assert_eq!(settled.tokens, 1_016);
    assert!(
        settled.flags.contains(&UNPRICED_FLAG),
        "{:?}",
        settled.flags
    );
    assert!(settled.flags.contains(&"counted_estimate"));
    assert!(settled.notes.unpriced);
}

#[test]
fn a_cut_short_unpriced_request_counts_the_larger_of_the_estimate_and_what_it_used() {
    // Arrange
    let record = UsageRecord {
        outcome: Some(StreamOutcome::Truncated),
        ..completed(FORWARDED, 2_000, 10)
    };

    // Act
    let settled = budget_spend(&record).expect("settled");

    // Assert
    assert_eq!(settled.amount, Micros::ZERO);
    assert_eq!(settled.tokens, 2_010);
    assert!(settled.flags.contains(&UNPRICED_FLAG));
}

#[test]
fn a_forwarded_request_whose_response_names_a_priced_model_is_priced() {
    // Arrange: an alias that resolved to a listed model.
    let record = completed("gpt-6-luna", 1_000, 1_000);

    // Act
    let settled = budget_spend(&record).expect("settled");

    // Assert: never left at $0 when a price exists. The $0 estimate is no
    // estimate, so going past it isn't flagged.
    assert_eq!(settled.outcome, SettleOutcome::Completed);
    assert!(settled.amount > Micros::ZERO);
    assert!(!settled.notes.unpriced);
    assert!(!settled.flags.contains(&UNPRICED_FLAG));
    assert!(
        !settled.flags.contains(&"exceeded_estimate"),
        "{:?}",
        settled.flags
    );
}

#[test]
fn an_unpriced_ticket_that_was_never_sent_or_failed_counts_nothing_unflagged() {
    // Arrange
    let not_sent = UsageRecord {
        upstream_status: None,
        usage: None,
        ..completed(FORWARDED, 0, 0)
    };
    let failed = UsageRecord {
        upstream_status: Some(StatusCode::BAD_REQUEST),
        usage: None,
        ..completed(FORWARDED, 0, 0)
    };

    // Act
    let not_sent = budget_spend(&not_sent).expect("settled");
    let failed = budget_spend(&failed).expect("settled");

    // Assert: nothing used, so nothing to back-price.
    assert_eq!((not_sent.amount, not_sent.tokens), (Micros::ZERO, 0));
    assert_eq!(not_sent.outcome, SettleOutcome::NotSent);
    assert_eq!(failed.outcome, SettleOutcome::UpstreamError);
    assert!(!failed.flags.contains(&UNPRICED_FLAG));
}

#[test]
fn a_priced_ticket_never_settles_at_an_unflagged_zero_for_an_unknown_model() {
    // Arrange: an ordinary (priced) OpenAI ticket whose response names a
    // model the catalog doesn't list.
    let record = UsageRecord {
        admission: Some(Admission {
            unpriced: false,
            model_listed: true,
            estimated_cost: Micros::new(900),
            held: Micros::new(900),
            ..unpriced_ticket()
        }),
        ..completed("gpt-unknown", 10, 10)
    };

    // Act
    let settled = budget_spend(&record).expect("settled");

    // Assert: its estimate, as today.
    assert_eq!(settled.amount, Micros::new(900));
    assert!(!settled.flags.contains(&UNPRICED_FLAG));
    assert!(settled.flags.contains(&"unknown_model"));
}

#[test]
fn every_zero_settle_with_tokens_on_an_unpriced_ticket_is_flagged() {
    // Arrange: cut short with no tokens reported by a priced alias, so the
    // known part prices to $0 and the estimate's tokens stand.
    let record = UsageRecord {
        outcome: Some(StreamOutcome::Truncated),
        ..completed("gpt-6-luna", 0, 0)
    };

    // Act
    let settled = budget_spend(&record).expect("settled");

    // Assert
    assert_eq!(settled.amount, Micros::ZERO);
    assert_eq!(settled.tokens, 1_016);
    assert!(
        settled.flags.contains(&UNPRICED_FLAG),
        "{:?}",
        settled.flags
    );
    assert!(settled.notes.unpriced);
}

#[test]
fn a_request_a_callout_was_skipped_for_is_flagged_callout_skipped() {
    // Arrange: one record whose admit phase skipped a failing callout, one
    // whose callout allowed, one with a skipped row that names no callout.
    let row = |outcome: &'static str, callout: Option<&str>| crate::record::DecisionRow {
        phase: "admit",
        outcome,
        provider: Some("openai".to_owned()),
        reason: None,
        status: None,
        alias: None,
        callout: callout.map(str::to_owned),
        callout_reason: None,
        at: time::UtcDateTime::now(),
    };
    let skipped = UsageRecord {
        decisions: vec![row("skipped", Some("flaky")), row("admitted", None)],
        ..completed("gpt-5.4-nano", 12, 5)
    };
    let allowed = UsageRecord {
        decisions: vec![row("allowed", Some("flaky"))],
        ..completed("gpt-5.4-nano", 12, 5)
    };
    let nameless = UsageRecord {
        decisions: vec![row("skipped", None)],
        ..completed("gpt-5.4-nano", 12, 5)
    };

    // Act
    let flags = |record: &UsageRecord| budget_spend(record).expect("settled").flags;

    // Assert
    assert!(flags(&skipped).contains(&CALLOUT_SKIPPED_FLAG));
    assert!(!flags(&allowed).contains(&CALLOUT_SKIPPED_FLAG));
    assert!(!flags(&nameless).contains(&CALLOUT_SKIPPED_FLAG));
}
