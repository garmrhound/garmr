//! How much a finished request counts against its budgets. Pure: the
//! ledger writer applies it. Garmr only enforces budgets; Anthropic bills.
//!
//! | How the request ended | Counted |
//! |---|---|
//! | No ticket (refused, or never admitted) | nothing to settle |
//! | Never reached the provider | 0 (a strict hold is released) |
//! | The provider answered with an error status, nothing generated | 0, flagged `upstream_error` |
//! | 2xx, body complete, usage known and certain, model and every price dimension known | the priced actual; above the estimate it is flagged `exceeded_estimate` |
//! | Anything else (cut short, errored mid-stream, client gone, usage missing or uncertain, unpriced) | the larger of the estimate and the priced known part, flagged |
//!
//! **Unpriced tickets** ([`Admission::unpriced`]: a forwarded model nothing
//! prices) are the one deliberate exception to "never $0". Their estimate
//! is $0 and its tokens; complete and certain, they count the real tokens
//! at $0 (`completed`); otherwise the larger of the estimate's tokens and
//! the known ones, at $0. Either way they are flagged `unpriced` (and
//! `usage_detail` says so), for back-pricing (milestone 13). If the
//! response names a model the book prices, it is priced as usual.
//!
//! The provider's docs don't say whether an error status is billed, so
//! those entries are flagged for reconciliation (milestone 3) to check.
//! The estimate stands in for a strict hold and a loose ticket alike.

use super::Admission;
use crate::{
    money::Micros,
    pricing::{PriceNotes, Priced, UNPRICED_FLAG, Unpriced},
    record::{DecisionRow, UsageRecord},
    usage::{StreamOutcome, Usage},
};

/// The ledger flag on everything admitted or settled while the budget
/// store was down.
pub const DURING_OUTAGE_FLAG: &str = "during_outage";

/// Ledger flag: a `policy` callout failed and its entry's
/// `on_failure = "skip"` let the request go on (5c task 4): set when the
/// request's decision rows hold a skipped callout
/// ([`DecisionRow::is_callout_skip`]).
pub const CALLOUT_SKIPPED_FLAG: &str = "callout_skipped";

/// How a settled request ended, as stored in `ledger_entries.outcome`.
/// One more value is written outside this type: `hold_expired`
/// ([`crate::store::HOLD_EXPIRED`]), by the hold reaper, for a strict hold
/// settled at its estimate because its own settlement never came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettleOutcome {
    /// Complete, with usage the gateway trusts.
    Completed,
    /// Never reached the provider.
    NotSent,
    /// The provider answered with an error status.
    UpstreamError,
    /// Anything else: cut short, errored mid-stream, usage missing or unsure.
    Incomplete,
    /// An MCP `tools/call` answered `input_required`: counts 0, flagged
    /// `input_required` (ADR 0009 section 4).
    #[cfg(feature = "mcp")]
    InputRequired,
}

impl SettleOutcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::NotSent => "not_sent",
            Self::UpstreamError => "upstream_error",
            Self::Incomplete => "incomplete",
            #[cfg(feature = "mcp")]
            Self::InputRequired => "input_required",
        }
    }
}

/// What a request counts against its budgets in the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settlement {
    pub amount: Micros,
    pub tokens: u64,
    #[cfg(feature = "mcp")]
    pub tool_calls: u64,
    pub outcome: SettleOutcome,
    /// Short lowercase words, for the ledger's `flags`.
    pub flags: Vec<&'static str>,
    /// The price override used, for the ledger; `None` for catalog prices.
    pub override_version: Option<i64>,
    /// What the priced part rested on (`NONE` when nothing was priced),
    /// for the ledger's `usage_detail`. Its flags are already in `flags`.
    pub notes: PriceNotes,
}

