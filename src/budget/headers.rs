//! The remaining-budget headers Garmr adds to responses (decision 9 of the
//! milestone 3 plan). Values come only from a [`BudgetView`] or a refusal,
//! never from upstream, and never describe the org's budget.

use axum::http::{HeaderMap, HeaderName, HeaderValue};

use super::{AdmitError, BudgetScope, BudgetView};
use crate::period::Period;

/// Dollars left of the tightest budget, such as `41.25`.
pub const REMAINING_USD: HeaderName = HeaderName::from_static("x-garmr-budget-remaining-usd");
/// Whose budget that is: `developer/daily`, `team/monthly` and so on.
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
/// On a refusal: the team or developer budget that is used up.
pub const EXHAUSTED: HeaderName = HeaderName::from_static("x-garmr-budget-exhausted");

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

/// The headers for a refusal: which team or developer budget is used up.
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

/// `developer/daily`, `team/weekly`, ...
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
        assert_eq!(headers[REMAINING_USD_FOR], "developer/daily");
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

    #[test]
    fn only_a_team_or_developer_refusal_names_its_budget() {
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
