//! What a caller has left: their own and their team's budgets, as admission
//! saw them. The response headers and the "my budget" endpoint both build
//! it from the same spend with the same rule; the headers also count the
//! request's own hold (strict), the endpoint holds nothing.
//!
//! **Never the org's.** The org cap still applies to every request, but
//! its limit and spend are never shown to developers, not even as which
//! budget is tightest. A developer may therefore see money left and still
//! be refused by the org cap; the refusal names the organization.

use crate::{money::Micros, period::Period};

use super::BudgetScope;

/// One of the caller's budgets (team or developer, never org): its limits,
/// and what is left of each after the request's hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Remaining {
    pub scope: BudgetScope,
    pub period: Period,
    pub limit_micros: Option<Micros>,
    /// Never negative: a budget passed under the `alert` policy shows zero.
    pub remaining_micros: Option<Micros>,
    pub limit_tokens: Option<u64>,
    pub remaining_tokens: Option<u64>,
}

/// The tightest budget for one measure: whose it is and what is left.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tightest<T> {
    pub scope: BudgetScope,
    pub period: Period,
    pub remaining: T,
}

/// The caller's own and team budgets, in rule order (team before
/// developer, then daily, weekly, monthly). Empty when none applies.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BudgetView {
    pub budgets: Vec<Remaining>,
    /// An `alert` policy let the request past one of these budgets. Never
    /// set by the org's.
    pub over_limit: bool,
}

impl BudgetView {
    /// The budget with the fewest dollars left; ties go to the first in
    /// rule order. `None` when no budget limits dollars.
    #[must_use]
    pub fn tightest_usd(&self) -> Option<Tightest<Micros>> {
        self.tightest(|budget| budget.remaining_micros)
    }

    /// The budget with the fewest tokens left; ties as for dollars.
    #[must_use]
    pub fn tightest_tokens(&self) -> Option<Tightest<u64>> {
        self.tightest(|budget| budget.remaining_tokens)
    }

    fn tightest<T: Ord + Copy>(
        &self,
        left: impl Fn(&Remaining) -> Option<T>,
    ) -> Option<Tightest<T>> {
        // `min_by_key` keeps the first of equal minimums: rule order.
        self.budgets
            .iter()
            .filter_map(|budget| left(budget).map(|remaining| (budget, remaining)))
            .min_by_key(|&(_, remaining)| remaining)
            .map(|(budget, remaining)| Tightest {
                scope: budget.scope,
                period: budget.period,
                remaining,
            })
    }
}
