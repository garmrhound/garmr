//! Loads each org's budgets, policies and price overrides into the control
//! snapshot, as `budget::rules::OrgRules`.

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex, PoisonError},
};

use sqlx::PgConnection;
use time::{OffsetDateTime, UtcDateTime};
use uuid::Uuid;

use crate::{
    budget::rules::{
        BudgetVersion, OrgRules, PolicyVersion, RateLimitTarget, RateLimitVersion, Target,
    },
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
    pricing::{Catalogs, PriceBooks, PriceOverride, Rates},
};

/// Every version of every budget of a live org. Old versions are few, and
/// the one in force is picked per request.
const BUDGETS: &str = "
    SELECT b.org_id, b.scope, b.team_id, b.membership_id, b.key_id, b.end_user_id, b.period,
           b.limit_micros, b.limit_tokens, b.enabled, b.effective_from
    FROM budgets b JOIN orgs o ON o.id = b.org_id
    WHERE o.archived_at IS NULL";

const POLICIES: &str = "
    SELECT p.org_id, p.team_id, p.on_store_unavailable, p.on_budget_exhausted,
           p.on_unknown_model, p.enforcement, p.effective_from
    FROM policies p JOIN orgs o ON o.id = p.org_id
    WHERE o.archived_at IS NULL";

const RATE_LIMITS: &str = "
    SELECT r.org_id, r.scope, r.team_id, r.membership_id, r.key_id,
           r.requests_per_minute, r.tokens_per_minute, r.enabled, r.effective_from
    FROM rate_limits r JOIN orgs o ON o.id = r.org_id
    WHERE o.archived_at IS NULL";

/// Every live org gets an entry, even with no rows: admission refuses a key
/// whose org has none, rather than guess.
const ORGS: &str = "SELECT id FROM orgs WHERE archived_at IS NULL";

/// Every provider's overrides; each goes in its own provider's `PriceBook`.
const OVERRIDES: &str = "
    SELECT p.org_id, p.provider, p.version, p.model, p.effective_from, p.input_micros,
           p.output_micros, p.cache_write_5m_micros, p.cache_write_1h_micros,
           p.cache_read_micros, p.discount_ppm
    FROM price_overrides p JOIN orgs o ON o.id = p.org_id
    WHERE o.archived_at IS NULL";

#[derive(sqlx::FromRow)]
struct BudgetRow {
    org_id: Uuid,
    scope: String,
    team_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    end_user_id: Option<Uuid>,
    period: String,
    limit_micros: Option<i64>,
    limit_tokens: Option<i64>,
    enabled: bool,
    effective_from: OffsetDateTime,
}

#[derive(sqlx::FromRow)]
struct PolicyRow {
    org_id: Uuid,
    team_id: Option<Uuid>,
    on_store_unavailable: Option<String>,
    on_budget_exhausted: Option<String>,
    on_unknown_model: Option<String>,
    enforcement: Option<String>,
    effective_from: OffsetDateTime,
}

#[derive(sqlx::FromRow)]
struct RateLimitRow {
    org_id: Uuid,
    scope: String,
    team_id: Uuid,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    requests_per_minute: Option<i64>,
    tokens_per_minute: Option<i64>,
    enabled: bool,
    effective_from: OffsetDateTime,
}

impl TryFrom<RateLimitRow> for RateLimitVersion {
    type Error = sqlx::Error;

    fn try_from(row: RateLimitRow) -> Result<Self, Self::Error> {
        let target = match (row.scope.as_str(), row.membership_id, row.key_id) {
            ("team", None, None) => RateLimitTarget::Team(row.team_id),
            ("developer", Some(membership), None) => RateLimitTarget::Developer(membership),
            ("key", Some(_), Some(key)) => RateLimitTarget::Key(key),
            _ => return Err(undecodable("a rate limit's scope doesn't match its target")),
        };
        let requests_per_minute = row
            .requests_per_minute
            .map(u64::try_from)
            .transpose()
            .map_err(|_| undecodable("a negative requests_per_minute"))?;
        let tokens_per_minute = row
            .tokens_per_minute
            .map(u64::try_from)
            .transpose()
            .map_err(|_| undecodable("a negative tokens_per_minute"))?;
        Ok(Self {
            target,
            requests_per_minute,
            tokens_per_minute,
            enabled: row.enabled,
            effective_from: utc(row.effective_from),
        })
    }
}

