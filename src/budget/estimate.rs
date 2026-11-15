//! The most a request might cost, decided before it is sent.
//!
//! Every part aims to be an upper bound, because an estimate that is too low
//! is how strict mode overshoots a budget:
//! - input tokens: the body's bytes ÷ 3, rounded up, at most the context
//!   window. Bytes ÷ 4 is the usual rule, but JSON escaping, code and
//!   non-Latin text make it too low. Input from outside the body (files,
//!   URLs, MCP servers, server-tool results) counts as the whole window;
//! - each server-tool round sends the prompt again, so input is multiplied
//!   by `1 + uses`;
//! - output tokens: `max_tokens`, at most the model's maximum output;
//! - limits: the model's own, or the catalog's largest for an unlisted
//!   model or a request with `anthropic-beta` (which can raise them);
//! - server tools: `max_uses`, or the configured default when unset. The
//!   default is a policy choice, not a bound: an unlimited tool may run more;
//! - priced by [`PriceBook::reservation`] at the dearest applicable rates.
//!
//! An OpenAI Chat request ([`estimate_chat`], [`cost_chat`]) is sized the
//! same way for input, with output the cap (else the model's maximum
//! output) times `n`, and no server tools.

use time::UtcDateTime;

use super::RequestFacts;
use crate::{
    money::Micros,
    pricing::{Estimate, Limits, PriceBook, Unpriced},
    provider::openai::{ChatFacts, RequestedModel},
};

/// Bytes per token assumed for the input estimate.
const BYTES_PER_TOKEN: u64 = 3;

/// An estimate and what it would cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Costed {
    pub estimate: Estimate,
    pub amount: Micros,
    /// The requested model is in the catalog. If not, the estimate used the
    /// catalog's largest limits and dearest rates.
    pub model_listed: bool,
    /// Nothing prices the model: an OpenAI Chat model no provider lists,
    /// forwarded (`unlisted_models = "forward"`; `AdmitRequest::cost`).
    /// `amount` is still its dearest-rate reservation, which a strict hold
    /// takes, but [`Costed::estimated_cost`] is $0.
    pub unpriced: bool,
}

impl Costed {
    /// What settlement counts when the usage isn't known: `amount`, or $0
    /// for an unpriced request (no price applies; flagged for
    /// back-pricing instead).
    #[must_use]
    pub fn estimated_cost(&self) -> Micros {
        if self.unpriced {
            Micros::ZERO
        } else {
            self.amount
        }
    }
}

/// Sizes a request from its facts and body length.
#[must_use]
pub fn estimate(
    facts: &RequestFacts,
    body_len: usize,
    limits: Limits,
    default_tool_uses: u64,
) -> Estimate {
    let web_searches = facts.web_searches.or_default(default_tool_uses);
    let web_fetches = facts.web_fetches.or_default(default_tool_uses);
    let other_rounds = if facts.other_server_tools {
        default_tool_uses
    } else {
        0
    };
    let prompt = prompt_tokens(facts.external_input, body_len, limits);
    let rounds = 1u64
        .saturating_add(web_searches)
        .saturating_add(web_fetches)
        .saturating_add(other_rounds);
    Estimate {
        input_tokens: prompt.saturating_mul(rounds),
        output_tokens: facts.max_tokens.min(limits.max_output),
        web_searches,
        web_fetches,
    }
}

/// Sizes and prices a request at `at` (its start time).
///
/// # Errors
/// [`Unpriced::Overflow`] if the amount doesn't fit; tool uses are capped,
/// so only an absurd catalog gets there.
pub fn cost(
    prices: &PriceBook,
    facts: &RequestFacts,
    body_len: usize,
    at: UtcDateTime,
    default_tool_uses: u64,
) -> Result<Costed, Unpriced> {
    let model = facts.model.as_deref();
    let limits_of = if facts.beta { None } else { model };
    let estimate = estimate(
        facts,
        body_len,
        prices.limits(limits_of, at),
        default_tool_uses,
    );
    let amount = prices.reservation(model, &estimate, at)?;
    let model_listed = model.is_some_and(|id| prices.catalog().lists(id, at.date()));
    Ok(Costed {
        estimate,
        amount,
        model_listed,
        unpriced: false,
    })
}