/// The settlement for `record`, or `None` if it has no ticket.
#[must_use]
pub fn budget_spend(record: &UsageRecord) -> Option<Settlement> {
    let admission = record.admission.as_ref()?;
    let mut flags = Vec::new();
    if admission.over_limit {
        flags.push("over_limit");
    }
    if admission.during_outage {
        flags.push(DURING_OUTAGE_FLAG);
    }
    // Read from the request's own decision rows, which the recorder always
    // keeps (the decision store that persists them is best-effort, these
    // are not), so the flag and the record can't disagree.
    if record.decisions.iter().any(DecisionRow::is_callout_skip) {
        flags.push(CALLOUT_SKIPPED_FLAG);
    }
    #[cfg(feature = "mcp")]
    if let Some(tool_call) = &admission.tool_call {
        return Some(settle_tool_call(record, tool_call, flags));
    }
    let nothing = |outcome, flags| Settlement {
        amount: Micros::ZERO,
        tokens: 0,
        #[cfg(feature = "mcp")]
        tool_calls: 0,
        outcome,
        flags,
        override_version: None,
        notes: PriceNotes::NONE,
    };
    let unsure = record.usage_uncertain;
    match record.upstream_status {
        None if !unsure => return Some(nothing(SettleOutcome::NotSent, flags)),
        Some(status) if !status.is_success() && !unsure => {
            flags.push("upstream_error");
            return Some(nothing(SettleOutcome::UpstreamError, flags));
        }
        _ => {}
    }
    let priced = record
        .usage
        .as_ref()
        .zip(admission.prices.as_ref())
        .map(|(usage, prices)| {
            let price = prices.price_for(
                record.model.as_deref(),
                record.response_model.as_deref(),
                usage,
                admission.started_at,
            );
            (usage, price)
        });
    let complete = record.outcome == Some(StreamOutcome::Completed)
        && record.body_end == Some(crate::record::BodyEnd::Complete)
        && !unsure;
    if complete
        && admission.unpriced
        && let Some((usage, Priced::Unpriced(why))) = priced
    {
        return Some(unpriced(usage, why, flags));
    }
    if complete
        && let Some((
            usage,
            Priced::Cost {
                amount,
                override_version,
                notes,
            },
        )) = priced
    {
        flags.extend(notes.flags());
        // An unpriced ticket's $0 is no estimate: passing it isn't news.
        if amount > admission.estimated_cost && !admission.unpriced {
            flags.push("exceeded_estimate");
        }
        return Some(flag_unpriced(
            admission,
            Settlement {
                amount,
                tokens: usage.total_tokens(),
                #[cfg(feature = "mcp")]
                tool_calls: 0,
                outcome: SettleOutcome::Completed,
                flags,
                override_version,
                notes,
            },
        ));
    }
    flags.extend(incomplete_reasons(
        record,
        priced.as_ref().map(|(_, price)| *price),
    ));
    Some(fallback(admission, priced, flags))
}

/// Settlement for a counted MCP `tools/call` per ADR 0009 section 4:
/// - `complete` and `isError: true`: 1 call and its price (or $0 flagged `unpriced`);
/// - `input_required`: 0 calls, $0, flagged `input_required`;
/// - JSON-RPC protocol error (or upstream HTTP error): 0 calls, $0, flagged `upstream_error`;
/// - lost/unreadable answer after sending: 1 call and its price, flagged `usage_uncertain`;
/// - never sent: 0 calls, $0 (`not_sent`, releasing any strict hold).
#[cfg(feature = "mcp")]
fn settle_tool_call(
    record: &UsageRecord,
    tool_call: &crate::budget::ToolCallTicket,
    mut flags: Vec<&'static str>,
) -> Settlement {
    use crate::record::ToolCallOutcome;

    let zero = |outcome, flags| Settlement {
        amount: Micros::ZERO,
        tokens: 0,
        tool_calls: 0,
        outcome,
        flags,
        override_version: None,
        notes: PriceNotes::NONE,
    };
    let one = |outcome, mut flags: Vec<&'static str>| {
        let mut notes = PriceNotes::NONE;
        let amount = match tool_call.price {
            Some(price) => price,
            None => {
                flags.push(UNPRICED_FLAG);
                notes.unpriced = true;
                Micros::ZERO
            }
        };
        Settlement {
            amount,
            tokens: 0,
            tool_calls: 1,
            outcome,
            flags,
            override_version: None,
            notes,
        }
    };

    match record.tool_call_outcome {
        Some(ToolCallOutcome::Complete | ToolCallOutcome::IsError) => {
            one(SettleOutcome::Completed, flags)
        }
        Some(ToolCallOutcome::InputRequired) => {
            flags.push("input_required");
            zero(SettleOutcome::InputRequired, flags)
        }
        Some(ToolCallOutcome::ProtocolError) => {
            flags.push("upstream_error");
            zero(SettleOutcome::UpstreamError, flags)
        }
        Some(ToolCallOutcome::LostAnswer) => {
            flags.push("usage_uncertain");
            one(SettleOutcome::Incomplete, flags)
        }
        None if record.usage_uncertain => {
            flags.push("usage_uncertain");
            one(SettleOutcome::Incomplete, flags)
        }
        None => match record.upstream_status {
            None => zero(SettleOutcome::NotSent, flags),
            Some(status) if !status.is_success() => {
                flags.push("upstream_error");
                zero(SettleOutcome::UpstreamError, flags)
            }
            Some(_) => {
                flags.push("usage_uncertain");
                one(SettleOutcome::Incomplete, flags)
            }
        },
    }
}

