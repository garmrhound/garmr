//! The cost formula: the one place where tokens, rates and multipliers meet.
//!
//! Everything is integer maths in `i128`. Multipliers scale the rates first
//! (each rate rounded up to a whole micro-dollar per million tokens, exact
//! for every published price), so the final product stays far inside `i128`;
//! the cost itself is rounded up once.

use super::{Rates, catalog::ONE_X_PPM};
use crate::{money::Micros, usage::Usage};

/// Tokens per million: rates are per million tokens.
const TOKENS_PER_MTOK: i128 = 1_000_000;
/// Uses per thousand: server tools are priced per thousand uses.
const USES_PER_THOUSAND: i128 = 1_000;

/// One request's tokens, by rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
}

impl Tokens {
    /// From reported usage. Cache writes the breakdown doesn't explain are
    /// counted at the 1-hour rate ([`Usage::cache_writes`]).
    pub fn from_usage(usage: &Usage) -> Self {
        let writes = usage.cache_writes();
        Self {
            input: usage.input_tokens,
            output: usage.output_tokens,
            cache_write_5m: writes.five_minute,
            cache_write_1h: writes.one_hour,
            cache_read: usage.cache_read_input_tokens,
        }
    }

    /// Prompt size for long-prompt pricing and the context window: every
    /// input-side token.
    pub fn prompt(&self) -> u64 {
        self.input
            .saturating_add(self.cache_write_5m)
            .saturating_add(self.cache_write_1h)
            .saturating_add(self.cache_read)
    }
}

/// `rates` scaled by each multiplier (parts per million), each step
/// rounded up. `None` on overflow.
pub(super) fn scale(rates: Rates, multipliers_ppm: &[i64]) -> Option<Rates> {
    let scaled = |rate: Micros| {
        multipliers_ppm.iter().try_fold(rate, |rate, ppm| {
            let product = i128::from(rate.get()).checked_mul(i128::from(*ppm))?;
            Micros::ceil_div(product, i128::from(ONE_X_PPM))
        })
    };
    Some(Rates {
        input: scaled(rates.input)?,
        output: scaled(rates.output)?,
        cache_write_5m: scaled(rates.cache_write_5m)?,
        cache_write_1h: scaled(rates.cache_write_1h)?,
        cache_read: scaled(rates.cache_read)?,
    })
}

/// A server tool's uses and its price per thousand uses.
pub(super) type ToolUses = (u64, Micros);

/// The cost of `tokens` at `rates`, plus server tools, less the discount,
/// rounded up once. `None` on overflow.
pub(super) fn total(
    tokens: &Tokens,
    rates: &Rates,
    tools: &[ToolUses],
    discount_ppm: i64,
) -> Option<Micros> {
    let token_terms = [
        (tokens.input, rates.input),
        (tokens.output, rates.output),
        (tokens.cache_write_5m, rates.cache_write_5m),
        (tokens.cache_write_1h, rates.cache_write_1h),
        (tokens.cache_read, rates.cache_read),
    ];
    // Units: micro-dollars × one million (a token count times a per-MTok rate).
    let tokens_part = token_terms.iter().try_fold(0_i128, |sum, (count, rate)| {
        sum.checked_add(i128::from(*count).checked_mul(i128::from(rate.get()))?)
    })?;
    // A per-thousand price × uses × 1,000 lands in the same units.
    let tools_part = tools.iter().try_fold(0_i128, |sum, (uses, per_thousand)| {
        let term = i128::from(*uses)
            .checked_mul(i128::from(per_thousand.get()))?
            .checked_mul(TOKENS_PER_MTOK / USES_PER_THOUSAND)?;
        sum.checked_add(term)
    })?;
    let paid_ppm = i128::from(ONE_X_PPM - discount_ppm);
    let numerator = tokens_part.checked_add(tools_part)?.checked_mul(paid_ppm)?;
    Micros::ceil_div(numerator, TOKENS_PER_MTOK * i128::from(ONE_X_PPM))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(rate: i64) -> Rates {
        let rate = Micros::new(rate);
        Rates {
            input: rate,
            output: rate,
            cache_write_5m: rate,
            cache_write_1h: rate,
            cache_read: rate,
        }
    }

    const NO_TOKENS: Tokens = Tokens {
        input: 0,
        output: 0,
        cache_write_5m: 0,
        cache_write_1h: 0,
        cache_read: 0,
    };

    #[test]
    fn scaling_rounds_each_rate_up_and_reports_overflow() {
        // Act + Assert: 3 µ$ × 1.1 = 3.3, rounded up to 4.
        assert_eq!(scale(flat(3), &[1_100_000]), Some(flat(4)));
        assert_eq!(scale(flat(i64::MAX), &[2_000_000]), None);
    }

    #[test]
    fn total_includes_server_tools_and_the_discount() {
        // Arrange: 2 uses at $10 per thousand, 25% off.
        let tools = [(2, Micros::new(10_000_000))];

        // Act + Assert: $0.02 × 0.75.
        assert_eq!(
            total(&NO_TOKENS, &flat(1), &tools, 250_000),
            Some(Micros::new(15_000))
        );
    }

    #[test]
    fn total_reports_overflow_instead_of_wrapping() {
        // Arrange
        let tokens = Tokens {
            input: u64::MAX,
            output: u64::MAX,
            ..NO_TOKENS
        };
        let tools = [(u64::MAX, Micros::new(i64::MAX))];

        // Act + Assert
        assert_eq!(total(&tokens, &flat(i64::MAX), &[], 0), None);
        assert_eq!(total(&NO_TOKENS, &flat(1), &tools, 0), None);
    }

    #[test]
    fn prompt_counts_every_input_side_token() {
        // Arrange
        let tokens = Tokens {
            input: 1,
            output: 100,
            cache_write_5m: 2,
            cache_write_1h: 3,
            cache_read: 4,
        };

        // Act + Assert
        assert_eq!(tokens.prompt(), 10);
    }
}
