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

use time::UtcDateTime;

use super::RequestFacts;
use crate::{
    money::Micros,
    pricing::{Estimate, Limits, PriceBook, Unpriced},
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
    let body_len = u64::try_from(body_len).unwrap_or(u64::MAX);
    let prompt = if facts.external_input {
        limits.context_window
    } else {
        body_len
            .div_ceil(BYTES_PER_TOKEN)
            .min(limits.context_window)
    };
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
}