/// A complete, certain response that nothing priced, on an unpriced
/// ticket: its real tokens at $0, flagged `unpriced` (and why, unless it
/// is the unlisted model itself).
fn unpriced(usage: &Usage, why: Unpriced, mut flags: Vec<&'static str>) -> Settlement {
    let notes = PriceNotes {
        unpriced: true,
        ..PriceNotes::NONE
    };
    flags.extend(notes.flags());
    if why != Unpriced::UnknownModel {
        flags.push(why.as_str());
    }
    Settlement {
        amount: Micros::ZERO,
        tokens: usage.total_tokens(),
        #[cfg(feature = "mcp")]
        tool_calls: 0,
        outcome: SettleOutcome::Completed,
        flags,
        override_version: None,
        notes,
    }
}

/// Why a request couldn't be counted at its priced actual.
fn incomplete_reasons(record: &UsageRecord, price: Option<Priced>) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    match record.outcome {
        Some(StreamOutcome::Truncated) => reasons.push("truncated"),
        Some(StreamOutcome::Errored) => reasons.push("errored"),
        Some(StreamOutcome::Completed) | None => {}
    }
    if record.body_end == Some(crate::record::BodyEnd::UpstreamFailed) {
        reasons.push("upstream_failed");
    }
    if record.usage_uncertain {
        reasons.push("usage_uncertain");
    }
    match price {
        None => reasons.push("no_usage"),
        Some(Priced::Unpriced(why)) => reasons.push(why.as_str()),
        Some(Priced::Cost { .. }) => {}
    }
    reasons
}

/// The larger of the estimate and the priced known part: what might have
/// been used, when it isn't known for sure.
fn fallback(
    admission: &Admission,
    priced: Option<(&Usage, Priced)>,
    mut flags: Vec<&'static str>,
) -> Settlement {
    let estimate_tokens = admission
        .estimate
        .input_tokens
        .saturating_add(admission.estimate.output_tokens);
    let known_tokens = priced.map_or(0, |(usage, _)| usage.total_tokens());
    let (known, override_version, notes) = match priced {
        Some((
            _,
            Priced::Cost {
                amount,
                override_version,
                notes,
            },
        )) => {
            flags.extend(notes.flags());
            (amount, override_version, notes)
        }
        _ => (Micros::ZERO, None, PriceNotes::NONE),
    };
    let (amount, override_version) = if known > admission.estimated_cost {
        (known, override_version)
    } else {
        flags.push("counted_estimate");
        (admission.estimated_cost, None)
    };
    flag_unpriced(
        admission,
        Settlement {
            amount,
            tokens: estimate_tokens.max(known_tokens),
            #[cfg(feature = "mcp")]
            tool_calls: 0,
            outcome: SettleOutcome::Incomplete,
            flags,
            override_version,
            notes,
        },
    )
}

