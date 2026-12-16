use std::{collections::HashMap, sync::Arc, time::Duration};

use axum::http::StatusCode;
use time::macros::utc_datetime;

use super::*;
use crate::{
    budget::{
        AdmitFacts, BudgetScope, RequestFacts,
        rules::{BudgetVersion, OrgRules, PolicyVersion, Target},
    },
    control::{ControlSnapshot, KeyRecord},
    identity::{hash_key, test_support::alice},
    money::Micros,
    period::Period,
    pricing::{Catalog, PriceBook, PriceBooks, Priced},
    record::BodyEnd,
    request_id::RequestId,
    usage::{StreamOutcome, Usage},
};

const AT: UtcDateTime = utc_datetime!(2026-11-06 12:00);
const BODY: &str = r#"{"model":"claude-haiku-5-5","max_tokens":1000,"messages":[]}"#;

fn book() -> Arc<PriceBook> {
    Arc::new(PriceBook::new(
        Arc::new(Catalog::built_in().expect("catalog")),
        Vec::new(),
    ))
}

/// What one test request holds under strict enforcement.
fn estimate() -> Micros {
    let facts = RequestFacts::parse(BODY.as_bytes()).expect("facts");
    crate::budget::estimate::cost(&book(), &facts, BODY.len(), AT, 10)
        .expect("priced")
        .amount
}

/// Alice's org with a daily developer budget of `limit`, under
/// `enforcement`.
fn gate(limit: Micros, enforcement: Enforcement) -> (MemoryBudgetGate, MemorySink) {
    let who = alice();
    let rules = OrgRules {
        budgets: vec![BudgetVersion {
            target: Target::Developer(who.membership_id),
            period: Period::Daily,
            limit_micros: Some(limit),
            limit_tokens: None,
            enabled: true,
            effective_from: UtcDateTime::MIN,
        }],
        policies: vec![PolicyVersion {
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: Some(enforcement),
            effective_from: UtcDateTime::MIN,
        }],
        rate_limits: Vec::new(),
        prices: PriceBooks::new([book()]),
    };
    let snapshot = ControlSnapshot::new([KeyRecord {
        key_sha256: hash_key("sk-garmr-test-alice"),
        identity: Arc::new(who.clone()),
        expires_at: None,
    }])
    .with_rules(HashMap::from([(who.org_id, Arc::new(rules))]));
    memory_store(Arc::new(ControlCache::new(snapshot)), 10)
}

async fn admit_at(gate: &MemoryBudgetGate, at: UtcDateTime) -> Result<Admission, AdmitError> {
    let facts = AdmitFacts::from(RequestFacts::parse(BODY.as_bytes()).expect("facts"));
    let (request_id, who) = (RequestId::generate(), alice());
    gate.admit(AdmitRequest {
        request_id: &request_id,
        identity: &who,
        provider: crate::provider::ANTHROPIC,
        facts: &facts,
        body_len: BODY.len(),
        started_at: at,
        forwarded: false,
        alternates: &[],
    })
    .await
}

async fn admit(gate: &MemoryBudgetGate) -> Result<Admission, AdmitError> {
    admit_at(gate, AT).await
}

/// What the developer has spent today, as the gate reports it.
async fn spent(gate: &MemoryBudgetGate, limit: Micros) -> Micros {
    let view = gate.remaining(&alice(), AT).await.expect("view");
    let left = view.budgets[0].remaining_micros.expect("a dollar limit");
    limit.checked_sub(left).expect("in range")
}

/// The record of `admission`'s request: completed with `usage`, or never
/// sent (`None`).
fn record(admission: Admission, usage: Option<Usage>) -> UsageRecord {
    let sent = usage.is_some();
    UsageRecord {
        request_id: "req_garmr_1".into(),
        identity: Arc::new(alice()),
        provider: Some("anthropic".into()),
        model: Some("claude-haiku-5-5".into()),
        alias: None,
        response_model: sent.then(|| "claude-haiku-5-5".into()),
        status: Some(StatusCode::OK),
        upstream_status: sent.then_some(StatusCode::OK),
        stream: false,
        usage,
        outcome: sent.then_some(StreamOutcome::Completed),
        body_end: sent.then_some(BodyEnd::Complete),
        usage_uncertain: false,
        latency: Duration::from_millis(5),
        admission: Some(admission),
        upstream_request_id: None,
        decisions: Vec::new(),
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::ANTHROPIC_ZERO
    }
}

