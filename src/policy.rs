//! How budgets are enforced, and what the gateway does when it can't check
//! or can't fit a budget (ADR 0004). Set per org, optionally overridden per
//! team, which can only tighten them; an unset value inherits (from the org,
//! then the default). See `budget::rules`.

use serde::Deserialize;

use crate::alias::{HOLD_ESTIMATE, Rename, Spellings};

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

/// The requested model isn't in the price catalog. Read from the schema's
/// values ([`Self::from_stored`]) and from users through
/// [`UnpricedModelInput`], never directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownModel {
    /// Reserve at the catalog's dearest rates. Users know it as
    /// `hold_estimate`; the schema stores `charge_reservation`.
    ChargeReservation,
    /// Refuse with 403.
    Block,
}

/// What a seed file or an admin request may write for the unpriced-model
/// policy: the public names, and `charge_reservation`, read until Garmr 1.0.
/// The setting itself is [`UnknownModel`], which keeps the schema's names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnpricedModelInput {
    HoldEstimate,
    Block,
    /// Deprecated spelling of `HoldEstimate`.
    ChargeReservation,
}

impl UnpricedModelInput {
    /// The setting this input stands for, and the rename if it was spelled
    /// the old way.
    #[must_use]
    pub fn resolve(self) -> (UnknownModel, Option<Rename>) {
        match self {
            Self::HoldEstimate => (UnknownModel::ChargeReservation, None),
            Self::Block => (UnknownModel::Block, None),
            Self::ChargeReservation => (UnknownModel::ChargeReservation, Some(HOLD_ESTIMATE)),
        }
    }

    /// The setting this input stands for, noting in `spellings` which
    /// spelling of its rename was used (see [`Self::spelling`]).
    #[must_use]
    pub fn resolve_noting(self, spellings: &mut Spellings) -> UnknownModel {
        if let Some((rename, old)) = self.spelling() {
            spellings.saw(rename, old);
        }
        self.resolve().0
    }

    /// Which rename this value belongs to and whether it is the old
    /// spelling, for [`crate::alias::Spellings::saw`]: the new spelling
    /// counts too, so a document using both is caught. `None` for `block`,
    /// which was never renamed.
    #[must_use]
    pub fn spelling(self) -> Option<(Rename, bool)> {
        match self {
            Self::HoldEstimate => Some((HOLD_ESTIMATE, false)),
            Self::Block => None,
            Self::ChargeReservation => Some((HOLD_ESTIMATE, true)),
        }
    }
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

    /// The value stored in `policies.on_unknown_model`: the schema's name,
    /// not the one users see (see [`Self::label`]).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChargeReservation => "charge_reservation",
            Self::Block => "block",
        }
    }

    /// The name shown in output: `on_unpriced_model` takes `hold_estimate`
    /// or `block`.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ChargeReservation => "hold_estimate",
            Self::Block => "block",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::alias::HOLD_ESTIMATE;

    #[derive(Deserialize)]
    struct Settings {
        store: StoreUnavailable,
        exhausted: BudgetExhausted,
        enforcement: Enforcement,
    }

    #[derive(Deserialize)]
    struct Input {
        unpriced: UnpricedModelInput,
    }

    fn input(value: &str) -> UnpricedModelInput {
        let parsed: Input = toml::from_str(&format!("unpriced = \"{value}\"")).expect("parse");
        parsed.unpriced
    }

    #[test]
    fn the_settings_parse_in_the_seed_spelling() {
        // Arrange
        let source = r#"
            store = "allow"
            exhausted = "alert"
            enforcement = "loose"
        "#;

        // Act
        let parsed: Settings = toml::from_str(source).expect("parse");

        // Assert
        assert_eq!(parsed.store, StoreUnavailable::Allow);
        assert_eq!(parsed.exhausted, BudgetExhausted::Alert);
        assert_eq!(parsed.enforcement, Enforcement::Loose);
    }

    #[test]
    fn the_input_type_reads_the_new_spelling_the_old_one_and_block() {
        // Act
        let resolved = ["hold_estimate", "charge_reservation", "block"]
            .map(input)
            .map(UnpricedModelInput::resolve);

        // Assert: the old spelling is the same setting, flagged.
        assert_eq!(
            resolved,
            [
                (UnknownModel::ChargeReservation, None),
                (UnknownModel::ChargeReservation, Some(HOLD_ESTIMATE)),
                (UnknownModel::Block, None),
            ]
        );
    }

    #[test]
    fn the_input_type_says_which_spelling_of_the_rename_it_is() {
        // Act
        let spellings = ["hold_estimate", "charge_reservation", "block"]
            .map(input)
            .map(UnpricedModelInput::spelling);

        // Assert: `block` was never renamed.
        assert_eq!(
            spellings,
            [
                Some((HOLD_ESTIMATE, false)),
                Some((HOLD_ESTIMATE, true)),
                None
            ]
        );
    }

    #[test]
    fn resolving_both_spellings_of_the_value_is_refused() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        let settings = ["block", "hold_estimate", "charge_reservation"]
            .map(input)
            .map(|setting| setting.resolve_noting(&mut spellings));
        let error = spellings.finish();

        // Assert: both spellings of one value in one document are refused.
        assert_eq!(
            settings,
            [
                UnknownModel::Block,
                UnknownModel::ChargeReservation,
                UnknownModel::ChargeReservation
            ]
        );
        assert_eq!(error.unwrap_err(), HOLD_ESTIMATE);
    }

    #[test]
    fn resolving_the_old_value_alone_gives_one_notice() {
        // Arrange
        let mut spellings = Spellings::default();

        // Act
        let setting = input("charge_reservation").resolve_noting(&mut spellings);
        let notices = spellings.finish().expect("one spelling");

        // Assert
        assert_eq!(setting, UnknownModel::ChargeReservation);
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].rename(), HOLD_ESTIMATE);
    }

    #[test]
    fn an_unknown_value_is_refused_by_the_input_type() {
        // Act
        let parsed = toml::from_str::<Input>("unpriced = \"charge\"");

        // Assert
        assert!(parsed.is_err());
    }

    #[test]
    fn stored_values_keep_the_schema_spelling() {
        // Assert: `charge_reservation` is the CHECK value in the schema.
        assert_eq!(
            UnknownModel::ChargeReservation.as_str(),
            "charge_reservation"
        );
        assert_eq!(UnknownModel::Block.as_str(), "block");
        assert_eq!(
            UnknownModel::from_stored("charge_reservation"),
            Some(UnknownModel::ChargeReservation)
        );
        assert_eq!(
            UnknownModel::from_stored("block"),
            Some(UnknownModel::Block)
        );
        assert_eq!(UnknownModel::from_stored("Block"), None);
    }

    #[test]
    fn labels_use_the_public_names() {
        // Assert
        assert_eq!(UnknownModel::ChargeReservation.label(), "hold_estimate");
        assert_eq!(UnknownModel::Block.label(), "block");
    }

    #[test]
    fn the_new_name_is_not_a_stored_value() {
        // Assert: stored rows read back only by the schema's spelling.
        assert_eq!(UnknownModel::from_stored("hold_estimate"), None);
    }

    #[test]
    fn the_other_settings_round_trip_through_their_stored_spelling() {
        // Assert
        assert_eq!(StoreUnavailable::Allow.as_str(), "allow");
        assert_eq!(StoreUnavailable::Block.as_str(), "block");
        assert_eq!(BudgetExhausted::Alert.as_str(), "alert");
        assert_eq!(BudgetExhausted::Block.as_str(), "block");
        assert_eq!(Enforcement::Loose.as_str(), "loose");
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
    }
}
