//! An org's budgets, policies and prices, and which of them apply to one
//! request. Pure: the control snapshot holds the versions, loaded from
//! Postgres, and admission reads them here without touching the database.
//!
//! Every setting is a history of versions; the one in force at an instant is
//! the latest whose `effective_from` is at or before it.
//!
//! **A team can only tighten.** The org cap is enforced under the org's own
//! policies. A team's budgets, and the request's strategy, use the stricter
//! of the org's and the team's settings.

use std::sync::Arc;

use time::UtcDateTime;
use uuid::Uuid;

use super::BudgetScope;
use crate::{
    identity::Identity,
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
    pricing::{PriceBook, PriceBooks},
};

/// Whose spend a budget limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Org,
    Team(Uuid),
    /// Each developer in the team without a developer budget of their own.
    TeamDefaultDeveloper(Uuid),
    /// One membership.
    Developer(Uuid),
}

/// One budget version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetVersion {
    pub target: Target,
    pub period: Period,
    /// `None`: no limit on this measure.
    pub limit_micros: Option<Micros>,
    pub limit_tokens: Option<u64>,
    #[cfg(feature = "mcp")]
    pub limit_tool_calls: Option<u64>,
    /// A disabled version removes the budget from its start on. A disabled
    /// developer budget hands the developer back to the team default.
    pub enabled: bool,
    pub effective_from: UtcDateTime,
}

/// One policy version, for the org (`team_id: None`) or one team. `None`
/// settings inherit: from the org, then the default. A team's setting can
/// only make its own budgets stricter than the org's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyVersion {
    pub team_id: Option<Uuid>,
    pub on_store_unavailable: Option<StoreUnavailable>,
    pub on_budget_exhausted: Option<BudgetExhausted>,
    pub on_unknown_model: Option<UnknownModel>,
    pub enforcement: Option<Enforcement>,
    pub effective_from: UtcDateTime,
}

/// The policies in force for one org or team.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policies {
    pub on_store_unavailable: StoreUnavailable,
    pub on_budget_exhausted: BudgetExhausted,
    pub on_unknown_model: UnknownModel,
    pub enforcement: Enforcement,
}

impl Default for Policies {
    /// ADR 0004's defaults, and strict enforcement.
    fn default() -> Self {
        Self {
            on_store_unavailable: StoreUnavailable::Allow,
            on_budget_exhausted: BudgetExhausted::Block,
            on_unknown_model: UnknownModel::ChargeReservation,
            enforcement: Enforcement::Strict,
        }
    }
}

/// One limit that applies to a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limit {
    pub scope: BudgetScope,
    pub period: Period,
    pub micros: Option<Micros>,
    pub tokens: Option<u64>,
    #[cfg(feature = "mcp")]
    pub tool_calls: Option<u64>,
}

/// Everything admission needs about one org.
#[derive(Debug, Clone)]
pub struct OrgRules {
    pub budgets: Vec<BudgetVersion>,
    pub policies: Vec<PolicyVersion>,
    /// A book per provider, by slug: its catalog with this org's overrides
    /// for it. A provider with no book can't be priced, and is refused.
    pub prices: PriceBooks,
}

impl OrgRules {
    /// An org with no budgets or policies, at catalog prices: one book, for
    /// its catalog's provider.
    #[must_use]
    pub fn unrestricted(prices: Arc<PriceBook>) -> Self {
        Self {
            budgets: Vec::new(),
            policies: Vec::new(),
            prices: PriceBooks::new([prices]),
        }
    }

    /// The org's own policies at `at`: its latest version's settings, else
    /// the defaults. These govern the org's budgets (the org cap).
    #[must_use]
    pub fn org_policies(&self, at: UtcDateTime) -> Policies {
        let org = self.latest_policy(None, at);
        let defaults = Policies::default();
        Policies {
            on_store_unavailable: org
                .and_then(|p| p.on_store_unavailable)
                .unwrap_or(defaults.on_store_unavailable),
            on_budget_exhausted: org
                .and_then(|p| p.on_budget_exhausted)
                .unwrap_or(defaults.on_budget_exhausted),
            on_unknown_model: org
                .and_then(|p| p.on_unknown_model)
                .unwrap_or(defaults.on_unknown_model),
            enforcement: org
                .and_then(|p| p.enforcement)
                .unwrap_or(defaults.enforcement),
        }
    }