#[derive(sqlx::FromRow)]
struct OverrideRow {
    org_id: Uuid,
    provider: String,
    version: i64,
    model: Option<String>,
    effective_from: OffsetDateTime,
    input_micros: Option<i64>,
    output_micros: Option<i64>,
    cache_write_5m_micros: Option<i64>,
    cache_write_1h_micros: Option<i64>,
    cache_read_micros: Option<i64>,
    discount_ppm: i32,
}

/// A row the schema should have refused: the reload fails, and the gateway
/// keeps its last snapshot.
fn undecodable(what: &'static str) -> sqlx::Error {
    sqlx::Error::Decode(what.into())
}

/// A stored setting, decoded; `None` stays `None`.
fn setting<T>(
    value: Option<String>,
    parse: fn(&str) -> Option<T>,
    what: &'static str,
) -> Result<Option<T>, sqlx::Error> {
    value
        .map(|value| parse(&value).ok_or_else(|| undecodable(what)))
        .transpose()
}

impl TryFrom<BudgetRow> for BudgetVersion {
    type Error = sqlx::Error;

    fn try_from(row: BudgetRow) -> Result<Self, Self::Error> {
        let target = match (
            row.scope.as_str(),
            row.team_id,
            row.membership_id,
            row.key_id,
            row.end_user_id,
        ) {
            ("org", None, None, None, None) => Target::Org,
            ("team", Some(team), None, None, None) => Target::Team(team),
            ("team_default_developer", Some(team), None, None, None) => {
                Target::TeamDefaultDeveloper(team)
            }
            ("developer", Some(_), Some(membership), None, None) => Target::Developer(membership),
            ("key", Some(_), Some(_), Some(key), None) => Target::Key(key),
            ("end_user_plan", None, None, None, None) => Target::EndUserPlan,
            ("end_user", None, None, None, Some(end_user)) => Target::EndUser(end_user),
            _ => return Err(undecodable("a budget's scope doesn't match its target")),
        };
        let tokens = row
            .limit_tokens
            .map(u64::try_from)
            .transpose()
            .map_err(|_| undecodable("a negative token limit"))?;
        Ok(Self {
            target,
            period: Period::from_stored(&row.period)
                .ok_or_else(|| undecodable("an unknown budget period"))?,
            limit_micros: row.limit_micros.map(Micros::new),
            limit_tokens: tokens,
            enabled: row.enabled,
            effective_from: utc(row.effective_from),
        })
    }
}

impl TryFrom<PolicyRow> for PolicyVersion {
    type Error = sqlx::Error;

    fn try_from(row: PolicyRow) -> Result<Self, Self::Error> {
        Ok(Self {
            team_id: row.team_id,
            on_store_unavailable: setting(
                row.on_store_unavailable,
                StoreUnavailable::from_stored,
                "an unknown on_store_unavailable",
            )?,
            on_budget_exhausted: setting(
                row.on_budget_exhausted,
                BudgetExhausted::from_stored,
                "an unknown on_budget_exhausted",
            )?,
            on_unknown_model: setting(
                row.on_unknown_model,
                UnknownModel::from_stored,
                "an unknown on_unknown_model",
            )?,
            enforcement: setting(
                row.enforcement,
                Enforcement::from_stored,
                "an unknown enforcement",
            )?,
            effective_from: utc(row.effective_from),
        })
    }
}

impl TryFrom<OverrideRow> for PriceOverride {
    type Error = sqlx::Error;

    fn try_from(row: OverrideRow) -> Result<Self, Self::Error> {
        let rates = match (
            row.input_micros,
            row.output_micros,
            row.cache_write_5m_micros,
            row.cache_write_1h_micros,
            row.cache_read_micros,
        ) {
            (Some(input), Some(output), Some(write_5m), Some(write_1h), Some(read)) => {
                Some(Rates {
                    input: Micros::new(input),
                    output: Micros::new(output),
                    cache_write_5m: Micros::new(write_5m),
                    cache_write_1h: Micros::new(write_1h),
                    cache_read: Micros::new(read),
                })
            }
            (None, None, None, None, None) => None,
            _ => return Err(undecodable("an override with only some rates")),
        };
        Self::new(
            row.version,
            row.model,
            utc(row.effective_from),
            rates,
            i64::from(row.discount_ppm),
        )
        .map_err(|_| undecodable("an override with unsound prices"))
    }
}

/// An ignored override: (org, provider, override version).
type IgnoredOverride = (Uuid, String, i64);

