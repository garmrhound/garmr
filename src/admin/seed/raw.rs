//! The seed file as written, before any check.

use serde::Deserialize;

use crate::{
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSeed {
    #[serde(default)]
    pub(super) orgs: Vec<RawOrg>,
    #[serde(default)]
    pub(super) teams: Vec<RawTeam>,
    #[serde(default)]
    pub(super) developers: Vec<RawDeveloper>,
    #[serde(default)]
    pub(super) memberships: Vec<RawMembership>,
    #[serde(default)]
    pub(super) keys: Vec<RawKey>,
    #[serde(default)]
    pub(super) budgets: Vec<RawBudget>,
    #[serde(default)]
    pub(super) policies: Vec<RawPolicy>,
    #[serde(default)]
    pub(super) price_overrides: Vec<RawPriceOverride>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawOrg {
    pub(super) slug: String,
    pub(super) name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawTeam {
    pub(super) org: String,
    pub(super) slug: String,
    pub(super) name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawDeveloper {
    pub(super) org: String,
    pub(super) slug: String,
    pub(super) display_name: String,
    pub(super) email: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawMembership {
    pub(super) org: String,
    pub(super) team: String,
    pub(super) developer: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawKey {
    pub(super) org: String,
    pub(super) team: String,
    pub(super) developer: String,
    pub(super) label: String,
    pub(super) key_sha256: String,
}

#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Scope {
    Org,
    Team,
    TeamDefaultDeveloper,
    Developer,
}

impl Scope {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Org => "org",
            Self::Team => "team",
            Self::TeamDefaultDeveloper => "team_default_developer",
            Self::Developer => "developer",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawBudget {
    pub(super) org: String,
    pub(super) scope: Scope,
    pub(super) team: Option<String>,
    pub(super) developer: Option<String>,
    pub(super) period: Period,
    pub(super) limit_usd: Option<String>,
    pub(super) limit_tokens: Option<u64>,
    pub(super) effective_from: Option<toml::value::Datetime>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPolicy {
    pub(super) org: String,
    pub(super) team: Option<String>,
    pub(super) on_store_unavailable: Option<StoreUnavailable>,
    pub(super) on_budget_exhausted: Option<BudgetExhausted>,
    pub(super) on_unknown_model: Option<UnknownModel>,
    pub(super) enforcement: Option<Enforcement>,
    pub(super) effective_from: Option<toml::value::Datetime>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPriceOverride {
    pub(super) org: String,
    /// Defaults to `anthropic`, the only provider so far.
    pub(super) provider: Option<String>,
    pub(super) model: Option<String>,
    #[serde(default)]
    pub(super) discount_ppm: i64,
    pub(super) rates_usd_per_mtok: Option<RawRates>,
    pub(super) effective_from: Option<toml::value::Datetime>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawRates {
    pub(super) input: String,
    pub(super) output: String,
    pub(super) cache_write_5m: String,
    pub(super) cache_write_1h: String,
    pub(super) cache_read: String,
}