    /// The policies for `team_id`'s requests and its own budgets at `at`:
    /// each setting is the stricter of the org's and the team's, so a team
    /// can tighten what the org allows, never loosen it. The request's
    /// strategy comes from here (strict if either says strict).
    #[must_use]
    pub fn policies(&self, team_id: Uuid, at: UtcDateTime) -> Policies {
        let org = self.org_policies(at);
        let Some(team) = self.latest_policy(Some(team_id), at) else {
            return org;
        };
        Policies {
            on_store_unavailable: stricter(org.on_store_unavailable, team.on_store_unavailable),
            on_budget_exhausted: stricter(org.on_budget_exhausted, team.on_budget_exhausted),
            on_unknown_model: stricter(org.on_unknown_model, team.on_unknown_model),
            enforcement: stricter(org.enforcement, team.enforcement),
        }
    }

    fn latest_policy(&self, team: Option<Uuid>, at: UtcDateTime) -> Option<&PolicyVersion> {
        in_force(
            self.policies
                .iter()
                .filter(|version| version.team_id == team),
            at,
            |version| version.effective_from,
        )
    }

    /// The limits that apply to `identity`'s request at `at`, ordered by
    /// scope (org, team, developer) then period (daily, weekly, monthly), so
    /// the first refusal named is always the same.
    #[must_use]
    pub fn limits(&self, identity: &Identity, at: UtcDateTime) -> Vec<Limit> {
        let version = |target: Target, period: Period| {
            in_force(
                self.budgets
                    .iter()
                    .filter(|budget| budget.target == target && budget.period == period),
                at,
                |budget| budget.effective_from,
            )
        };
        let enabled = |budget: &&BudgetVersion| budget.enabled;
        let scopes = [BudgetScope::Org, BudgetScope::Team, BudgetScope::Developer];
        scopes
            .into_iter()
            .flat_map(|scope| Period::ALL.map(|period| (scope, period)))
            .filter_map(|(scope, period)| {
                let budget = match scope {
                    BudgetScope::Org => version(Target::Org, period).filter(enabled),
                    BudgetScope::Team => {
                        version(Target::Team(identity.team_id), period).filter(enabled)
                    }
                    // The developer's own budget, unless it is missing or
                    // disabled; then the team's default for developers.
                    BudgetScope::Developer => {
                        version(Target::Developer(identity.membership_id), period)
                            .filter(enabled)
                            .or_else(|| {
                                version(Target::TeamDefaultDeveloper(identity.team_id), period)
                                    .filter(enabled)
                            })
                    }
                }?;
                Some(Limit {
                    scope,
                    period,
                    micros: budget.limit_micros,
                    tokens: budget.limit_tokens,
                    #[cfg(feature = "mcp")]
                    tool_calls: budget.limit_tool_calls,
                })
            })
            .collect()
    }
}

/// The latest of `versions` started at or before `at`.
fn in_force<'a, T>(
    versions: impl Iterator<Item = &'a T>,
    at: UtcDateTime,
    starts: impl Fn(&T) -> UtcDateTime,
) -> Option<&'a T> {
    versions
        .filter(|version| starts(version) <= at)
        .max_by_key(|version| starts(version))
}

/// The stricter of the org's setting and the team's, if the team sets one.
fn stricter<T: Strictness>(org: T, team: Option<T>) -> T {
    team.map_or(
        org,
        |team| {
            if team.rank() > org.rank() { team } else { org }
        },
    )
}

/// How strict a setting is: a team may only move up this order.
trait Strictness: Copy {
    fn rank(self) -> u8;
}

impl Strictness for Enforcement {
    fn rank(self) -> u8 {
        match self {
            Self::Loose => 0,
            Self::Strict => 1,
        }
    }
}

impl Strictness for BudgetExhausted {
    fn rank(self) -> u8 {
        match self {
            Self::Alert => 0,
            Self::Block => 1,
        }
    }
}

impl Strictness for UnknownModel {
    fn rank(self) -> u8 {
        match self {
            Self::ChargeReservation => 0,
            Self::Block => 1,
        }
    }
}