#[tokio::test]
async fn strict_holds_the_estimate_at_admission() {
    // Arrange
    let limit = Micros::new(1_000_000);
    let (gate, _sink) = gate(limit, Enforcement::Strict);

    // Act
    let admission = admit(&gate).await.expect("admitted");

    // Assert
    assert_eq!(admission.enforcement, Enforcement::Strict);
    assert_eq!(admission.held, estimate());
    assert!(!admission.during_outage);
    assert_eq!(spent(&gate, limit).await, estimate());
    assert_eq!(
        admission.view.budgets[0].remaining_micros,
        limit.checked_sub(estimate()),
        "the view counts the request's own hold"
    );
}

#[tokio::test]
async fn settling_moves_the_counters_to_exactly_what_the_response_cost() {
    // Arrange
    let limit = Micros::new(1_000_000);
    let (gate, sink) = gate(limit, Enforcement::Strict);
    let admission = admit(&gate).await.expect("admitted");
    let used = usage(120, 30);
    let Priced::Cost { amount, .. } = book().price(Some("claude-haiku-5-5"), &used, AT) else {
        panic!("priced");
    };

    // Act
    sink.record(record(admission, Some(used)));

    // Assert
    assert!(amount < estimate(), "the hold was larger than the cost");
    assert_eq!(spent(&gate, limit).await, amount);
}

#[tokio::test]
async fn a_request_never_sent_releases_its_whole_hold() {
    // Arrange
    let limit = Micros::new(1_000_000);
    let (gate, sink) = gate(limit, Enforcement::Strict);
    let admission = admit(&gate).await.expect("admitted");

    // Act
    sink.record(record(admission, None));

    // Assert
    assert_eq!(spent(&gate, limit).await, Micros::ZERO);
}

#[tokio::test]
async fn strict_refuses_a_request_that_no_longer_fits_and_holds_nothing_for_it() {
    // Arrange: room for two holds, not three.
    let limit = Micros::new(estimate().get() * 2 + estimate().get() / 2);
    let (gate, _sink) = gate(limit, Enforcement::Strict);

    // Act
    let first = admit(&gate).await;
    let second = admit(&gate).await;
    let third = admit(&gate).await;

    // Assert
    assert!(first.is_ok() && second.is_ok());
    assert_eq!(
        third,
        Err(AdmitError::Exhausted {
            scope: BudgetScope::Developer,
            period: Period::Daily,
        })
    );
    assert_eq!(
        spent(&gate, limit).await,
        Micros::new(estimate().get() * 2),
        "the refusal held nothing"
    );
}

#[tokio::test]
async fn strict_refuses_a_request_bigger_than_the_whole_budget() {
    // Arrange
    let (gate, _sink) = gate(Micros::new(1), Enforcement::Strict);

    // Act
    let refused = admit(&gate).await;

    // Assert
    assert!(matches!(refused, Err(AdmitError::Exhausted { .. })));
    assert_eq!(spent(&gate, Micros::new(1)).await, Micros::ZERO);
}

#[tokio::test]
async fn loose_holds_nothing_and_refuses_only_a_used_up_budget() {
    // Arrange: one completed request costs more than the whole budget.
    let limit = Micros::new(1);
    let (gate, sink) = gate(limit, Enforcement::Loose);

    // Act
    let first = admit(&gate).await.expect("loose admits with room left");
    let held = spent(&gate, limit).await;
    sink.record(record(first, Some(usage(120, 30))));
    let second = admit(&gate).await;

    // Assert
    assert_eq!(held, Micros::ZERO);
    assert!(matches!(second, Err(AdmitError::Exhausted { .. })));
}

#[tokio::test]
async fn the_daily_budget_starts_again_at_utc_midnight() {
    // Arrange: the day's budget used up a second before midnight.
    let limit = estimate();
    let (gate, _sink) = gate(limit, Enforcement::Strict);
    let before = utc_datetime!(2026-11-06 23:59:59);
    let after = utc_datetime!(2026-11-07 00:00:00);
    admit_at(&gate, before).await.expect("first fits exactly");

    // Act
    let same_day = admit_at(&gate, before).await;
    let next_day = admit_at(&gate, after).await;

    // Assert
    assert!(matches!(same_day, Err(AdmitError::Exhausted { .. })));
    assert!(next_day.is_ok(), "a new day has a new counter");
}

#[tokio::test]
async fn a_provider_without_a_price_book_is_refused() {
    // Arrange
    let (gate, _sink) = gate(Micros::new(1_000_000), Enforcement::Strict);
    let facts = AdmitFacts::from(RequestFacts::parse(BODY.as_bytes()).expect("facts"));
    let (request_id, who) = (RequestId::generate(), alice());

    // Act
    let refused = gate
        .admit(AdmitRequest {
            request_id: &request_id,
            identity: &who,
            provider: "ollama",
            facts: &facts,
            body_len: BODY.len(),
            started_at: AT,
            forwarded: false,
            alternates: &[],
        })
        .await;

    // Assert
    assert_eq!(refused, Err(AdmitError::NoPriceBook));
}

