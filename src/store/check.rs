//! Whether a request fits its budgets, given what has been spent. One rule
//! for both sources of spend: the locked counters in Postgres, and the
//! in-memory counters (`spend`), used during an outage and in ephemeral mode.

use super::counters::{ClaimsBy, Counters, Spent, SpentBy, stored};
use crate::{
    budget::{AdmitError, BudgetScope, BudgetView, Remaining, rules::Limit},
    money::Micros,
    policy::Enforcement,
};

/// What a request holds: its estimated cost, tokens and (for MCP) tool calls
/// (nothing in loose mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Charge {
    pub(super) micros: Micros,
    pub(super) tokens: u64,
    #[cfg(feature = "mcp")]
    pub(super) tool_calls: u64,
}

impl Charge {
    pub(super) const NOTHING: Self = Self {
        micros: Micros::ZERO,
        tokens: 0,
        #[cfg(feature = "mcp")]
        tool_calls: 0,
    };

    /// Whether this charge doesn't fit `limit` given `spent`: the limit is
    /// already reached (so a zero limit blocks everything), or adding the
    /// charge would pass it.
    pub(super) fn exceeds(self, limit: &Limit, spent: Spent) -> bool {
        let over =
            |spent: i64, charge: i64, cap: i64| spent >= cap || spent.saturating_add(charge) > cap;
        let micros = limit
            .micros
            .is_some_and(|cap| over(spent.micros, self.micros.get(), cap.get()));
        let tokens = limit
            .tokens
            .is_some_and(|cap| over(spent.tokens, self.tokens_stored(), stored(cap)));
        #[cfg(feature = "mcp")]
        let tool_calls = limit
            .tool_calls
            .is_some_and(|cap| over(spent.tool_calls, self.tool_calls_stored(), stored(cap)));
        #[cfg(not(feature = "mcp"))]
        let tool_calls = false;
        micros || tokens || tool_calls
    }

    pub(super) fn tokens_stored(self) -> i64 {
        stored(self.tokens)
    }

    #[cfg(feature = "mcp")]
    pub(super) fn tool_calls_stored(self) -> i64 {
        stored(self.tool_calls)
    }
}

/// What admission checks a request against: each limit, and whether its
/// policy is `alert` (let it through, flagged) rather than `block`.
pub(super) struct Check {
    pub(super) counters: Counters,
    pub(super) limits: Vec<(Limit, bool)>,
}

/// An admitted request's verdict: whether an `alert` limit was passed, and
/// what the caller has left (from the same spend).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Judged {
    pub(super) over_limit: bool,
    pub(super) view: BudgetView,
}

impl Check {
    /// The first limit some live budget claim leaves unbounded in a
    /// measure it caps ([`ClaimsBy::unbounded`]), if any.
    pub(super) fn unbounded_by(&self, claims: &ClaimsBy) -> Option<&Limit> {
        self.limits
            .iter()
            .map(|(limit, _)| limit)
            .find(|limit| claims.unbounded(self.counters.subject(limit.scope), limit))
    }

    /// Judges a request holding `charge` against `spent`, as [`Check::judge`],
    /// and if it is admitted, what is left ([`Check::view`]).
    pub(super) fn assess(
        &self,
        enforcement: Enforcement,
        charge: Charge,
        spent: &SpentBy,
    ) -> Result<Judged, AdmitError> {
        let over_limit = self.judge(enforcement, charge, spent)?;
        Ok(Judged {
            over_limit,
            view: self.view(enforcement, charge, spent),
        })
    }

    /// Judges a request holding `charge` against `spent`. Strict refuses a
    /// charge that doesn't fit; loose refuses only a budget already used
    /// up. Returns whether an `alert` limit was passed.
    pub(super) fn judge(
        &self,
        enforcement: Enforcement,
        charge: Charge,
        spent: &SpentBy,
    ) -> Result<bool, AdmitError> {
        let mut over_limit = false;
        for (limit, alert) in &self.limits {
            let spent = spent.of(self.counters.subject(limit.scope), limit.period);
            if refuses(enforcement, charge, limit, spent) {
                if !alert {
                    return Err(exhausted(limit));
                }
                over_limit = true;
            }
        }
        Ok(over_limit)
    }

