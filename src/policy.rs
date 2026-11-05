//! How budgets are enforced, and what the gateway does when it can't check
//! or can't fit a budget (ADR 0004). Set per org, optionally overridden per
//! team, which can only tighten them; an unset value inherits (from the org,
//! then the default). See `budget::rules`.

use serde::Deserialize;

/// The budget store can't be reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoreUnavailable {
    /// Serve from the in-memory mirror and replay later.
    Allow,
    /// Refuse with 503.
    Block,
}

/// A request doesn't fit a budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetExhausted {
    /// Refuse with 403.
    Block,
    /// Let it through and flag it `over_limit`.
    Alert,
}

/// The requested model isn't in the price catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownModel {
    /// Reserve at the catalog's dearest rates.
    ChargeReservation,
    /// Refuse with 403.
    Block,
}

/// How a budget is enforced before a request is sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Enforcement {
    /// Hold the request's estimated cost against every budget before
    /// sending; refuse if any can't fit it. Overshoot stays small.
    #[default]
    Strict,
    /// Refuse only once a budget is used up; count the real cost when the
    /// response ends. Faster, but in-flight requests can overshoot.
    Loose,
}

impl Enforcement {
    /// The setting stored as `value`, the inverse of `as_str`.
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        [Self::Strict, Self::Loose]
            .into_iter()
            .find(|setting| setting.as_str() == value)
    }

    /// The value stored in `policies.enforcement`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Loose => "loose",
        }
    }
}

impl StoreUnavailable {
    /// The setting stored as `value`, the inverse of `as_str`.
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        [Self::Allow, Self::Block]
            .into_iter()
            .find(|setting| setting.as_str() == value)
    }

    /// The value stored in `policies.on_store_unavailable`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Block => "block",
        }
    }
}

impl BudgetExhausted {
    /// The setting stored as `value`, the inverse of `as_str`.
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        [Self::Block, Self::Alert]
            .into_iter()
            .find(|setting| setting.as_str() == value)
    }

    /// The value stored in `policies.on_budget_exhausted`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Alert => "alert",
        }
    }
}

impl UnknownModel {
    /// The setting stored as `value`, the inverse of `as_str`.
    #[must_use]
    pub fn from_stored(value: &str) -> Option<Self> {
        [Self::ChargeReservation, Self::Block]
            .into_iter()
            .find(|setting| setting.as_str() == value)
    }

    /// The value stored in `policies.on_unknown_model`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChargeReservation => "charge_reservation",
            Self::Block => "block",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Deserialize)]
    struct Settings {
        store: StoreUnavailable,
        exhausted: BudgetExhausted,
        unknown: UnknownModel,
        enforcement: Enforcement,
    }

    #[test]
    fn stored_values_match_the_seed_spelling() {
        // Arrange
        let source = r#"
            store = "allow"
            exhausted = "alert"
            unknown = "charge_reservation"
            enforcement = "loose"
        "#;

        // Act
        let parsed: Settings = toml::from_str(source).expect("parse");

        // Assert
        assert_eq!(parsed.store.as_str(), "allow");
        assert_eq!(parsed.exhausted.as_str(), "alert");
        assert_eq!(parsed.unknown.as_str(), "charge_reservation");
        assert_eq!(StoreUnavailable::Block.as_str(), "block");
        assert_eq!(BudgetExhausted::Block.as_str(), "block");
        assert_eq!(UnknownModel::Block.as_str(), "block");
        assert_eq!(parsed.enforcement.as_str(), "loose");
        assert_eq!(Enforcement::default().as_str(), "strict");
        assert_eq!(Enforcement::from_stored("loose"), Some(Enforcement::Loose));
        assert_eq!(
            StoreUnavailable::from_stored("block"),
            Some(StoreUnavailable::Block)
        );
        assert_eq!(
            BudgetExhausted::from_stored("alert"),
            Some(BudgetExhausted::Alert)
        );
        assert_eq!(
            UnknownModel::from_stored("block"),
            Some(UnknownModel::Block)
        );
        assert_eq!(UnknownModel::from_stored("Block"), None);
    }
}