#[tokio::test]
async fn an_org_missing_from_the_snapshot_is_never_admitted() {
    // Arrange: a snapshot with the key but no rules.
    let snapshot = ControlSnapshot::new([KeyRecord {
        key_sha256: hash_key("sk-garmr-test-alice"),
        identity: Arc::new(alice()),
        expires_at: None,
    }]);
    let (gate, _sink) = memory_store(Arc::new(ControlCache::new(snapshot)), 10);

    // Act
    let refused = admit(&gate).await;
    let view = gate.remaining(&alice(), AT).await;

    // Assert
    assert_eq!(refused, Err(AdmitError::StoreUnavailable));
    assert_eq!(view, Err(AdmitError::StoreUnavailable));
}

#[tokio::test]
async fn a_record_without_a_ticket_moves_nothing() {
    // Arrange
    let limit = Micros::new(1_000_000);
    let (gate, sink) = gate(limit, Enforcement::Strict);
    let admission = admit(&gate).await.expect("admitted");
    let ticketless = UsageRecord {
        admission: None,
        ..record(admission, Some(usage(1_000_000, 0)))
    };

    // Act
    sink.record(ticketless);

    // Assert
    assert_eq!(spent(&gate, limit).await, estimate());
}

#[tokio::test]
async fn refusals_are_counted_with_their_reason() {
    // Arrange
    let (gate, _sink) = gate(Micros::new(1), Enforcement::Strict);
    let metrics = Arc::new(Metrics::new(false));
    gate.attach_metrics(Arc::clone(&metrics));

    // Act
    let _ = admit(&gate).await;

    // Assert
    let text = crate::metrics::render(&metrics, &crate::metrics::Gauges::default());
    assert!(
        text.lines()
            .any(|line| line.contains("reason=\"budget_exhausted\"") && line.ends_with(" 1")),
        "{text}"
    );
}

/// An alias-style request: `BODY` to Anthropic, then the same body for
/// `model` at `provider` as its one alternate (5a slice 5, part 3b).
async fn admit_with_alternate(
    gate: &MemoryBudgetGate,
    provider: &str,
    model: &str,
) -> Result<Admission, AdmitError> {
    let facts = AdmitFacts::from(RequestFacts::parse(BODY.as_bytes()).expect("facts"));
    let other = BODY.replace("claude-haiku-5-5", model);
    let alternates = [crate::budget::Alternate {
        provider: provider.to_owned(),
        facts: AdmitFacts::from(RequestFacts::parse(other.as_bytes()).expect("facts")),
    }];
    let (request_id, who) = (RequestId::generate(), alice());
    gate.admit(AdmitRequest {
        request_id: &request_id,
        identity: &who,
        provider: crate::provider::ANTHROPIC,
        facts: &facts,
        body_len: BODY.len(),
        started_at: AT,
        forwarded: false,
        alternates: &alternates,
    })
    .await
}

#[tokio::test]
async fn a_request_with_a_dearer_alternate_holds_the_dearer_reservation() {
    // Arrange: the alternate asks a dearer model, the same caps.
    let limit = Micros::new(1_000_000_000);
    let (gate, _sink) = gate(limit, Enforcement::Strict);
    let dearer_body = BODY.replace("claude-haiku-5-5", "claude-opus-5-5");
    let dearer = crate::budget::estimate::cost(
        &book(),
        &RequestFacts::parse(dearer_body.as_bytes()).expect("facts"),
        BODY.len(),
        AT,
        10,
    )
    .expect("priced")
    .amount;
    assert!(dearer > estimate(), "the test needs a dearer alternate");

    // Act
    let admission = admit_with_alternate(&gate, crate::provider::ANTHROPIC, "claude-opus-5-5")
        .await
        .expect("admitted");

    // Assert: held at the dearer, counted at it, while the estimate (what
    // settlement counts when the usage is unknown) is the first target's.
    assert_eq!(admission.held, dearer);
    assert_eq!(admission.estimated_cost, estimate());
    assert_eq!(spent(&gate, limit).await, dearer);
}

#[tokio::test]
async fn a_request_with_a_cheaper_alternate_holds_its_own_reservation() {
    // Arrange
    let limit = Micros::new(1_000_000_000);
    let (gate, _sink) = gate(limit, Enforcement::Strict);

    // Act: the alternate is the same model, so no dearer.
    let admission = admit_with_alternate(&gate, crate::provider::ANTHROPIC, "claude-haiku-5-5")
        .await
        .expect("admitted");

    // Assert
    assert_eq!(admission.held, estimate());
    assert_eq!(spent(&gate, limit).await, estimate());
}