impl Strictness for StoreUnavailable {
    fn rank(self) -> u8 {
        match self {
            Self::Allow => 0,
            Self::Block => 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use time::macros::utc_datetime;

    use super::*;
    use crate::{identity::test_support::alice, pricing::Catalog};

    const JAN: UtcDateTime = utc_datetime!(2026-01-01 00:00);
    const FEB: UtcDateTime = utc_datetime!(2026-02-01 00:00);
    const MAR: UtcDateTime = utc_datetime!(2026-03-01 00:00);

    fn rules(budgets: Vec<BudgetVersion>, policies: Vec<PolicyVersion>) -> OrgRules {
        OrgRules {
            budgets,
            policies,
            prices: PriceBooks::new([Arc::new(PriceBook::new(
                Arc::new(Catalog::built_in().expect("catalog")),
                Vec::new(),
            ))]),
        }
    }

    fn budget(target: Target, period: Period, dollars: i64, from: UtcDateTime) -> BudgetVersion {
        BudgetVersion {
            target,
            period,
            limit_micros: Some(Micros::new(dollars * 1_000_000)),
            limit_tokens: None,
            #[cfg(feature = "mcp")]
            limit_tool_calls: None,
            enabled: true,
            effective_from: from,
        }
    }

    fn policy(team_id: Option<Uuid>, from: UtcDateTime) -> PolicyVersion {
        PolicyVersion {
            team_id,
            on_store_unavailable: None,
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: None,
            effective_from: from,
        }
    }

    fn dollars(limit: &Limit) -> i64 {
        limit.micros.expect("a dollar limit").get() / 1_000_000
    }

    #[test]
    fn with_nothing_set_the_defaults_apply_and_nothing_limits() {
        // Arrange
        let rules = rules(Vec::new(), Vec::new());
        let alice = alice();

        // Act + Assert
        assert_eq!(rules.policies(alice.team_id, FEB), Policies::default());
        assert_eq!(rules.org_policies(FEB), Policies::default());
        assert_eq!(Policies::default().enforcement, Enforcement::Strict);
        assert_eq!(
            Policies::default().on_store_unavailable,
            StoreUnavailable::Allow
        );
        assert!(rules.limits(&alice, FEB).is_empty());
    }

    #[test]
    fn a_team_can_tighten_but_never_loosen_the_org_s_settings() {
        // Arrange: the org is strict and blocks; the team asks for the opposite.
        let alice = alice();
        let org = PolicyVersion {
            enforcement: Some(Enforcement::Strict),
            on_budget_exhausted: Some(BudgetExhausted::Block),
            ..policy(None, JAN)
        };
        let team = PolicyVersion {
            enforcement: Some(Enforcement::Loose),
            on_budget_exhausted: Some(BudgetExhausted::Alert),
            on_store_unavailable: Some(StoreUnavailable::Block),
            on_unknown_model: Some(UnknownModel::Block),
            ..policy(Some(alice.team_id), JAN)
        };
        let rules = rules(Vec::new(), vec![org, team]);

        // Act
        let team_policies = rules.policies(alice.team_id, FEB);
        let org_policies = rules.org_policies(FEB);

        // Assert
        assert_eq!(
            team_policies.enforcement,
            Enforcement::Strict,
            "can't loosen"
        );
        assert_eq!(
            team_policies.on_budget_exhausted,
            BudgetExhausted::Block,
            "can't loosen"
        );
        assert_eq!(team_policies.on_store_unavailable, StoreUnavailable::Block);
        assert_eq!(team_policies.on_unknown_model, UnknownModel::Block);
        assert_eq!(org_policies.on_store_unavailable, StoreUnavailable::Allow);
        assert_eq!(
            org_policies.on_unknown_model,
            UnknownModel::ChargeReservation
        );
    }

    #[test]
    fn a_team_inherits_what_it_leaves_unset() {
        // Arrange: a loose, alerting org; the team only tightens enforcement.
        let alice = alice();
        let org = PolicyVersion {
            enforcement: Some(Enforcement::Loose),
            on_budget_exhausted: Some(BudgetExhausted::Alert),
            ..policy(None, JAN)
        };
        let team = PolicyVersion {
            enforcement: Some(Enforcement::Strict),
            ..policy(Some(alice.team_id), JAN)
        };
        let other_team = PolicyVersion {
            on_unknown_model: Some(UnknownModel::Block),
            ..policy(Some(Uuid::from_u128(0xff)), JAN)
        };
        let rules = rules(Vec::new(), vec![org, team, other_team]);

        // Act
        let policies = rules.policies(alice.team_id, FEB);

        // Assert
        assert_eq!(policies.enforcement, Enforcement::Strict, "the team's");
        assert_eq!(
            policies.on_budget_exhausted,
            BudgetExhausted::Alert,
            "the org's"
        );
        assert_eq!(
            policies.on_unknown_model,
            UnknownModel::ChargeReservation,
            "the default; another team's setting doesn't apply"
        );
    }

    #[test]
    fn the_latest_version_started_by_then_is_in_force() {
        // Arrange
        let alice = alice();
        let version = |enforcement, from| PolicyVersion {
            enforcement: Some(enforcement),
            ..policy(None, from)
        };
        let rules = rules(
            Vec::new(),
            vec![
                version(Enforcement::Strict, FEB),
                version(Enforcement::Loose, JAN),
            ],
        );
        let at = |when| rules.policies(alice.team_id, when).enforcement;

        // Act + Assert
        assert_eq!(at(utc_datetime!(2025-12-31 23:59)), Enforcement::Strict);
        assert_eq!(at(JAN), Enforcement::Loose);
        assert_eq!(at(MAR), Enforcement::Strict);
    }

    #[test]
    fn a_team_version_that_leaves_a_setting_unset_goes_back_to_the_org() {
        // Arrange: a loose org; the team's newer version no longer says strict.
        let alice = alice();
        let rules = rules(
            Vec::new(),
            vec![
                PolicyVersion {
                    enforcement: Some(Enforcement::Loose),
                    ..policy(None, JAN)
                },
                PolicyVersion {
                    enforcement: Some(Enforcement::Strict),
                    ..policy(Some(alice.team_id), JAN)
                },
                policy(Some(alice.team_id), FEB),
            ],
        );

        // Act + Assert
        assert_eq!(
            rules.policies(alice.team_id, JAN).enforcement,
            Enforcement::Strict
        );
        assert_eq!(
            rules.policies(alice.team_id, MAR).enforcement,
            Enforcement::Loose
        );
    }

    #[test]
    fn org_team_and_developer_limits_apply_for_every_period_in_order() {
        // Arrange
        let alice = alice();
        let rules = rules(
            vec![
                budget(
                    Target::Developer(alice.membership_id),
                    Period::Daily,
                    5,
                    JAN,
                ),
                budget(Target::Org, Period::Monthly, 1000, JAN),
                budget(Target::Team(alice.team_id), Period::Weekly, 100, JAN),
                budget(Target::Org, Period::Daily, 50, JAN),
                // Another team's, and another developer's: not Alice's.
                budget(Target::Team(Uuid::from_u128(0xff)), Period::Daily, 1, JAN),
                budget(
                    Target::Developer(Uuid::from_u128(0xee)),
                    Period::Daily,
                    1,
                    JAN,
                ),
            ],
            Vec::new(),
        );

        // Act
        let limits = rules.limits(&alice, FEB);

        // Assert
        let found: Vec<(BudgetScope, Period, i64)> = limits
            .iter()
            .map(|limit| (limit.scope, limit.period, dollars(limit)))
            .collect();
        assert_eq!(
            found,
            [
                (BudgetScope::Org, Period::Daily, 50),
                (BudgetScope::Org, Period::Monthly, 1000),
                (BudgetScope::Team, Period::Weekly, 100),
                (BudgetScope::Developer, Period::Daily, 5),
            ]
        );
    }

    #[test]
    fn the_team_default_applies_unless_the_developer_has_their_own() {
        // Arrange
        let alice = alice();
        let default = budget(
            Target::TeamDefaultDeveloper(alice.team_id),
            Period::Daily,
            20,
            JAN,
        );
        let own = budget(
            Target::Developer(alice.membership_id),
            Period::Daily,
            7,
            FEB,
        );
        let rules = rules(vec![default, own], Vec::new());

        // Act
        let in_january = rules.limits(&alice, JAN);
        let in_february = rules.limits(&alice, FEB);

        // Assert
        assert_eq!(in_january.iter().map(dollars).collect::<Vec<_>>(), [20]);
        assert_eq!(in_february.iter().map(dollars).collect::<Vec<_>>(), [7]);
        assert!(
            in_february
                .iter()
                .all(|limit| limit.scope == BudgetScope::Developer)
        );
    }

    #[test]
    fn a_disabled_version_removes_a_budget_and_hands_back_to_the_default() {
        // Arrange
        let alice = alice();
        let disabled = |target, period| BudgetVersion {
            limit_micros: None,
            enabled: false,
            ..budget(target, period, 0, FEB)
        };
        let rules = rules(
            vec![
                budget(Target::Org, Period::Daily, 50, JAN),
                disabled(Target::Org, Period::Daily),
                budget(
                    Target::TeamDefaultDeveloper(alice.team_id),
                    Period::Daily,
                    20,
                    JAN,
                ),
                budget(
                    Target::Developer(alice.membership_id),
                    Period::Daily,
                    7,
                    JAN,
                ),
                disabled(Target::Developer(alice.membership_id), Period::Daily),
            ],
            Vec::new(),
        );

        // Act
        let limits = rules.limits(&alice, MAR);

        // Assert: no org limit; the developer is back on the team default.
        let found: Vec<(BudgetScope, i64)> = limits
            .iter()
            .map(|limit| (limit.scope, dollars(limit)))
            .collect();
        assert_eq!(found, [(BudgetScope::Developer, 20)]);
    }

    #[test]
    fn a_budget_starting_later_does_not_apply_yet_and_tokens_count_too() {
        // Arrange
        let alice = alice();
        let tokens_only = BudgetVersion {
            limit_micros: None,
            limit_tokens: Some(1_000_000),
            ..budget(Target::Team(alice.team_id), Period::Monthly, 0, JAN)
        };
        let later = budget(Target::Org, Period::Daily, 50, MAR);
        let rules = rules(vec![tokens_only, later], Vec::new());

        // Act
        let limits = rules.limits(&alice, FEB);

        // Assert
        assert_eq!(limits.len(), 1);
        assert_eq!(limits[0].micros, None);
        assert_eq!(limits[0].tokens, Some(1_000_000));
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn a_tool_calls_budget_applies_alone_and_combined_with_other_measures() {
        // Arrange: a tool-call-only org budget and a combined developer budget,
        // plus a disabled team budget that must not apply.
        let alice = alice();
        let org_calls_only = BudgetVersion {
            limit_micros: None,
            limit_tokens: None,
            limit_tool_calls: Some(500),
            ..budget(Target::Org, Period::Daily, 0, JAN)
        };
        let dev_combined = BudgetVersion {
            limit_micros: Some(Micros::new(25_000_000)),
            limit_tokens: Some(100_000),
            limit_tool_calls: Some(40),
            ..budget(
                Target::Developer(alice.membership_id),
                Period::Weekly,
                0,
                JAN,
            )
        };
        let team_default_calls = BudgetVersion {
            limit_micros: None,
            limit_tokens: None,
            limit_tool_calls: Some(100),
            ..budget(
                Target::TeamDefaultDeveloper(alice.team_id),
                Period::Daily,
                0,
                JAN,
            )
        };
        let rules = rules(
            vec![org_calls_only, dev_combined, team_default_calls],
            Vec::new(),
        );

        // Act
        let limits = rules.limits(&alice, FEB);

        // Assert
        assert_eq!(limits.len(), 3);
        assert_eq!(limits[0].scope, BudgetScope::Org);
        assert_eq!(limits[0].period, Period::Daily);
        assert_eq!(limits[0].micros, None);
        assert_eq!(limits[0].tokens, None);
        assert_eq!(limits[0].tool_calls, Some(500));

        assert_eq!(limits[1].scope, BudgetScope::Developer);
        assert_eq!(limits[1].period, Period::Daily);
        assert_eq!(limits[1].tool_calls, Some(100));

        assert_eq!(limits[2].scope, BudgetScope::Developer);
        assert_eq!(limits[2].period, Period::Weekly);
        assert_eq!(limits[2].micros, Some(Micros::new(25_000_000)));
        assert_eq!(limits[2].tokens, Some(100_000));
        assert_eq!(limits[2].tool_calls, Some(40));
    }
}