    /// What is left of each team and developer budget once `charge` is held
    /// (nothing is held in loose mode), from the same spend and the same
    /// rule as [`Check::judge`]. Never the org's: see [`BudgetView`].
    pub(super) fn view(
        &self,
        enforcement: Enforcement,
        charge: Charge,
        spent: &SpentBy,
    ) -> BudgetView {
        let shown: Vec<_> = self
            .limits
            .iter()
            .filter(|(limit, _)| {
                let not_org = limit.scope != BudgetScope::Org;
                #[cfg(feature = "mcp")]
                {
                    not_org && shows_in_view(limit)
                }
                #[cfg(not(feature = "mcp"))]
                {
                    not_org
                }
            })
            .map(|(limit, alert)| {
                let spent = spent.of(self.counters.subject(limit.scope), limit.period);
                (limit, *alert, spent)
            })
            .collect();
        BudgetView {
            budgets: shown
                .iter()
                .map(|&(limit, _, spent)| remaining(limit, charge, spent))
                .collect(),
            over_limit: shown
                .iter()
                .any(|&(limit, alert, spent)| alert && refuses(enforcement, charge, limit, spent)),
        }
    }
}

/// Whether `limit` caps a measure that [`BudgetView`] reports.
///
/// Tool-call-only budgets are omitted until [`Remaining`] carries tool-call
/// limits and remaining counts, so `/garmr/v1/budget` and `/garmr/v1/estimate/*`
/// never emit an entry whose limit and remaining fields are all `null`.
#[cfg(feature = "mcp")]
fn shows_in_view(limit: &Limit) -> bool {
    limit.micros.is_some() || limit.tokens.is_some()
}

/// Whether `limit` turns away a request holding `charge`: strict refuses a
/// charge that doesn't fit, loose only a budget already used up. The one
/// rule behind both the decision and the view's over-limit flag.
fn refuses(enforcement: Enforcement, charge: Charge, limit: &Limit, spent: Spent) -> bool {
    match enforcement {
        Enforcement::Strict => charge.exceeds(limit, spent),
        Enforcement::Loose => spent.reaches(limit),
    }
}

/// What is left of `limit` once `charge` is added to `spent`; zero, never
/// negative, if an `alert` policy let spend pass it.
fn remaining(limit: &Limit, charge: Charge, spent: Spent) -> Remaining {
    let used_micros = spent.micros.saturating_add(charge.micros.get());
    let used_tokens = spent.tokens.saturating_add(charge.tokens_stored());
    Remaining {
        scope: limit.scope,
        period: limit.period,
        limit_micros: limit.micros,
        remaining_micros: limit
            .micros
            .map(|cap| Micros::new(cap.get().saturating_sub(used_micros).max(0))),
        limit_tokens: limit.tokens,
        remaining_tokens: limit
            .tokens
            .map(|cap| u64::try_from(stored(cap).saturating_sub(used_tokens)).unwrap_or(0)),
    }
}

pub(super) fn exhausted(limit: &Limit) -> AdmitError {
    AdmitError::Exhausted {
        scope: limit.scope,
        period: limit.period,
    }
}

#[cfg(test)]
mod tests {
    use time::UtcDateTime;
    use uuid::Uuid;

    use super::*;
    use crate::{
        budget::{BudgetScope, Tightest},
        identity::Identity,
        period::{Period, PeriodStarts},
    };

    fn identity() -> Identity {
        Identity {
            key_id: Uuid::new_v4(),
            key_label: "laptop".into(),
            membership_id: Uuid::new_v4(),
            org_id: Uuid::new_v4(),
            org: "acme".into(),
            team_id: Uuid::new_v4(),
            team: "payments".into(),
            developer_id: Uuid::new_v4(),
            developer: "alice".into(),
        }
    }

    fn usd(dollars: i64) -> Micros {
        Micros::new(dollars * 1_000_000)
    }

    fn limit(
        scope: BudgetScope,
        period: Period,
        dollars: Option<i64>,
        tokens: Option<u64>,
    ) -> Limit {
        Limit {
            scope,
            period,
            micros: dollars.map(usd),
            tokens,
            #[cfg(feature = "mcp")]
            tool_calls: None,
        }
    }

    /// A check for `identity` against `limits` (each with its alert flag).
    fn check(identity: &Identity, limits: Vec<(Limit, bool)>) -> Check {
        let at = UtcDateTime::from_unix_timestamp(1_793_000_000).unwrap();
        Check {
            counters: Counters::of(identity, PeriodStarts::at(at)),
            limits,
        }
    }

    /// Spend per (subject, period), in dollars and tokens.
    fn spent(entries: &[(Uuid, Period, i64, i64)]) -> SpentBy {
        entries
            .iter()
            .map(|&(subject, period, dollars, tokens)| {
                let spent = Spent {
                    micros: usd(dollars).get(),
                    tokens,
                    #[cfg(feature = "mcp")]
                    tool_calls: 0,
                };
                ((subject, period), spent)
            })
            .collect()
    }

    fn charge(dollars: i64, tokens: u64) -> Charge {
        Charge {
            micros: usd(dollars),
            tokens,
            #[cfg(feature = "mcp")]
            tool_calls: 0,
        }
    }