/// Overrides already warned about, so a reload doesn't warn again. Bounded
/// by the rows in `price_overrides`.
static WARNED_OVERRIDES: LazyLock<Mutex<HashSet<IgnoredOverride>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Warns, once per process, about each of `org`'s rate overrides that an
/// OpenAI Chat book leaves out.
fn warn_ignored_overrides(org: Uuid, ignored: Vec<(String, i64)>) {
    if ignored.is_empty() {
        return;
    }
    let mut warned = WARNED_OVERRIDES
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    for (provider, version) in first_seen(&mut warned, org, ignored) {
        tracing::warn!(
            org = %org,
            provider,
            override_version = version,
            "price override ignored, its discount included: overrides on an OpenAI Chat \
             provider support discount_ppm only; replace it with a discount-only override"
        );
    }
}

/// The entries of `ignored` not in `seen` yet, now added to it.
fn first_seen(
    seen: &mut HashSet<IgnoredOverride>,
    org: Uuid,
    ignored: Vec<(String, i64)>,
) -> Vec<(String, i64)> {
    ignored
        .into_iter()
        .filter(|(provider, version)| seen.insert((org, provider.clone(), *version)))
        .collect()
}

/// Stored times are UTC instants.
fn utc(at: OffsetDateTime) -> UtcDateTime {
    at.to_utc()
}

/// Each live org's rules; an org with no rows gets catalog prices, no
/// budgets and the default policies. Each org gets a price book for every
/// provider in `catalogs`, with that provider's overrides.
pub(super) async fn load(
    conn: &mut PgConnection,
    catalogs: &Catalogs,
) -> Result<HashMap<Uuid, Arc<OrgRules>>, sqlx::Error> {
    let budgets: Vec<BudgetRow> = sqlx::query_as(BUDGETS).fetch_all(&mut *conn).await?;
    let policies: Vec<PolicyRow> = sqlx::query_as(POLICIES).fetch_all(&mut *conn).await?;
    let rate_limits: Vec<RateLimitRow> = sqlx::query_as(RATE_LIMITS).fetch_all(&mut *conn).await?;
    let overrides: Vec<OverrideRow> = sqlx::query_as(OVERRIDES).fetch_all(&mut *conn).await?;

    let orgs: Vec<Uuid> = sqlx::query_scalar(ORGS).fetch_all(&mut *conn).await?;
    let mut parts: HashMap<Uuid, Parts> = orgs
        .into_iter()
        .map(|org| (org, Parts::default()))
        .collect();
    for row in budgets {
        let org = row.org_id;
        parts.entry(org).or_default().budgets.push(row.try_into()?);
    }
    for row in policies {
        let org = row.org_id;
        parts.entry(org).or_default().policies.push(row.try_into()?);
    }
    for row in rate_limits {
        let org = row.org_id;
        parts
            .entry(org)
            .or_default()
            .rate_limits
            .push(row.try_into()?);
    }
    for row in overrides {
        let org = row.org_id;
        let provider = row.provider.clone();
        parts
            .entry(org)
            .or_default()
            .overrides
            .entry(provider)
            .or_default()
            .push(row.try_into()?);
    }
    Ok(parts
        .into_iter()
        .map(|(org, parts)| {
            let rules = OrgRules {
                budgets: parts.budgets,
                policies: parts.policies,
                rate_limits: parts.rate_limits,
                prices: {
                    warn_ignored_overrides(
                        org,
                        PriceBooks::ignored_rate_overrides(catalogs, &parts.overrides),
                    );
                    PriceBooks::build(catalogs, parts.overrides)
                },
            };
            (org, Arc::new(rules))
        })
        .collect())
}

/// One org's rows, gathered before its `OrgRules` is built.
#[derive(Default)]
struct Parts {
    budgets: Vec<BudgetVersion>,
    policies: Vec<PolicyVersion>,
    rate_limits: Vec<RateLimitVersion>,
    /// By provider slug.
    overrides: HashMap<String, Vec<PriceOverride>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ignored_override_is_reported_once_per_org_and_version() {
        // Arrange
        let mut seen = HashSet::new();
        let org = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        let ignored = || vec![("openai".to_owned(), 3), ("openai".to_owned(), 4)];

        // Act
        let first = first_seen(&mut seen, org, ignored());
        let reload = first_seen(&mut seen, org, ignored());
        let other_org = first_seen(&mut seen, other, vec![("openai".to_owned(), 3)]);

        // Assert
        assert_eq!(first, ignored());
        assert!(reload.is_empty());
        assert_eq!(other_org, [("openai".to_owned(), 3)]);
    }
}