/// One copy of the prompt: the body's bytes ÷ 3, rounded up, at most the
/// context window; the whole window when input comes from outside the body.
fn prompt_tokens(external_input: bool, body_len: usize, limits: Limits) -> u64 {
    if external_input {
        return limits.context_window;
    }
    u64::try_from(body_len)
        .unwrap_or(u64::MAX)
        .div_ceil(BYTES_PER_TOKEN)
        .min(limits.context_window)
}

/// Sizes an OpenAI Chat request from its facts and body length.
///
/// Input is the prompt once (choices share it). Output is the cap per
/// choice (the larger of `max_completion_tokens` and `max_tokens` when both
/// are sent), else the model's maximum output, at most that maximum, times
/// `n`. Chat Completions has no server tools: function and custom tools are
/// client-side and add no rounds.
#[must_use]
pub fn estimate_chat(facts: &ChatFacts, body_len: usize, limits: Limits) -> Estimate {
    let per_choice = facts
        .reserved_cap()
        .map_or(limits.max_output, |cap| cap.min(limits.max_output));
    Estimate {
        input_tokens: prompt_tokens(facts.external_input(), body_len, limits),
        output_tokens: per_choice.saturating_mul(facts.n()),
        web_searches: 0,
        web_fetches: 0,
    }
}