    #[test]
    fn the_view_shows_what_is_left_of_each_own_and_team_budget_after_the_charge() {
        // Arrange
        let who = identity();
        let check = check(
            &who,
            vec![
                (
                    limit(BudgetScope::Team, Period::Monthly, Some(100), None),
                    false,
                ),
                (
                    limit(BudgetScope::Developer, Period::Daily, Some(10), None),
                    false,
                ),
            ],
        );
        let spent = spent(&[
            (who.team_id, Period::Monthly, 40, 0),
            (who.membership_id, Period::Daily, 3, 0),
        ]);

        // Act
        let view = check.view(Enforcement::Strict, charge(2, 0), &spent);

        // Assert
        let left: Vec<_> = view
            .budgets
            .iter()
            .map(|b| (b.scope, b.period, b.remaining_micros))
            .collect();
        assert_eq!(
            left,
            [
                (BudgetScope::Team, Period::Monthly, Some(usd(58))),
                (BudgetScope::Developer, Period::Daily, Some(usd(5))),
            ]
        );
        assert_eq!(
            view.tightest_usd(),
            Some(Tightest {
                scope: BudgetScope::Developer,
                period: Period::Daily,
                remaining: usd(5),
            })
        );
        assert!(!view.over_limit);
    }

    #[test]
    fn dollars_and_tokens_can_be_bound_by_different_budgets() {
        // Arrange
        let who = identity();
        let check = check(
            &who,
            vec![
                (
                    limit(BudgetScope::Team, Period::Daily, None, Some(1_000)),
                    false,
                ),
                (
                    limit(BudgetScope::Developer, Period::Daily, Some(10), None),
                    false,
                ),
            ],
        );
        let spent = spent(&[
            (who.team_id, Period::Daily, 0, 900),
            (who.membership_id, Period::Daily, 1, 0),
        ]);

        // Act
        let view = check.view(Enforcement::Strict, Charge::NOTHING, &spent);

        // Assert
        assert_eq!(
            view.tightest_usd().map(|t| (t.scope, t.remaining)),
            Some((BudgetScope::Developer, usd(9)))
        );
        assert_eq!(
            view.tightest_tokens().map(|t| (t.scope, t.remaining)),
            Some((BudgetScope::Team, 100))
        );
    }

    #[test]
    fn a_measure_with_no_limit_has_no_tightest_budget() {
        // Arrange
        let who = identity();
        let dollars_only = check(
            &who,
            vec![(
                limit(BudgetScope::Developer, Period::Weekly, Some(10), None),
                false,
            )],
        );
        let none = check(&who, Vec::new());
        let nothing = spent(&[]);

        // Act
        let dollars_view = dollars_only.view(Enforcement::Strict, Charge::NOTHING, &nothing);
        let empty_view = none.view(Enforcement::Strict, Charge::NOTHING, &nothing);

        // Assert
        assert!(dollars_view.tightest_usd().is_some());
        assert_eq!(dollars_view.tightest_tokens(), None);
        assert!(empty_view.budgets.is_empty());
        assert_eq!(empty_view.tightest_usd(), None);
        assert_eq!(empty_view.tightest_tokens(), None);
    }

    #[test]
    fn the_org_budget_never_shows_even_when_it_is_the_tightest() {
        // Arrange: the org has a cent left; the team has plenty. The org's
        // alert limit is already passed.
        let who = identity();
        let check = check(
            &who,
            vec![
                (
                    limit(BudgetScope::Org, Period::Daily, Some(1), Some(10)),
                    true,
                ),
                (
                    limit(BudgetScope::Team, Period::Monthly, Some(100), None),
                    false,
                ),
            ],
        );
        let spent = spent(&[(who.org_id, Period::Daily, 1, 10)]);

        // Act
        let view = check.view(Enforcement::Strict, charge(0, 5), &spent);

        // Assert
        assert!(view.budgets.iter().all(|b| b.scope != BudgetScope::Org));
        assert_eq!(view.budgets.len(), 1);
        assert_eq!(
            view.tightest_usd().map(|t| (t.scope, t.remaining)),
            Some((BudgetScope::Team, usd(100)))
        );
        assert_eq!(view.tightest_tokens(), None);
        assert!(!view.over_limit, "an org limit must not set the flag");
    }