/// On an unpriced ticket, every $0 settlement that counts tokens is
/// flagged `unpriced` (and noted for `usage_detail`), whichever path
/// produced it, so back-pricing (milestone 13) finds all of them.
fn flag_unpriced(admission: &Admission, settlement: Settlement) -> Settlement {
    if !admission.unpriced
        || settlement.amount != Micros::ZERO
        || settlement.tokens == 0
        || settlement.notes.unpriced
    {
        return settlement;
    }
    let mut flags = settlement.flags;
    flags.push(UNPRICED_FLAG);
    Settlement {
        flags,
        notes: PriceNotes {
            unpriced: true,
            ..settlement.notes
        },
        ..settlement
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use axum::http::StatusCode;

    use super::*;
    use crate::usage::{AnthropicUsage, UsageDetail};
    use crate::{
        budget::test_support::admission, identity::test_support::alice, policy::Enforcement,
        record::BodyEnd, usage::InferenceGeo,
    };

    /// A completed, certain 200 of Sonnet with `usage`.
    fn completed(usage: Usage) -> UsageRecord {
        UsageRecord {
            request_id: "req_garmr_1".into(),
            identity: Arc::new(alice()),
            provider: Some("anthropic".into()),
            model: Some("claude-sonnet-5-5".into()),
            alias: None,
            response_model: Some("claude-sonnet-5-5".into()),
            status: Some(StatusCode::OK),
            upstream_status: Some(StatusCode::OK),
            stream: true,
            usage: Some(usage),
            outcome: Some(StreamOutcome::Completed),
            body_end: Some(BodyEnd::Complete),
            usage_uncertain: false,
            latency: Duration::from_millis(5),
            admission: Some(admission()),
            upstream_request_id: Some("req_up".into()),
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

    fn estimate_of(record: &UsageRecord) -> Micros {
        record.admission.as_ref().unwrap().estimated_cost
    }

    /// The priced cost of the record's usage, by the ticket's prices.
    fn priced(record: &UsageRecord) -> Micros {
        let admission = record.admission.as_ref().unwrap();
        match admission.prices.as_ref().unwrap().price_for(
            record.model.as_deref(),
            record.response_model.as_deref(),
            record.usage.as_ref().unwrap(),
            admission.started_at,
        ) {
            Priced::Cost { amount, .. } => amount,
            Priced::Unpriced(why) => panic!("unpriced: {why:?}"),
        }
    }

    #[test]
    fn a_request_without_a_ticket_has_nothing_to_settle() {
        // Arrange
        let record = UsageRecord {
            admission: None,
            ..completed(usage(10, 10))
        };

        // Act + Assert
        assert_eq!(budget_spend(&record), None);
    }

    #[test]
    fn a_completed_request_counts_its_priced_actual() {
        // Arrange
        let record = completed(usage(100, 20));

        // Act
        let settled = budget_spend(&record).unwrap();

        // Assert
        assert_eq!(settled.outcome, SettleOutcome::Completed);
        assert_eq!(settled.amount, priced(&record));
        assert!(settled.amount < estimate_of(&record));
        assert_eq!(settled.tokens, 120);
        assert!(settled.flags.is_empty(), "{:?}", settled.flags);
    }

    #[test]
    fn a_completed_request_above_its_estimate_counts_it_all_and_is_flagged() {
        // Arrange: far more than the ticket's $0.50.
        let record = completed(usage(900_000, 100_000));

        // Act
        let settled = budget_spend(&record).unwrap();

        // Assert
        assert_eq!(settled.amount, priced(&record));
        assert!(settled.amount > estimate_of(&record));
        assert_eq!(settled.flags, ["exceeded_estimate"]);
    }

    #[test]
    fn a_request_that_never_reached_the_provider_counts_nothing() {
        // Arrange: connection refused.
        let record = UsageRecord {
            status: Some(StatusCode::BAD_GATEWAY),
            upstream_status: None,
            usage: None,
            outcome: None,
            body_end: None,
            response_model: None,
            upstream_request_id: None,
            ..completed(usage(0, 0))
        };

        // Act
        let settled = budget_spend(&record).unwrap();

        // Assert
        assert_eq!(settled.outcome, SettleOutcome::NotSent);
        assert_eq!((settled.amount, settled.tokens), (Micros::ZERO, 0));
    }

    #[test]
    fn an_error_status_counts_nothing_but_is_flagged() {
        for status in [
            StatusCode::BAD_REQUEST,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::from_u16(529).unwrap(),
            StatusCode::UNAUTHORIZED,
        ] {
            // Arrange
            let record = UsageRecord {
                upstream_status: Some(status),
                usage: None,
                response_model: None,
                ..completed(usage(0, 0))
            };

            // Act
            let settled = budget_spend(&record).unwrap();

            // Assert
            assert_eq!(settled.outcome, SettleOutcome::UpstreamError, "{status}");
            assert_eq!(settled.amount, Micros::ZERO, "{status}");
            assert_eq!(settled.flags, ["upstream_error"], "{status}");
        }
    }

    #[test]
    fn anything_cut_short_or_unsure_counts_at_least_the_estimate() {
        // Arrange: a small known part, under the $0.50 estimate.
        let base = completed(usage(100, 20));
        let estimate = estimate_of(&base);
        let cases = [
            (
                UsageRecord {
                    outcome: Some(StreamOutcome::Truncated),
                    body_end: Some(BodyEnd::ClientGone),
                    ..base.clone()
                },
                "truncated",
            ),
            (
                UsageRecord {
                    outcome: Some(StreamOutcome::Errored),
                    ..base.clone()
                },
                "errored",
            ),
            (
                UsageRecord {
                    body_end: Some(BodyEnd::UpstreamFailed),
                    ..base.clone()
                },
                "upstream_failed",
            ),
            (
                UsageRecord {
                    usage_uncertain: true,
                    ..base.clone()
                },
                "usage_uncertain",
            ),
            (
                UsageRecord {
                    usage: None,
                    ..base.clone()
                },
                "no_usage",
            ),
            (
                UsageRecord {
                    upstream_status: None,
                    usage: None,
                    outcome: None,
                    body_end: None,
                    usage_uncertain: true,
                    ..base.clone()
                },
                "usage_uncertain",
            ),
        ];

        for (record, flag) in cases {
            // Act
            let settled = budget_spend(&record).unwrap();

            // Assert
            assert_eq!(settled.outcome, SettleOutcome::Incomplete, "{flag}");
            assert_eq!(settled.amount, estimate, "{flag}");
            assert!(settled.flags.contains(&flag), "{flag}: {:?}", settled.flags);
            assert!(settled.flags.contains(&"counted_estimate"), "{flag}");
        }
    }

    #[test]
    fn a_cut_short_request_that_used_more_than_its_estimate_counts_what_it_used() {
        // Arrange
        let record = UsageRecord {
            outcome: Some(StreamOutcome::Truncated),
            body_end: Some(BodyEnd::ClientGone),
            ..completed(usage(900_000, 100_000))
        };

        // Act
        let settled = budget_spend(&record).unwrap();

        // Assert
        assert_eq!(settled.amount, priced(&record));
        assert_eq!(settled.tokens, 1_000_000);
        assert!(!settled.flags.contains(&"counted_estimate"));
    }

    #[test]
    fn an_unpriceable_response_counts_the_estimate_and_says_why() {
        // Arrange
        let unknown_model = UsageRecord {
            response_model: Some("claude-from-the-future".into()),
            ..completed(usage(100, 20))
        };
        let unknown_region = completed(Usage {
            detail: UsageDetail::Anthropic(AnthropicUsage {
                inference_geo: Some(InferenceGeo::Unknown),
                ..AnthropicUsage::ZERO
            }),
            ..usage(100, 20)
        });

        for (record, why) in [
            (unknown_model, "unknown_model"),
            (unknown_region, "unknown_dimension"),
        ] {
            // Act
            let settled = budget_spend(&record).unwrap();

            // Assert
            assert_eq!(settled.amount, estimate_of(&record), "{why}");
            assert!(settled.flags.contains(&why), "{why}: {:?}", settled.flags);
            assert_eq!(settled.outcome, SettleOutcome::Incomplete, "{why}");
        }
    }

    #[test]
    fn an_openai_response_without_a_known_tier_counts_the_dearest_and_is_flagged() {
        // Arrange: Luna with no reported tier, on an OpenAI ticket.
        let openai = Admission {
            started_at: time::macros::utc_datetime!(2026-11-08 12:00),
            prices: Some(Arc::new(crate::pricing::PriceBook::new(
                Arc::new(crate::pricing::Catalog::built_in_named("openai").unwrap()),
                Vec::new(),
            ))),
            ..admission()
        };
        let record = UsageRecord {
            model: Some("gpt-6-luna".into()),
            alias: None,
            response_model: Some("gpt-6-luna".into()),
            admission: Some(openai),
            ..completed(Usage {
                input_tokens: 1_000,
                output_tokens: 1_000,
                ..Usage::OPENAI_ZERO
            })
        };

        // Act
        let settled = budget_spend(&record).unwrap();

        // Assert: Fast-mode rates, $0.20 in and $1 out per million.
        assert_eq!(settled.outcome, SettleOutcome::Completed);
        assert_eq!(settled.amount, Micros::new(1_200));
        assert_eq!(settled.flags, ["assumed_service_tier"]);
    }

    #[test]
    fn a_self_hosted_response_model_it_does_not_list_never_gets_a_free_default() {
        // Arrange: `big` costs $5 in and $15 out; everything else is free.
        let price = |input: &str, output: &str| crate::pricing::ConfiguredPrice {
            input: Micros::parse_usd(input).unwrap(),
            output: Micros::parse_usd(output).unwrap(),
            context_window: 8_192,
            max_output: 1_024,
        };
        let catalog = crate::pricing::Catalog::configured(
            "ollama",
            [("big".to_owned(), price("5", "15"))],
            Some(price("0", "0")),
            crate::model_name::NameMatch::Exact,
        )
        .unwrap();
        let record = UsageRecord {
            model: Some("big".into()),
            alias: None,
            response_model: Some("big:latest".into()),
            admission: Some(Admission {
                prices: Some(Arc::new(crate::pricing::PriceBook::new(
                    Arc::new(catalog),
                    Vec::new(),
                ))),
                ..admission()
            }),
            ..completed(Usage {
                input_tokens: 1_000,
                output_tokens: 1_000,
                ..Usage::OPENAI_ZERO
            })
        };

        // Act
        let settled = budget_spend(&record).unwrap();

        // Assert: big's rates, 5,000 + 15,000, flagged.
        assert_eq!(settled.amount, Micros::new(20_000));
        assert_eq!(settled.flags, ["assumed_model"]);
        assert!(settled.notes.assumed_model);
        assert!(!settled.notes.configured_free);
    }

    #[test]
    fn configured_free_reaches_the_settlement_complete_or_not() {
        // Arrange: every model free by configuration.
        let free = crate::pricing::ConfiguredPrice {
            input: Micros::ZERO,
            output: Micros::ZERO,
            context_window: 8_192,
            max_output: 1_024,
        };
        let catalog = crate::pricing::Catalog::configured(
            "ollama",
            [("llama".to_owned(), free)],
            None,
            crate::model_name::NameMatch::Exact,
        )
        .unwrap();
        let ticket = Admission {
            prices: Some(Arc::new(crate::pricing::PriceBook::new(
                Arc::new(catalog),
                Vec::new(),
            ))),
            ..admission()
        };
        let complete = UsageRecord {
            model: Some("llama".into()),
            alias: None,
            response_model: Some("llama".into()),
            admission: Some(ticket),
            ..completed(Usage {
                input_tokens: 100,
                output_tokens: 10,
                ..Usage::OPENAI_ZERO
            })
        };
        let cut_short = UsageRecord {
            outcome: Some(StreamOutcome::Truncated),
            ..complete.clone()
        };
        let not_sent = UsageRecord {
            upstream_status: None,
            ..complete.clone()
        };

        // Act
        let complete = budget_spend(&complete).unwrap();
        let cut_short = budget_spend(&cut_short).unwrap();
        let not_sent = budget_spend(&not_sent).unwrap();

        // Assert: noted wherever the free rates priced something, and never
        // a flag.
        assert!(complete.notes.configured_free);
        assert!(cut_short.notes.configured_free);
        assert_eq!(not_sent.notes, PriceNotes::NONE);
        assert!(!complete.flags.contains(&"configured_free"));
    }

    #[test]
    fn the_estimate_stands_in_for_a_loose_ticket_too_and_flags_carry_over() {
        // Arrange: a loose ticket holds nothing, admitted over a limit.
        let loose = Admission {
            enforcement: Enforcement::Loose,
            held: Micros::ZERO,
            held_tokens: 0,
            over_limit: true,
            ..admission()
        };
        let record = UsageRecord {
            admission: Some(loose),
            outcome: Some(StreamOutcome::Truncated),
            ..completed(usage(10, 1))
        };

        // Act
        let settled = budget_spend(&record).unwrap();

        // Assert
        assert_eq!(settled.amount, estimate_of(&record));
        assert!(settled.flags.contains(&"over_limit"));
    }

    #[test]
    fn a_ticket_admitted_during_an_outage_is_flagged_whatever_the_outcome() {
        // Arrange: one completed request, one that never reached the provider.
        let during = Admission {
            during_outage: true,
            ..admission()
        };
        let finished = UsageRecord {
            admission: Some(during.clone()),
            ..completed(usage(100, 10))
        };
        let not_sent = UsageRecord {
            upstream_status: None,
            admission: Some(during),
            ..completed(usage(100, 10))
        };

        // Act
        let finished = budget_spend(&finished).unwrap();
        let not_sent = budget_spend(&not_sent).unwrap();

        // Assert
        assert!(finished.flags.contains(&"during_outage"));
        assert!(not_sent.flags.contains(&"during_outage"));
    }
}

#[cfg(all(test, feature = "mcp"))]
mod tool_call_tests {
    use std::{sync::Arc, time::Duration};

    use axum::http::StatusCode;
    use time::macros::utc_datetime;

    use super::*;
    use crate::{
        budget::{BudgetView, ToolCallTicket},
        identity::test_support::alice,
        policy::Enforcement,
        pricing::Estimate,
        record::{BodyEnd, ToolCallOutcome},
    };

    fn tool_admission(price: Option<Micros>) -> Admission {
        Admission {
            enforcement: Enforcement::Strict,
            started_at: utc_datetime!(2026-11-06 12:00),
            estimate: Estimate {
                input_tokens: 0,
                output_tokens: 0,
                web_searches: 0,
                web_fetches: 0,
            },
            estimated_cost: price.unwrap_or(Micros::ZERO),
            held: price.unwrap_or(Micros::ZERO),
            held_tokens: 0,
            held_tool_calls: 1,
            model_listed: price.is_some(),
            unpriced: price.is_none(),
            over_limit: false,
            during_outage: false,
            far_zone: false,
            view: BudgetView::default(),
            prices: None,
            tool_call: Some(ToolCallTicket {
                server: "search".into(),
                price,
            }),
            fallbacks: Vec::new(),
        }
    }

    fn tool_record(
        price: Option<Micros>,
        outcome: Option<ToolCallOutcome>,
        upstream_status: Option<StatusCode>,
        usage_uncertain: bool,
    ) -> UsageRecord {
        UsageRecord {
            request_id: "req_garmr_00000000000000000000000000000001".into(),
            identity: Arc::new(alice()),
            provider: Some("search".into()),
            model: Some("web".into()),
            alias: None,
            response_model: None,
            status: Some(StatusCode::OK),
            upstream_status,
            stream: false,
            usage: None,
            outcome: None,
            body_end: upstream_status.map(|_| BodyEnd::Complete),
            usage_uncertain,
            latency: Duration::from_millis(5),
            admission: Some(tool_admission(price)),
            upstream_request_id: None,
            decisions: Vec::new(),
            tool_call_outcome: outcome,
        }
    }

    #[test]
    fn a_complete_priced_tool_call_counts_one_call_and_its_price() {
        // Arrange
        let price = Micros::new(10_000);
        let record = tool_record(
            Some(price),
            Some(ToolCallOutcome::Complete),
            Some(StatusCode::OK),
            false,
        );

        // Act
        let settled = budget_spend(&record).expect("settlement");

        // Assert
        assert_eq!(settled.tool_calls, 1);
        assert_eq!(settled.amount, price);
        assert_eq!(settled.tokens, 0);
        assert_eq!(settled.outcome, SettleOutcome::Completed);
        assert!(settled.flags.is_empty(), "{:?}", settled.flags);
    }

    #[test]
    fn a_complete_is_error_tool_call_still_counts_one_call_and_its_price() {
        // Arrange
        let price = Micros::new(10_000);
        let record = tool_record(
            Some(price),
            Some(ToolCallOutcome::IsError),
            Some(StatusCode::OK),
            false,
        );

        // Act
        let settled = budget_spend(&record).expect("settlement");

        // Assert
        assert_eq!(settled.tool_calls, 1);
        assert_eq!(settled.amount, price);
        assert_eq!(settled.outcome, SettleOutcome::Completed);
        assert!(settled.flags.is_empty(), "{:?}", settled.flags);
    }

    #[test]
    fn an_unpriced_tool_call_counts_one_call_at_zero_flagged_unpriced() {
        // Arrange
        let record = tool_record(
            None,
            Some(ToolCallOutcome::Complete),
            Some(StatusCode::OK),
            false,
        );

        // Act
        let settled = budget_spend(&record).expect("settlement");

        // Assert
        assert_eq!(settled.tool_calls, 1);
        assert_eq!(settled.amount, Micros::ZERO);
        assert_eq!(settled.outcome, SettleOutcome::Completed);
        assert_eq!(settled.flags, vec![UNPRICED_FLAG]);
        assert!(settled.notes.unpriced);
    }

    #[test]
    fn an_input_required_tool_call_counts_zero_flagged_input_required() {
        // Arrange
        let record = tool_record(
            Some(Micros::new(10_000)),
            Some(ToolCallOutcome::InputRequired),
            Some(StatusCode::OK),
            false,
        );

        // Act
        let settled = budget_spend(&record).expect("settlement");

        // Assert
        assert_eq!(settled.tool_calls, 0);
        assert_eq!(settled.amount, Micros::ZERO);
        assert_eq!(settled.outcome, SettleOutcome::InputRequired);
        assert_eq!(settled.flags, vec!["input_required"]);
    }

    #[test]
    fn a_protocol_error_tool_call_counts_zero_flagged_upstream_error() {
        // Arrange
        let record = tool_record(
            Some(Micros::new(10_000)),
            Some(ToolCallOutcome::ProtocolError),
            Some(StatusCode::OK),
            false,
        );

        // Act
        let settled = budget_spend(&record).expect("settlement");

        // Assert
        assert_eq!(settled.tool_calls, 0);
        assert_eq!(settled.amount, Micros::ZERO);
        assert_eq!(settled.outcome, SettleOutcome::UpstreamError);
        assert_eq!(settled.flags, vec!["upstream_error"]);
    }

    #[test]
    fn a_lost_answer_tool_call_counts_one_call_and_its_price_flagged_usage_uncertain() {
        // Arrange
        let price = Micros::new(10_000);
        let record = tool_record(Some(price), Some(ToolCallOutcome::LostAnswer), None, true);

        // Act
        let settled = budget_spend(&record).expect("settlement");

        // Assert
        assert_eq!(settled.tool_calls, 1);
        assert_eq!(settled.amount, price);
        assert_eq!(settled.outcome, SettleOutcome::Incomplete);
        assert_eq!(settled.flags, vec!["usage_uncertain"]);
    }

    #[test]
    fn a_not_sent_tool_call_counts_zero_and_releases_hold() {
        // Arrange
        let record = tool_record(Some(Micros::new(10_000)), None, None, false);

        // Act
        let settled = budget_spend(&record).expect("settlement");

        // Assert
        assert_eq!(settled.tool_calls, 0);
        assert_eq!(settled.amount, Micros::ZERO);
        assert_eq!(settled.outcome, SettleOutcome::NotSent);
        assert!(settled.flags.is_empty(), "{:?}", settled.flags);
    }
}

#[cfg(test)]
#[path = "settle_unpriced_tests.rs"]
mod unpriced_tests;
