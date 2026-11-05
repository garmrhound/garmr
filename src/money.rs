//! Money as whole micro-dollars (millionths of a US dollar).
//!
//! Published prices are exact at this precision, so integer arithmetic never
//! loses a cent. Costs are computed wider (`i128`) and rounded up once per
//! request (ADR 0001), so rounding can only overcharge, by at most $0.000001.

use std::fmt;

/// Micro-dollars in one dollar.
pub const MICROS_PER_DOLLAR: i64 = 1_000_000;
/// The same, unsigned, for formatting magnitudes.
const MICROS_PER_DOLLAR_U64: u64 = 1_000_000;
/// Decimal places a dollar amount may have.
const MAX_DECIMALS: usize = 6;
/// Longest accepted input. The largest amount, `9223372036854.775807`, is 20
/// characters; the rest allows some leading zeros.
const MAX_INPUT_LEN: usize = 32;

/// An amount of money in micro-USD. Signed: a settlement can be a refund
/// (final cost below the reservation).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Micros(i64);

/// Why a dollar amount was rejected. The input is never echoed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum MoneyParseError {
    #[error("amount must be digits with an optional decimal point, such as 12.50")]
    Malformed,
    #[error("amount has more than 6 decimal places")]
    TooPrecise,
    #[error("amount is too large")]
    TooLarge,
    #[error("amount is longer than 32 characters")]
    TooLong,
}

impl Micros {
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub const fn new(micros: i64) -> Self {
        Self(micros)
    }

    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }

    /// Parses a non-negative dollar amount such as `12`, `12.5` or `0.000001`.
    ///
    /// # Errors
    ///
    /// Signs, exponents, spaces, separators, a bare or trailing `.`, more than
    /// six decimal places, more than 32 characters, and amounts beyond `i64`
    /// micro-dollars.
    pub fn parse_usd(input: &str) -> Result<Self, MoneyParseError> {
        if input.len() > MAX_INPUT_LEN {
            return Err(MoneyParseError::TooLong);
        }
        let (whole, fraction) = match input.split_once('.') {
            Some((whole, fraction)) if !fraction.is_empty() => (whole, fraction),
            Some(_) => return Err(MoneyParseError::Malformed),
            None => (input, ""),
        };
        if whole.is_empty() || !is_ascii_digits(whole) || !is_ascii_digits(fraction) {
            return Err(MoneyParseError::Malformed);
        }
        if fraction.len() > MAX_DECIMALS {
            return Err(MoneyParseError::TooPrecise);
        }
        // Right-pad the fraction to six digits: "5" is 500000 micro-dollars.
        let padded = format!("{fraction:0<MAX_DECIMALS$}");
        digits_value(whole)
            .and_then(|dollars| dollars.checked_mul(MICROS_PER_DOLLAR))
            .and_then(|micros| micros.checked_add(digits_value(&padded)?))
            .map(Self)
            .ok_or(MoneyParseError::TooLarge)
    }

    #[must_use]
    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.0.checked_add(other.0).map(Self)
    }

    #[must_use]
    pub fn checked_sub(self, other: Self) -> Option<Self> {
        self.0.checked_sub(other.0).map(Self)
    }

    /// `numerator / denominator` rounded up to a whole micro-dollar: the one
    /// rounding step in pricing. `None` if the denominator isn't positive, the
    /// numerator is negative, or the result doesn't fit.
    #[must_use]
    pub fn ceil_div(numerator: i128, denominator: i128) -> Option<Self> {
        if denominator <= 0 || numerator < 0 {
            return None;
        }
        // A remainder implies denominator > 1, so the quotient is below
        // i128::MAX and adding one cannot overflow.
        let quotient = numerator / denominator;
        let rounded = if numerator % denominator == 0 {
            quotient
        } else {
            quotient + 1
        };
        i64::try_from(rounded).ok().map(Self)
    }
}

/// Dollars with at least two decimal places and no trailing zeros beyond
/// them: `12.50`, `0.000001`, `-3.00`. Non-negative amounts parse back to the
/// same value. Honours width and alignment (`{:>10}`).
impl fmt::Display for Micros {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { "-" } else { "" };
        // `unsigned_abs` handles i64::MIN, which has no positive i64.
        let magnitude = self.0.unsigned_abs();
        let fraction = format!("{:06}", magnitude % MICROS_PER_DOLLAR_U64);
        let trimmed = fraction.trim_end_matches('0');
        let shown = if trimmed.len() < 2 {
            &fraction[..2]
        } else {
            trimmed
        };
        f.pad(&format!(
            "{sign}{}.{shown}",
            magnitude / MICROS_PER_DOLLAR_U64
        ))
    }
}

fn is_ascii_digits(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_digit())
}