    #[test]
    fn passing_an_alert_limit_leaves_nothing_and_flags_over_limit() {
        // Arrange: $9 of $10 spent, a $2 hold, alert rather than block.
        let who = identity();
        let check = check(
            &who,
            vec![(
                limit(BudgetScope::Developer, Period::Daily, Some(10), None),
                true,
            )],
        );
        let spent = spent(&[(who.membership_id, Period::Daily, 9, 0)]);

        // Act
        let strict = check.view(Enforcement::Strict, charge(2, 0), &spent);
        let loose_used_up = check.view(
            Enforcement::Loose,
            Charge::NOTHING,
            &self::spent(&[(who.membership_id, Period::Daily, 10, 0)]),
        );
        let loose_with_room = check.view(Enforcement::Loose, Charge::NOTHING, &spent);

        // Assert
        assert_eq!(strict.budgets[0].remaining_micros, Some(Micros::ZERO));
        assert!(strict.over_limit);
        assert_eq!(
            loose_used_up.budgets[0].remaining_micros,
            Some(Micros::ZERO)
        );
        assert!(loose_used_up.over_limit);
        assert_eq!(loose_with_room.budgets[0].remaining_micros, Some(usd(1)));
        assert!(!loose_with_room.over_limit);
    }

    #[test]
    fn ties_go_to_the_first_budget_in_rule_order() {
        // Arrange: $5 left on each; rules list team before developer and
        // daily before monthly.
        let who = identity();
        let check = check(
            &who,
            vec![
                (
                    limit(BudgetScope::Team, Period::Daily, Some(5), None),
                    false,
                ),
                (
                    limit(BudgetScope::Developer, Period::Daily, Some(5), None),
                    false,
                ),
                (
                    limit(BudgetScope::Developer, Period::Monthly, Some(5), None),
                    false,
                ),
            ],
        );

        // Act
        let view = check.view(Enforcement::Strict, Charge::NOTHING, &spent(&[]));

        // Assert
        assert_eq!(
            view.tightest_usd().map(|t| (t.scope, t.period)),
            Some((BudgetScope::Team, Period::Daily))
        );
    }

    /// A model priced at $0 holds a zero charge: it never uses up a cap,
    /// but once other spending has reached the cap it is refused like any
    /// other request (the limit is "reached", whatever the charge).
    #[test]
    fn a_zero_charge_fits_below_a_dollar_cap_and_is_refused_at_or_past_it() {
        // Arrange: a $1 cap.
        let cap = limit(BudgetScope::Developer, Period::Daily, Some(1), None);
        let micros = |micros: i64| Spent {
            micros,
            tokens: 0,
            #[cfg(feature = "mcp")]
            tool_calls: 0,
        };

        // Act
        let below = Charge::NOTHING.exceeds(&cap, micros(999_999));
        let at = Charge::NOTHING.exceeds(&cap, micros(1_000_000));
        let past = Charge::NOTHING.exceeds(&cap, micros(1_000_001));

        // Assert
        assert!(!below, "a zero charge fits while the cap is not reached");
        assert!(at, "a reached cap refuses a zero charge");
        assert!(past, "a passed cap refuses a zero charge");
    }

    #[test]
    fn a_zero_charge_fits_below_a_token_cap_and_is_refused_at_or_past_it() {
        // Arrange: a 1,000-token cap.
        let cap = limit(BudgetScope::Developer, Period::Daily, None, Some(1_000));
        let tokens = |tokens: i64| Spent {
            micros: 0,
            tokens,
            #[cfg(feature = "mcp")]
            tool_calls: 0,
        };

        // Act
        let below = Charge::NOTHING.exceeds(&cap, tokens(999));
        let at = Charge::NOTHING.exceeds(&cap, tokens(1_000));
        let past = Charge::NOTHING.exceeds(&cap, tokens(1_001));

        // Assert
        assert!(!below, "a zero charge fits while the cap is not reached");
        assert!(at, "a reached cap refuses a zero charge");
        assert!(past, "a passed cap refuses a zero charge");
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn tool_calls_only_budgets_are_omitted_from_the_view() {
        // Arrange: tool-calls-only team and developer budgets alongside a
        // combined dollar + tool-calls budget.
        let who = identity();
        let team_tool_only = Limit {
            scope: BudgetScope::Team,
            period: Period::Daily,
            micros: None,
            tokens: None,
            tool_calls: Some(50),
        };
        let member_tool_only = Limit {
            scope: BudgetScope::Developer,
            period: Period::Daily,
            micros: None,
            tokens: None,
            tool_calls: Some(20),
        };
        let combined = Limit {
            scope: BudgetScope::Developer,
            period: Period::Monthly,
            micros: Some(usd(10)),
            tokens: None,
            tool_calls: Some(100),
        };
        let check = check(
            &who,
            vec![
                (team_tool_only, false),
                (member_tool_only, false),
                (combined, false),
            ],
        );

        // Act
        let view = check.view(Enforcement::Strict, Charge::NOTHING, &spent(&[]));

        // Assert: only the budget with a dollar/token measure appears.
        assert_eq!(view.budgets.len(), 1, "{:?}", view.budgets);
        assert_eq!(view.budgets[0].scope, BudgetScope::Developer);
        assert_eq!(view.budgets[0].period, Period::Monthly);
        assert_eq!(view.budgets[0].limit_micros, Some(usd(10)));
    }
}
