//! The seed file as written, before any check.

use serde::Deserialize;

use crate::{
    admin::ScopeInput,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnpricedModelInput},
};

// Every renamed name is declared twice, the new spelling and the old one, and
// resolved in `validate` (see `crate::alias`). Both are `Option`s, so which
// spelling a document used is known even when its table or value is empty.

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawSeed {
    #[serde(default)]
    pub(super) orgs: Vec<RawOrg>,
    #[serde(default)]
    pub(super) teams: Vec<RawTeam>,
    pub(super) members: Option<Vec<RawDeveloper>>,
    /// Deprecated spelling of `members`.
    pub(super) developers: Option<Vec<RawDeveloper>>,
    #[serde(default)]
    pub(super) memberships: Vec<RawMembership>,
    #[serde(default)]
    pub(super) keys: Vec<RawKey>,
    #[serde(default)]
    pub(super) budgets: Vec<RawBudget>,
    #[serde(default)]
    pub(super) rate_limits: Vec<RawRateLimit>,
    #[serde(default)]
    pub(super) policies: Vec<RawPolicy>,
    #[serde(default)]
    pub(super) price_overrides: Vec<RawPriceOverride>,
    /// Only so a build without `--features mcp` gives a pointer to the `mcp`
    /// Cargo feature instead of "unknown field". Never read.
    #[cfg(not(feature = "mcp"))]
    pub(super) mcp_grants: Option<toml::Value>,
    #[cfg(feature = "mcp")]
    #[serde(default)]
    pub(super) mcp_grants: Vec<RawMcpGrant>,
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
    pub(super) member: Option<String>,
    /// Deprecated spelling of `member`.
    pub(super) developer: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawKey {
    pub(super) org: String,
    pub(super) team: String,
    pub(super) member: Option<String>,
    /// Deprecated spelling of `member`.
    pub(super) developer: Option<String>,
    pub(super) label: String,
    pub(super) key_sha256: String,
    /// May assert an end user per request (5b slice 3); fixed at issue.
    #[serde(default)]
    pub(super) trusted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawBudget {
    pub(super) org: String,
    pub(super) scope: ScopeInput,
    pub(super) team: Option<String>,
    pub(super) member: Option<String>,
    /// Deprecated spelling of `member`.
    pub(super) developer: Option<String>,
    pub(super) key: Option<String>,
    pub(super) period: Period,
    pub(super) limit_usd: Option<String>,
    pub(super) limit_tokens: Option<u64>,
    pub(super) effective_from: Option<toml::value::Datetime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RawRateLimitScope {
    Team,
    Member,
    /// Deprecated spelling of `member`.
    Developer,
    Key,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawRateLimit {
    pub(super) org: String,
    pub(super) scope: RawRateLimitScope,
    pub(super) team: String,
    pub(super) member: Option<String>,
    /// Deprecated spelling of `member`.
    pub(super) developer: Option<String>,
    pub(super) key: Option<String>,
    pub(super) requests_per_minute: Option<u64>,
    pub(super) tokens_per_minute: Option<u64>,
    pub(super) effective_from: Option<toml::value::Datetime>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawPolicy {
    pub(super) org: String,
    pub(super) team: Option<String>,
    pub(super) on_store_unavailable: Option<StoreUnavailable>,
    pub(super) on_budget_exhausted: Option<BudgetExhausted>,
    pub(super) on_unpriced_model: Option<UnpricedModelInput>,
    /// Deprecated spelling of `on_unpriced_model`.
    pub(super) on_unknown_model: Option<UnpricedModelInput>,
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

#[cfg(feature = "mcp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum McpGrantScope {
    Org,
    Team,
    Member,
    Key,
}

#[cfg(feature = "mcp")]
impl McpGrantScope {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Org => "org",
            Self::Team => "team",
            Self::Member => "member",
            Self::Key => "key",
        }
    }
}

#[cfg(feature = "mcp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum McpGrantKind {
    All,
    Tool,
    Resource,
    Prompt,
}

#[cfg(feature = "mcp")]
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RawMcpGrant {
    pub(super) org: String,
    pub(super) scope: McpGrantScope,
    pub(super) team: Option<String>,
    pub(super) member: Option<String>,
    pub(super) key: Option<String>,
    pub(super) server: String,
    pub(super) kind: McpGrantKind,
    pub(super) name: String,
}