/// The value of a string of ASCII digits, or `None` on overflow.
fn digits_value(digits: &str) -> Option<i64> {
    digits.bytes().try_fold(0_i64, |value, byte| {
        value.checked_mul(10)?.checked_add(i64::from(byte - b'0'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_usd_accepts_whole_and_fractional_dollars() {
        // Arrange
        let cases = [
            ("0", 0),
            ("12", 12_000_000),
            ("12.5", 12_500_000),
            ("12.50", 12_500_000),
            ("0.000001", 1),
            ("007.10", 7_100_000),
            ("9223372036854.775807", i64::MAX),
            ("000", 0),
            ("0.000000", 0),
        ];

        for (input, expected) in cases {
            // Act
            let parsed = Micros::parse_usd(input);

            // Assert
            assert_eq!(parsed, Ok(Micros::new(expected)), "{input}");
        }
    }

    #[test]
    fn parse_usd_rejects_malformed_amounts() {
        // Arrange
        let cases = [
            "", " 1", "1 ", "-1", "+1", "1e3", "1E3", ".5", "5.", ".", "1,000", "1_000", "$5",
            "1.2.3", "NaN", "inf", "١", "١٢", "１２", "0x10",
        ];

        for input in cases {
            // Act
            let parsed = Micros::parse_usd(input);

            // Assert
            assert_eq!(parsed, Err(MoneyParseError::Malformed), "{input:?}");
        }
    }

    #[test]
    fn parse_usd_rejects_more_than_six_decimal_places() {
        // Act
        let parsed = Micros::parse_usd("0.0000001");

        // Assert
        assert_eq!(parsed, Err(MoneyParseError::TooPrecise));
    }

    #[test]
    fn parse_usd_rejects_amounts_beyond_i64_micros() {
        // Arrange
        let cases = [
            "9223372036854.775808",
            "9223372036855",
            "99999999999999999999999999",
        ];

        for input in cases {
            // Act
            let parsed = Micros::parse_usd(input);

            // Assert
            assert_eq!(parsed, Err(MoneyParseError::TooLarge), "{input}");
        }
    }

    #[test]
    fn parse_usd_rejects_overlong_input_before_reading_it() {
        // Arrange: a megabyte of leading zeros never overflows, so it would
        // otherwise be read in full.
        let input = format!("{}1", "0".repeat(1 << 20));

        // Act
        let parsed = Micros::parse_usd(&input);

        // Assert
        assert_eq!(parsed, Err(MoneyParseError::TooLong));
    }

    #[test]
    fn display_honours_width_and_alignment() {
        // Act
        let shown = format!("[{:>8}]", Micros::new(1_500_000));

        // Assert
        assert_eq!(shown, "[    1.50]");
    }

    #[test]
    fn display_shows_at_least_cents_and_trims_trailing_zeros() {
        // Arrange
        let cases = [
            (0, "0.00"),
            (12_500_000, "12.50"),
            (12_000_000, "12.00"),
            (1, "0.000001"),
            (1_230_000, "1.23"),
            (1_234_500, "1.2345"),
            (-3_000_000, "-3.00"),
            (-1, "-0.000001"),
            (i64::MAX, "9223372036854.775807"),
            (i64::MIN, "-9223372036854.775808"),
        ];

        for (micros, expected) in cases {
            // Act
            let shown = Micros::new(micros).to_string();

            // Assert
            assert_eq!(shown, expected);
        }
    }

    #[test]
    fn display_output_parses_back_to_the_same_amount() {
        // Arrange
        let amounts = [0, 1, 99, 1_000_000, 12_345_678, i64::MAX];

        for micros in amounts {
            // Act
            let round_trip = Micros::parse_usd(&Micros::new(micros).to_string());

            // Assert
            assert_eq!(round_trip, Ok(Micros::new(micros)));
        }
    }

    #[test]
    fn checked_add_and_sub_report_overflow_instead_of_wrapping() {
        // Arrange
        let max = Micros::new(i64::MAX);
        let min = Micros::new(i64::MIN);
        let one = Micros::new(1);

        // Act + Assert
        assert_eq!(one.checked_add(one), Some(Micros::new(2)));
        assert_eq!(one.checked_sub(Micros::new(3)), Some(Micros::new(-2)));
        assert_eq!(max.checked_add(one), None);
        assert_eq!(min.checked_sub(one), None);
    }

    #[test]
    fn ceil_div_rounds_any_remainder_up() {
        // Arrange: (numerator, denominator, expected micros)
        let cases = [
            (0, 7, 0),
            (6, 3, 2),
            (7, 3, 3),
            (1, 1_000_000, 1),
            // Large i128 numerators near the i64 limit.
            (i128::from(i64::MAX) * 7, 7, i64::MAX),
            (i128::from(i64::MAX) * 7 - 6, 7, i64::MAX),
            // 1,234 tokens at $3 per million tokens: $0.003702 exactly.
            (1_234 * 3_000_000, 1_000_000, 3_702),
            // 1 token at $0.30 per million: $0.0000003, rounded up to $0.000001.
            (300_000, 1_000_000, 1),
        ];

        for (numerator, denominator, expected) in cases {
            // Act
            let cost = Micros::ceil_div(numerator, denominator);

            // Assert
            assert_eq!(
                cost,
                Some(Micros::new(expected)),
                "{numerator}/{denominator}"
            );
        }
    }

    #[test]
    fn ceil_div_refuses_bad_inputs_and_overflow() {
        // Arrange
        let cases = [
            (1, 0),
            (1, -1),
            (-1, 1),
            (i128::from(i64::MAX) + 1, 1),
            (i128::MAX, 1),
        ];

        for (numerator, denominator) in cases {
            // Act
            let cost = Micros::ceil_div(numerator, denominator);

            // Assert
            assert_eq!(cost, None, "{numerator}/{denominator}");
        }
    }

    #[test]
    fn ceil_div_at_the_i64_limit_is_exact() {
        // Act
        let cost = Micros::ceil_div(i128::from(i64::MAX), 1);

        // Assert
        assert_eq!(cost, Some(Micros::new(i64::MAX)));
    }

    #[test]
    fn errors_never_echo_the_input() {
        // Arrange
        let input = "secret-looking-input-12345";

        // Act
        let error = Micros::parse_usd(input).expect_err("malformed");

        // Assert
        assert!(!format!("{error} {error:?}").contains("12345"));
    }
}