/// Sizes and prices an OpenAI Chat request at `at` (its start time), at
/// the requested model's limits and dearest reachable rates. The model is
/// the exact name sent ([`crate::provider::openai::RequestedModel::exact`]),
/// never its label; a name with no exact form is sized and priced as an
/// unlisted model.
///
/// # Errors
/// [`Unpriced::Overflow`] if the amount doesn't fit;
/// [`Unpriced::UnknownModel`] if the book has no rates at all.
pub fn cost_chat(
    prices: &PriceBook,
    facts: &ChatFacts,
    body_len: usize,
    at: UtcDateTime,
) -> Result<Costed, Unpriced> {
    let model = facts.model().and_then(RequestedModel::exact);
    let estimate = estimate_chat(facts, body_len, prices.limits(model, at));
    let amount = prices.reservation(model, &estimate, at)?;
    let model_listed = model.is_some_and(|id| prices.catalog().lists(id, at.date()));
    Ok(Costed {
        estimate,
        amount,
        model_listed,
        unpriced: false,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use time::macros::utc_datetime;

    use super::*;
    use crate::{budget::ToolUses, pricing::Catalog};

    const AT: UtcDateTime = utc_datetime!(2026-11-06 12:00);
    const LIMITS: Limits = Limits {
        context_window: 1_000,
        max_output: 500,
    };

    fn facts_for(model: Option<&str>, max_tokens: u64) -> RequestFacts {
        RequestFacts {
            model: model.map(str::to_owned),
            max_tokens,
            web_searches: ToolUses::None,
            web_fetches: ToolUses::None,
            other_server_tools: false,
            external_input: false,
            beta: false,
        }
    }

    fn prices() -> PriceBook {
        PriceBook::new(Arc::new(Catalog::built_in().expect("catalog")), Vec::new())
    }

    #[test]
    fn input_is_bytes_over_three_rounded_up() {
        // Act
        let estimate = estimate(&facts_for(None, 10), 301, LIMITS, 0);

        // Assert
        assert_eq!(estimate.input_tokens, 101);
        assert_eq!(estimate.output_tokens, 10);
    }

    #[test]
    fn counts_are_capped_by_the_model_limits() {
        // Act
        let estimate = estimate(&facts_for(None, 9_999), 30_000_000, LIMITS, 0);

        // Assert
        assert_eq!(estimate.input_tokens, 1_000);
        assert_eq!(estimate.output_tokens, 500);
    }

    #[test]
    fn server_tools_use_max_uses_or_the_default() {
        // Arrange
        let with_tools = RequestFacts {
            web_searches: ToolUses::AtMost(3),
            web_fetches: ToolUses::Unlimited,
            external_input: true,
            ..facts_for(None, 1)
        };

        // Act
        let tools = estimate(&with_tools, 0, LIMITS, 10);
        let none = estimate(&facts_for(None, 1), 0, LIMITS, 10);

        // Assert
        assert_eq!(tools.web_searches, 3);
        assert_eq!(tools.web_fetches, 10);
        assert_eq!(none.web_searches, 0);
    }

    #[test]
    fn a_listed_model_is_priced_at_its_own_limits_and_rates() {
        // Arrange
        let prices = prices();
        let facts = facts_for(Some("claude-sonnet-5-5"), 1_000_000_000);
        let limits = prices.limits(Some("claude-sonnet-5-5"), AT);

        // Act
        let costed = cost(&prices, &facts, 3_000, AT, 10).expect("priced");

        // Assert
        assert!(costed.model_listed);
        assert_eq!(costed.estimate.output_tokens, limits.max_output);
        assert_eq!(costed.estimate.input_tokens, 1_000);
        let expected = prices.reservation(Some("claude-sonnet-5-5"), &costed.estimate, AT);
        assert_eq!(Ok(costed.amount), expected);
    }

    #[test]
    fn an_unlisted_model_uses_the_largest_limits_and_dearest_rates() {
        // Arrange
        let prices = prices();
        let unlisted = facts_for(Some("claude-from-the-future"), 64);
        let listed = facts_for(Some("claude-haiku-5-5"), 64);

        // Act
        let unknown = cost(&prices, &unlisted, 3_000, AT, 10).expect("priced");
        let known = cost(&prices, &listed, 3_000, AT, 10).expect("priced");

        // Assert
        assert!(!unknown.model_listed);
        assert!(unknown.amount > known.amount, "{unknown:?} vs {known:?}");
    }

    #[test]
    fn input_from_outside_the_body_counts_as_the_whole_window() {
        // Arrange
        let external = RequestFacts {
            external_input: true,
            ..facts_for(None, 1)
        };

        // Act
        let estimate = estimate(&external, 300, LIMITS, 10);

        // Assert
        assert_eq!(estimate.input_tokens, LIMITS.context_window);
    }

    #[test]
    fn every_server_tool_round_counts_the_input_again() {
        // Arrange: 2 searches, 1 fetch, and an unknown server tool (default 4).
        let facts = RequestFacts {
            web_searches: ToolUses::AtMost(2),
            web_fetches: ToolUses::AtMost(1),
            other_server_tools: true,
            external_input: true,
            ..facts_for(None, 1)
        };

        // Act
        let estimate = estimate(&facts, 0, LIMITS, 4);

        // Assert: (1 + 2 + 1 + 4) rounds of the whole window.
        assert_eq!(estimate.input_tokens, 8 * LIMITS.context_window);
    }

    #[test]
    fn a_beta_request_is_sized_at_the_catalog_largest_limits() {
        // Arrange
        let prices = prices();
        let plain = facts_for(Some("claude-haiku-5-5"), 1_000_000_000);
        let beta = RequestFacts {
            beta: true,
            ..plain.clone()
        };
        let largest = prices.limits(None, AT);

        // Act
        let without = cost(&prices, &plain, 30_000_000, AT, 10).expect("priced");
        let with = cost(&prices, &beta, 30_000_000, AT, 10).expect("priced");

        // Assert
        assert_eq!(with.estimate.input_tokens, largest.context_window);
        assert_eq!(with.estimate.output_tokens, largest.max_output);
        assert!(with.amount >= without.amount);
    }

    #[test]
    fn a_model_an_openai_catalog_lists_counts_as_listed() {
        // Arrange
        let prices = PriceBook::new(
            Arc::new(Catalog::built_in_named("openai").expect("catalog")),
            Vec::new(),
        );
        let at = utc_datetime!(2026-11-08 12:00);

        // Act
        let listed = cost(&prices, &facts_for(Some("gpt-6-luna"), 100), 300, at, 0).unwrap();
        let unlisted = cost(&prices, &facts_for(Some("gpt-9"), 100), 300, at, 0).unwrap();

        // Assert
        assert!(listed.model_listed);
        assert!(!unlisted.model_listed);
        assert!(unlisted.amount >= listed.amount);
    }

    // ---- OpenAI Chat ----

    use crate::{model_name::MAX_MODEL_LEN, pricing::ConfiguredPrice};

    const CHAT_AT: UtcDateTime = utc_datetime!(2026-11-08 12:00);

    /// Facts from a body's JSON fields (without braces).
    fn chat(fields: &str) -> ChatFacts {
        ChatFacts::parse(format!("{{{fields}}}").as_bytes()).expect("facts")
    }

    /// The same, for a body with an image part.
    fn chat_with_image(fields: &str) -> ChatFacts {
        chat(&format!(
            r#"{fields},"messages":[{{"role":"user","content":[{{"type":"image_url"}}]}}]"#
        ))
    }

    fn openai() -> PriceBook {
        PriceBook::new(
            Arc::new(Catalog::built_in_named("openai").expect("catalog")),
            Vec::new(),
        )
    }

    fn self_hosted() -> PriceBook {
        let price = |input: &str, output: &str| ConfiguredPrice {
            input: Micros::parse_usd(input).expect("usd"),
            output: Micros::parse_usd(output).expect("usd"),
            context_window: 32_768,
            max_output: 4_096,
        };
        let catalog = Catalog::configured(
            "vllm",
            [
                ("qwen3".to_owned(), price("0.50", "1.50")),
                ("llama3.1:latest".to_owned(), price("0", "0")),
            ],
            None,
            crate::model_name::NameMatch::Exact,
        )
        .expect("catalog");
        PriceBook::new(Arc::new(catalog), Vec::new())
    }

    #[test]
    fn chat_input_is_bytes_over_three_and_output_is_the_cap() {
        // Act
        let estimate = estimate_chat(&chat(r#""max_completion_tokens":10"#), 301, LIMITS);

        // Assert
        assert_eq!(
            estimate,
            Estimate {
                input_tokens: 101,
                output_tokens: 10,
                web_searches: 0,
                web_fetches: 0,
            }
        );
    }

    #[test]
    fn chat_without_a_cap_reserves_the_model_maximum_output() {
        // Act
        let estimate = estimate_chat(&chat(r#""model":"m""#), 300, LIMITS);

        // Assert
        assert_eq!(estimate.output_tokens, LIMITS.max_output);
    }

    #[test]
    fn chat_output_is_multiplied_by_n() {
        // Arrange
        let three = chat(r#""max_tokens":10,"n":3"#);
        let uncapped = chat(r#""n":4"#);

        // Act + Assert
        assert_eq!(estimate_chat(&three, 0, LIMITS).output_tokens, 30);
        assert_eq!(
            estimate_chat(&uncapped, 0, LIMITS).output_tokens,
            4 * LIMITS.max_output
        );
    }

    #[test]
    fn chat_counts_are_capped_by_the_model_limits() {
        // Arrange: a cap above the model's maximum, two choices.
        let facts = chat(r#""max_completion_tokens":9999,"n":2"#);

        // Act
        let estimate = estimate_chat(&facts, 30_000_000, LIMITS);

        // Assert: each choice at most the maximum output.
        assert_eq!(estimate.input_tokens, LIMITS.context_window);
        assert_eq!(estimate.output_tokens, 2 * LIMITS.max_output);
    }

    #[test]
    fn chat_reserves_the_larger_cap_when_both_are_sent() {
        // Arrange
        let both = chat(r#""max_completion_tokens":20,"max_tokens":50"#);

        // Act + Assert
        assert_eq!(estimate_chat(&both, 0, LIMITS).output_tokens, 50);
    }

    #[test]
    fn chat_input_from_outside_the_body_counts_as_the_whole_window() {
        // Arrange
        let external = chat_with_image(r#""max_tokens":1"#);

        // Act + Assert
        assert_eq!(
            estimate_chat(&external, 300, LIMITS).input_tokens,
            LIMITS.context_window
        );
    }

    #[test]
    fn chat_is_priced_at_the_listed_model_limits_and_dearest_reachable_rates() {
        // Arrange
        let prices = openai();
        let facts = chat(r#""model":"gpt-6-luna","n":2"#);
        let limits = prices.limits(Some("gpt-6-luna"), CHAT_AT);

        // Act
        let costed = cost_chat(&prices, &facts, 3_000, CHAT_AT).expect("priced");

        // Assert
        assert!(costed.model_listed);
        assert_eq!(costed.estimate.input_tokens, 1_000);
        assert_eq!(costed.estimate.output_tokens, 2 * limits.max_output);
        let expected = prices.reservation(Some("gpt-6-luna"), &costed.estimate, CHAT_AT);
        assert_eq!(Ok(costed.amount), expected);
        assert!(costed.amount > Micros::ZERO);
    }

    #[test]
    fn chat_image_input_reserves_the_model_context_window() {
        // Arrange
        let prices = openai();
        let facts = chat_with_image(r#""model":"gpt-6-luna""#);
        let limits = prices.limits(Some("gpt-6-luna"), CHAT_AT);

        // Act
        let costed = cost_chat(&prices, &facts, 300, CHAT_AT).expect("priced");

        // Assert
        assert_eq!(costed.estimate.input_tokens, limits.context_window);
    }

    #[test]
    fn chat_unknown_model_uses_the_largest_limits_and_dearest_rates() {
        // Arrange
        let prices = openai();
        let unknown = chat(r#""model":"gpt-9","max_tokens":64"#);
        let known = chat(r#""model":"gpt-6-luna","max_tokens":64"#);

        // Act
        let unlisted = cost_chat(&prices, &unknown, 3_000, CHAT_AT).expect("priced");
        let listed = cost_chat(&prices, &known, 3_000, CHAT_AT).expect("priced");

        // Assert
        assert!(!unlisted.model_listed);
        assert!(
            unlisted.amount >= listed.amount,
            "{unlisted:?} vs {listed:?}"
        );
    }

    #[test]
    fn chat_a_name_that_cannot_route_is_never_priced_as_a_listed_model() {
        // Arrange: a listed name padded past the limit is cut in its label,
        // but has no exact form.
        let prices = openai();
        let padded = format!("gpt-6-luna{}", "-".repeat(MAX_MODEL_LEN));
        let facts = chat(&format!(r#""model":"{padded}","max_tokens":64"#));

        // Act
        let costed = cost_chat(&prices, &facts, 300, CHAT_AT).expect("priced");

        // Assert: the label is never used to price.
        assert!(!costed.model_listed);
        assert_eq!(
            Ok(costed.amount),
            prices.reservation(None, &costed.estimate, CHAT_AT)
        );
    }

    #[test]
    fn chat_self_hosted_models_use_their_configured_limits_and_rates() {
        // Arrange
        let prices = self_hosted();

        // Act
        let paid = cost_chat(&prices, &chat(r#""model":"qwen3""#), 3_000, CHAT_AT).unwrap();
        let free = cost_chat(
            &prices,
            &chat(r#""model":"llama3.1:latest""#),
            3_000,
            CHAT_AT,
        )
        .expect("priced");

        // Assert: 1,000 in at $0.50 and 4,096 out at $1.50 per million.
        assert!(paid.model_listed && free.model_listed);
        assert_eq!(paid.estimate.output_tokens, 4_096);
        assert_eq!(paid.amount, Micros::new(500 + 6_144));
        assert_eq!(free.amount, Micros::ZERO);
    }

    #[test]
    fn chat_unknown_self_hosted_model_is_reserved_at_the_dearest_configured_rates() {
        // Arrange
        let prices = self_hosted();
        let unknown = chat(r#""model":"mistral""#);

        // Act
        let costed = cost_chat(&prices, &unknown, 3_000, CHAT_AT).expect("priced");

        // Assert: never $0 for a model nobody priced.
        assert!(!costed.model_listed);
        assert_eq!(costed.amount, Micros::new(500 + 6_144));
    }
}