#[tokio::test]
async fn an_alternate_whose_provider_has_no_price_book_is_refused_holding_nothing() {
    // Arrange
    let limit = Micros::new(1_000_000_000);
    let (gate, _sink) = gate(limit, Enforcement::Strict);

    // Act
    let refused = admit_with_alternate(&gate, "ollama", "llama3.1").await;

    // Assert
    assert_eq!(refused, Err(AdmitError::NoPriceBook));
    assert_eq!(spent(&gate, limit).await, Micros::ZERO);
}

#[tokio::test]
async fn a_dearer_alternate_that_would_pass_the_cap_is_refused() {
    // Arrange: room for the first target's hold, not the alternate's.
    let limit = estimate();
    let (gate, _sink) = gate(limit, Enforcement::Strict);

    // Act
    let refused = admit_with_alternate(&gate, crate::provider::ANTHROPIC, "claude-opus-5-5").await;

    // Assert
    assert!(
        matches!(refused, Err(AdmitError::Exhausted { .. })),
        "{refused:?}"
    );
    assert_eq!(spent(&gate, limit).await, Micros::ZERO);
}

#[tokio::test]
async fn a_loose_request_with_alternates_holds_nothing() {
    // Arrange
    let limit = Micros::new(1_000_000_000);
    let (gate, _sink) = gate(limit, Enforcement::Loose);

    // Act
    let admission = admit_with_alternate(&gate, crate::provider::ANTHROPIC, "claude-opus-5-5")
        .await
        .expect("admitted");

    // Assert
    assert_eq!(admission.held, Micros::ZERO);
    assert_eq!(admission.held_tokens, 0);
}

/// `BODY` to `provider`, priced without admitting.
fn price_for(gate: &MemoryBudgetGate, provider: &str) -> Result<Option<Micros>, AdmitError> {
    let facts = AdmitFacts::from(RequestFacts::parse(BODY.as_bytes()).expect("facts"));
    let (request_id, who) = (RequestId::generate(), alice());
    gate.price(&AdmitRequest {
        request_id: &request_id,
        identity: &who,
        provider,
        facts: &facts,
        body_len: BODY.len(),
        started_at: AT,
        forwarded: false,
        alternates: &[],
    })
}

#[tokio::test]
async fn price_is_admission_s_estimate_and_holds_or_counts_nothing() {
    // Arrange: a budget the estimate alone would pass, and metrics.
    let limit = Micros::new(1);
    let (gate, _sink) = gate(limit, Enforcement::Strict);
    let metrics = Arc::new(Metrics::new(false));
    gate.attach_metrics(Arc::clone(&metrics));

    // Act
    let priced = price_for(&gate, crate::provider::ANTHROPIC);

    // Assert: the same figure admission would carry, though admission
    // would refuse; nothing held, no refusal counted.
    assert_eq!(priced, Ok(Some(estimate())));
    let view = gate.remaining(&alice(), AT).await.expect("view");
    assert_eq!(view.budgets[0].remaining_micros, Some(limit));
    let text = crate::metrics::render(&metrics, &crate::metrics::Gauges::default());
    assert!(
        !text
            .lines()
            .any(|line| line.contains("reason=\"budget_exhausted\"") && line.ends_with(" 1")),
        "{text}"
    );
}

#[test]
fn price_refuses_what_admission_refuses_before_reading_spend() {
    // Arrange
    let (gate, _sink) = gate(Micros::new(1_000_000), Enforcement::Strict);

    // Act
    let refused = price_for(&gate, "ollama");

    // Assert
    assert_eq!(refused, Err(AdmitError::NoPriceBook));
}

#[cfg(feature = "mcp")]
#[tokio::test]
async fn consume_ignores_tool_call_events_even_with_an_admission() {
    // Arrange: a loose gate whose counters start at zero, and a record
    // carrying an admission that would move the counter if settled.
    let limit = Micros::new(1_000_000);
    let (gate, sink) = gate(limit, Enforcement::Loose);
    let admission = admit(&gate).await.expect("admitted");
    assert_eq!(spent(&gate, limit).await, Micros::ZERO);
    let event = Completed::tool_call(record(admission, Some(usage(120, 30))));

    // Act
    sink.consume(&event);

    // Assert: defence in depth — counters stay at zero.
    assert_eq!(spent(&gate, limit).await, Micros::ZERO);
}
