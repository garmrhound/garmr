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
            #[cfg(feature = "mcp")]
            limit_tool_calls: None,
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
        #[cfg(feature = "mcp")]
        tool_call_outcome: None,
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

#[cfg(feature = "mcp")]
mod tool_call_tests {
    use super::*;
    use crate::{budget::ToolCallFacts, record::ToolCallOutcome};

    fn tool_gate(
        limit_tool_calls: Option<u64>,
        limit_micros: Option<Micros>,
        enforcement: Enforcement,
    ) -> (MemoryBudgetGate, MemorySink) {
        let who = alice();
        let rules = OrgRules {
            budgets: vec![BudgetVersion {
                target: Target::Developer(who.membership_id),
                period: Period::Daily,
                limit_micros,
                limit_tokens: None,
                limit_tool_calls,
                enabled: true,
                effective_from: AT,
            }],
            policies: vec![PolicyVersion {
                team_id: None,
                on_store_unavailable: None,
                on_budget_exhausted: None,
                on_unknown_model: None,
                enforcement: Some(enforcement),
                effective_from: AT,
            }],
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

    async fn admit_tool(
        gate: &MemoryBudgetGate,
        price: Option<Micros>,
    ) -> Result<Admission, AdmitError> {
        let who = alice();
        let id = RequestId::generate();
        let facts = AdmitFacts::ToolCall(ToolCallFacts {
            tool: "web".into(),
            price,
        });
        gate.admit(AdmitRequest {
            request_id: &id,
            identity: &who,
            provider: "search",
            facts: &facts,
            body_len: 0,
            started_at: AT,
            forwarded: false,
            alternates: &[],
        })
        .await
    }

    fn tool_record(admission: Admission, outcome: ToolCallOutcome) -> UsageRecord {
        UsageRecord {
            request_id: RequestId::generate().as_str().to_owned(),
            identity: Arc::new(alice()),
            provider: Some("search".into()),
            model: Some("web".into()),
            alias: None,
            response_model: None,
            status: Some(StatusCode::OK),
            upstream_status: Some(StatusCode::OK),
            stream: false,
            usage: None,
            outcome: None,
            body_end: Some(BodyEnd::Complete),
            usage_uncertain: false,
            latency: Duration::from_millis(5),
            admission: Some(admission),
            upstream_request_id: None,
            decisions: Vec::new(),
            tool_call_outcome: Some(outcome),
        }
    }

    #[tokio::test]
    async fn a_strict_tool_call_budget_holds_and_refuses_past_the_cap() {
        // Arrange: a 2-call daily budget, strict.
        let (gate, _sink) = tool_gate(Some(2), None, Enforcement::Strict);

        // Act: 2 calls admitted, 3rd refused.
        let first = admit_tool(&gate, None).await.expect("first");
        let second = admit_tool(&gate, None).await.expect("second");
        let third = admit_tool(&gate, None).await;

        // Assert
        assert_eq!(first.held_tool_calls, 1);
        assert_eq!(second.held_tool_calls, 1);
        assert_eq!(first.provider(), "search");
        assert!(first.unpriced);
        assert_eq!(
            third,
            Err(AdmitError::Exhausted {
                scope: BudgetScope::Developer,
                period: Period::Daily,
            })
        );
    }

    #[tokio::test]
    async fn a_zero_count_settlement_releases_a_strict_tool_call_hold() {
        // Arrange: 1-call cap; hold 1 call then settle as input_required (0 calls).
        let (gate, sink) = tool_gate(Some(1), Some(Micros::new(10_000)), Enforcement::Strict);
        let first = admit_tool(&gate, Some(Micros::new(10_000)))
            .await
            .expect("first");
        assert!(admit_tool(&gate, Some(Micros::new(10_000))).await.is_err());

        // Act: settle input_required -> releases both 1 call and $0.01.
        sink.record(tool_record(first, ToolCallOutcome::InputRequired));
        let followup = admit_tool(&gate, Some(Micros::new(10_000))).await;

        // Assert
        assert!(
            followup.is_ok(),
            "released hold must allow follow-up: {followup:?}"
        );
    }

    #[tokio::test]
    async fn a_loose_tool_call_budget_refuses_only_when_already_used_up() {
        // Arrange: 1-call cap, loose.
        let (gate, sink) = tool_gate(Some(1), None, Enforcement::Loose);

        // Act: two concurrent admissions succeed (loose holds nothing), then after
        // one settles complete, a third is refused.
        let first = admit_tool(&gate, None).await.expect("first");
        let second = admit_tool(&gate, None).await.expect("second");
        assert_eq!(first.held_tool_calls, 0);
        assert_eq!(second.held_tool_calls, 0);
        sink.record(tool_record(first, ToolCallOutcome::Complete));
        let third = admit_tool(&gate, None).await;

        // Assert
        assert_eq!(
            third,
            Err(AdmitError::Exhausted {
                scope: BudgetScope::Developer,
                period: Period::Daily,
            })
        );
    }

    #[tokio::test]
    async fn a_priced_tool_call_enforces_both_call_and_dollar_budgets() {
        // Arrange: 10-call cap, $0.01 dollar cap, tool priced at $0.01.
        let (gate, _sink) = tool_gate(Some(10), Some(Micros::new(10_000)), Enforcement::Strict);

        // Act: 1st call takes $0.01; 2nd call hits the dollar cap even with 9 calls left.
        let first = admit_tool(&gate, Some(Micros::new(10_000)))
            .await
            .expect("first");
        let second = admit_tool(&gate, Some(Micros::new(10_000))).await;

        // Assert
        assert_eq!(first.held, Micros::new(10_000));
        assert_eq!(first.held_tool_calls, 1);
        assert!(!first.unpriced);
        assert_eq!(
            second,
            Err(AdmitError::Exhausted {
                scope: BudgetScope::Developer,
                period: Period::Daily,
            })
        );
    }

    fn combined_gate(
        limit_micros: Option<Micros>,
        limit_tokens: Option<u64>,
        limit_tool_calls: Option<u64>,
        enforcement: Enforcement,
    ) -> (MemoryBudgetGate, MemorySink) {
        let who = alice();
        let rules = OrgRules {
            budgets: vec![BudgetVersion {
                target: Target::Developer(who.membership_id),
                period: Period::Daily,
                limit_micros,
                limit_tokens,
                limit_tool_calls,
                enabled: true,
                effective_from: AT,
            }],
            policies: vec![PolicyVersion {
                team_id: None,
                on_store_unavailable: None,
                on_budget_exhausted: None,
                on_unknown_model: None,
                enforcement: Some(enforcement),
                effective_from: AT,
            }],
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

    async fn admit_model(gate: &MemoryBudgetGate) -> Result<Admission, AdmitError> {
        let who = alice();
        let id = RequestId::generate();
        let body = br#"{"model":"claude-haiku-5-5","max_tokens":100}"#;
        let facts = AdmitFacts::Messages(
            crate::provider::anthropic::facts::RequestFacts::parse(body).expect("facts"),
        );
        gate.admit(AdmitRequest {
            request_id: &id,
            identity: &who,
            provider: "anthropic",
            facts: &facts,
            body_len: body.len(),
            started_at: AT,
            forwarded: false,
            alternates: &[],
        })
        .await
    }

    #[tokio::test]
    async fn a_reached_or_zero_tool_calls_cap_never_refuses_model_calls() {
        for enforcement in [Enforcement::Strict, Enforcement::Loose] {
            // Arrange: $100 + 1M tokens + 1 tool call; exhaust the tool-call cap.
            let (gate, sink) = combined_gate(
                Some(Micros::new(100_000_000)),
                Some(1_000_000),
                Some(1),
                enforcement,
            );
            let tool = admit_tool(&gate, None).await.expect("first tool call");
            if enforcement == Enforcement::Loose {
                sink.record(tool_record(tool, ToolCallOutcome::Complete));
            }
            assert!(admit_tool(&gate, None).await.is_err());

            // Act: a model call does not spend tool_calls, so it must still be admitted.
            let model = admit_model(&gate).await;

            // Assert
            assert!(
                model.is_ok(),
                "{enforcement:?}: reached tool_calls cap must not refuse model call: {model:?}"
            );

            // Arrange: zero tool-call cap blocks tools but never models.
            let (zero_gate, _) = combined_gate(
                Some(Micros::new(100_000_000)),
                Some(1_000_000),
                Some(0),
                enforcement,
            );
            assert!(admit_tool(&zero_gate, None).await.is_err());

            // Act & Assert
            let zero_model = admit_model(&zero_gate).await;
            assert!(
                zero_model.is_ok(),
                "{enforcement:?}: zero tool_calls cap must not refuse model call: {zero_model:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_reached_or_zero_tokens_cap_never_refuses_tool_calls() {
        for enforcement in [Enforcement::Strict, Enforcement::Loose] {
            // Arrange: $100 + 0 tokens + 50 tool calls.
            let (gate, _) = combined_gate(
                Some(Micros::new(100_000_000)),
                Some(0),
                Some(50),
                enforcement,
            );
            assert!(admit_model(&gate).await.is_err());

            // Act: a tool call does not spend tokens, so it must still be admitted.
            let tool = admit_tool(&gate, None).await;

            // Assert
            assert!(
                tool.is_ok(),
                "{enforcement:?}: zero tokens cap must not refuse tool call: {tool:?}"
            );
        }
    }
}
