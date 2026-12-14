//! The budget headers Garmr adds to responses: what is left (decision 9 of
//! the milestone 3 plan) and what the request cost (decision 3 of the
//! milestone 4b plan). Values come only from a [`BudgetView`], a refusal,
//! an admission or a settlement, never from upstream, and never describe
//! the org's budget.

use axum::http::{HeaderMap, HeaderName, HeaderValue};

use super::{Admission, AdmitError, BudgetScope, BudgetView, settle::Settlement};
use crate::{
    money::{MICROS_PER_DOLLAR, Micros},
    period::Period,
};

/// Dollars left of the tightest budget, such as `41.25`.
pub const REMAINING_USD: HeaderName = HeaderName::from_static("x-garmr-budget-remaining-usd");
/// Whose budget that is: `member/daily`, `team/monthly` and so on.
pub const REMAINING_USD_FOR: HeaderName =
    HeaderName::from_static("x-garmr-budget-remaining-usd-for");
/// Tokens left of the tightest token budget.
pub const REMAINING_TOKENS: HeaderName = HeaderName::from_static("x-garmr-budget-remaining-tokens");
/// Whose token budget that is.
pub const REMAINING_TOKENS_FOR: HeaderName =
    HeaderName::from_static("x-garmr-budget-remaining-tokens-for");
/// `true` when an `alert` policy let the request past one of the caller's
/// own or team budgets.
pub const OVER_LIMIT: HeaderName = HeaderName::from_static("x-garmr-budget-over-limit");
/// On a refusal: the team or member budget that is used up.
pub const EXHAUSTED: HeaderName = HeaderName::from_static("x-garmr-budget-exhausted");

/// What the request cost, in decimal dollars with six places: `0.004215`.
pub const COST_USD: HeaderName = HeaderName::from_static("x-garmr-cost-usd");
/// What [`COST_USD`] rests on: `settled`, `estimate` or `unpriced`.
pub const COST_BASIS: HeaderName = HeaderName::from_static("x-garmr-cost-basis");

/// What a response's [`COST_USD`] rests on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CostBasis {
    /// What settlement counts against the budgets: final.
    Settled,
    /// The admission estimate: the usage wasn't known when the headers
    /// left (a stream, or a body too large to read first).
    Estimate,
    /// Nothing prices the model (a forwarded unlisted model): `0` until
    /// back-priced.
    Unpriced,
}

impl CostBasis {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Settled => "settled",
            Self::Estimate => "estimate",
            Self::Unpriced => "unpriced",
        }
    }
}

/// A request's cost as its response headers say it. A convenience: the
/// ledger stays the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cost {
    pub amount: Micros,
    pub basis: CostBasis,
}

impl Cost {
    /// A request that counts nothing: refused, or never admitted.
    pub const NOTHING: Self = Self {
        amount: Micros::ZERO,
        basis: CostBasis::Settled,
    };

    /// What `settlement` counts, or nothing without one (no ticket).
    #[must_use]
    pub fn settled(settlement: Option<&Settlement>) -> Self {
        settlement.map_or(Self::NOTHING, |settlement| Self {
            amount: settlement.amount,
            basis: if settlement.notes.unpriced {
                CostBasis::Unpriced
            } else {
                CostBasis::Settled
            },
        })
    }

    /// The admission's estimate, for a response whose usage comes later.
    #[must_use]
    pub fn estimate(admission: &Admission) -> Self {
        Self {
            amount: admission.estimated_cost,
            basis: if admission.unpriced {
                CostBasis::Unpriced
            } else {
                CostBasis::Estimate
            },
        }
    }
}

/// [`COST_USD`] and [`COST_BASIS`] for `cost`: never negative (a
/// settlement is never below zero, but if one were it would show as `0`).
#[must_use]
pub fn cost_headers(cost: Cost) -> HeaderMap {
    let micros = cost.amount.get().max(0);
    let usd = format!(
        "{}.{:06}",
        micros / MICROS_PER_DOLLAR,
        micros % MICROS_PER_DOLLAR
    );
    let mut headers = HeaderMap::new();
    headers.insert(COST_USD, text(&usd));
    headers.insert(COST_BASIS, HeaderValue::from_static(cost.basis.as_str()));
    headers
}

/// The headers for an admitted request: the tightest dollar and token
/// budgets of `view`, each with whose it is. A measure no budget limits
/// gets no header.
#[must_use]
pub fn view_headers(view: &BudgetView) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let Some(tightest) = view.tightest_usd() {
        headers.insert(REMAINING_USD, text(&tightest.remaining.to_string()));
        headers.insert(
            REMAINING_USD_FOR,
            text(&label(tightest.scope, tightest.period)),
        );
    }
    if let Some(tightest) = view.tightest_tokens() {
        headers.insert(REMAINING_TOKENS, HeaderValue::from(tightest.remaining));
        headers.insert(
            REMAINING_TOKENS_FOR,
            text(&label(tightest.scope, tightest.period)),
        );
    }
    if view.over_limit {
        headers.insert(OVER_LIMIT, HeaderValue::from_static("true"));
    }
    headers
}

/// The headers for a refusal: which team or member budget is used up.
/// Nothing for the org's cap or any other refusal.
#[must_use]
pub fn refusal_headers(error: &AdmitError) -> HeaderMap {
    let mut headers = HeaderMap::new();
    if let AdmitError::Exhausted { scope, period } = error
        && *scope != BudgetScope::Org
    {
        headers.insert(EXHAUSTED, text(&label(*scope, *period)));
    }
    headers
}

/// `member/daily`, `team/weekly`, ...
fn label(scope: BudgetScope, period: Period) -> String {
    format!("{}/{}", scope.as_str(), period.as_str())
}

/// A header value from text Garmr wrote itself: ASCII digits, letters, `.`
/// and `/`, so always valid.
fn text(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).unwrap_or_else(|_| HeaderValue::from_static("invalid"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{budget::Remaining, money::Micros};

    fn budget(
        scope: BudgetScope,
        period: Period,
        micros: Option<i64>,
        tokens: Option<u64>,
    ) -> Remaining {
        Remaining {
            scope,
            period,
            limit_micros: micros.map(Micros::new),
            remaining_micros: micros.map(Micros::new),
            limit_tokens: tokens,
            remaining_tokens: tokens,
        }
    }

    fn names(headers: &HeaderMap) -> Vec<&str> {
        let mut names: Vec<_> = headers.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        names
    }

    #[test]
    fn the_tightest_dollar_and_token_budgets_become_headers_in_decimal_dollars() {
        // Arrange
        let view = BudgetView {
            budgets: vec![
                budget(
                    BudgetScope::Team,
                    Period::Monthly,
                    Some(41_250_000),
                    Some(900),
                ),
                budget(BudgetScope::Developer, Period::Daily, Some(5_000_000), None),
            ],
            over_limit: false,
        };

        // Act
        let headers = view_headers(&view);

        // Assert
        assert_eq!(headers[REMAINING_USD], "5.00");
        assert_eq!(headers[REMAINING_USD_FOR], "member/daily");
        assert_eq!(headers[REMAINING_TOKENS], "900");
        assert_eq!(headers[REMAINING_TOKENS_FOR], "team/monthly");
        assert!(headers.get(OVER_LIMIT).is_none());
    }

    #[test]
    fn fractions_of_a_cent_are_kept_exactly() {
        // Arrange
        let view = BudgetView {
            budgets: vec![budget(
                BudgetScope::Team,
                Period::Weekly,
                Some(41_250_001),
                None,
            )],
            over_limit: false,
        };

        // Act + Assert
        assert_eq!(view_headers(&view)[REMAINING_USD], "41.250001");
    }

    #[test]
    fn an_empty_view_adds_no_header_and_over_limit_adds_one() {
        // Arrange
        let empty = BudgetView::default();
        let over = BudgetView {
            budgets: vec![budget(BudgetScope::Developer, Period::Daily, Some(0), None)],
            over_limit: true,
        };

        // Act + Assert
        assert!(view_headers(&empty).is_empty());
        assert_eq!(
            names(&view_headers(&over)),
            [
                "x-garmr-budget-over-limit",
                "x-garmr-budget-remaining-usd",
                "x-garmr-budget-remaining-usd-for"
            ]
        );
        assert_eq!(view_headers(&over)[REMAINING_USD], "0.00");
    }

    fn settlement(micros: i64, unpriced: bool) -> Settlement {
        Settlement {
            amount: Micros::new(micros),
            tokens: 10,
            #[cfg(feature = "mcp")]
            tool_calls: 0,
            outcome: crate::budget::settle::SettleOutcome::Completed,
            flags: Vec::new(),
            override_version: None,
            notes: crate::pricing::PriceNotes {
                unpriced,
                ..crate::pricing::PriceNotes::NONE
            },
        }
    }

    #[test]
    fn the_cost_is_decimal_dollars_with_six_places_and_its_basis() {
        // Arrange
        let cases = [
            (0, "0.000000"),
            (1, "0.000001"),
            (4_215, "0.004215"),
            (12_500_000, "12.500000"),
            (-3, "0.000000"),
        ];

        for (micros, expected) in cases {
            // Act
            let headers = cost_headers(Cost::settled(Some(&settlement(micros, false))));

            // Assert
            assert_eq!(headers[COST_USD], expected, "{micros}");
            assert_eq!(headers[COST_BASIS], "settled");
        }
    }

    #[test]
    fn no_settlement_costs_nothing_and_an_unpriced_one_says_so() {
        // Act + Assert
        assert_eq!(Cost::settled(None), Cost::NOTHING);
        assert_eq!(Cost::NOTHING.amount, Micros::ZERO);
        assert_eq!(
            Cost::settled(Some(&settlement(0, true))).basis,
            CostBasis::Unpriced
        );
    }

    #[test]
    fn an_estimate_is_the_admission_s_estimated_cost_unless_unpriced() {
        // Arrange
        let priced = crate::budget::test_support::admission();
        let unpriced = Admission {
            unpriced: true,
            estimated_cost: Micros::ZERO,
            ..crate::budget::test_support::admission()
        };

        // Act
        let priced = Cost::estimate(&priced);
        let unpriced = Cost::estimate(&unpriced);

        // Assert
        assert_eq!(priced.amount, Micros::new(500_000));
        assert_eq!(priced.basis, CostBasis::Estimate);
        assert_eq!(cost_headers(priced)[COST_BASIS], "estimate");
        assert_eq!(unpriced.amount, Micros::ZERO);
        assert_eq!(cost_headers(unpriced)[COST_BASIS], "unpriced");
    }

    #[test]
    fn only_a_team_or_member_refusal_names_its_budget() {
        // Arrange
        let team = AdmitError::Exhausted {
            scope: BudgetScope::Team,
            period: Period::Weekly,
        };
        let org = AdmitError::Exhausted {
            scope: BudgetScope::Org,
            period: Period::Daily,
        };

        // Act + Assert
        assert_eq!(refusal_headers(&team)[EXHAUSTED], "team/weekly");
        for other in [
            org,
            AdmitError::StoreUnavailable,
            AdmitError::ModelNotPriced,
            AdmitError::Unpriceable,
        ] {
            assert!(refusal_headers(&other).is_empty(), "{other:?}");
        }
    }
}
