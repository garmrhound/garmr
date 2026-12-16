//! Budgets, policies and price overrides. Each change inserts a new version;
//! its audit row's `before` is the latest-starting existing version for the
//! same target, if any.
//!
//! Version writes lock their org row (`FOR NO KEY UPDATE`), so they run one
//! at a time per org: `before` is exact and override version numbers never
//! race. A version without an explicit start begins at `clock_timestamp()`,
//! the moment it is written, not when its transaction began, so a write that
//! waited for the lock is never shadowed by one that started later.

use sqlx::{Acquire, PgConnection};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    AdminError, ChangeContext, EntityKind,
    audit::{self, Change},
    directory::{require_active_membership, require_active_team},
    model::{
        Budget, Policy, PriceOverrideVersion, budget_columns, policy_columns,
        price_override_columns,
    },
};
use crate::{
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, Enforcement, StoreUnavailable, UnknownModel},
    pricing::{PriceOverride, Rates},
};

/// Largest dollar limit: $1 billion. Matches the schema's cap, so a counter
/// plus a reservation stays far from overflow.
pub const MAX_LIMIT_MICROS: Micros = Micros::new(1_000_000_000_000_000);
/// Largest token limit: 10^15.
pub const MAX_LIMIT_TOKENS: u64 = 1_000_000_000_000_000;

/// What a budget limits: dollars, tokens or both. Zero is allowed: it
/// blocks all spending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetLimit {
    micros: Option<i64>,
    tokens: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LimitError {
    #[error("a budget needs a dollar limit, a token limit or both")]
    NoMeasure,
    #[error("a dollar limit must be from $0 to $1,000,000,000")]
    Dollars,
    #[error("a token limit must be at most 10^15")]
    Tokens,
}

impl BudgetLimit {
    /// # Errors
    /// No measure, or a limit outside its range.
    pub fn new(micros: Option<Micros>, tokens: Option<u64>) -> Result<Self, LimitError> {
        if micros.is_none() && tokens.is_none() {
            return Err(LimitError::NoMeasure);
        }
        if micros.is_some_and(|limit| limit < Micros::ZERO || limit > MAX_LIMIT_MICROS) {
            return Err(LimitError::Dollars);
        }
        let tokens = tokens
            .map(|limit| {
                if limit > MAX_LIMIT_TOKENS {
                    return Err(LimitError::Tokens);
                }
                i64::try_from(limit).map_err(|_| LimitError::Tokens)
            })
            .transpose()?;
        Ok(Self {
            micros: micros.map(Micros::get),
            tokens,
        })
    }

    /// The dollar limit, if any.
    #[must_use]
    pub fn limit_micros(self) -> Option<Micros> {
        self.micros.map(Micros::new)
    }

    /// The token limit, if any.
    #[must_use]
    pub fn limit_tokens(self) -> Option<u64> {
        self.tokens.and_then(|tokens| u64::try_from(tokens).ok())
    }
}

/// Whom a budget applies to. The org is given separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BudgetTarget {
    /// The whole org.
    Org,
    /// A team's total.
    Team(Uuid),
    /// Each developer in the team who has no budget of their own.
    TeamDefaultDeveloper(Uuid),
    /// One developer in one team: a membership.
    Developer(Uuid),
    /// One gateway key (milestone 5b slice 2).
    Key(Uuid),
    /// Org-level plan template for first-sight end-user budgets (5b slice 3).
    EndUserPlan,
    /// One asserted end user (milestone 5b slice 3).
    EndUser(Uuid),
}

#[derive(Debug, Clone, Copy)]
pub struct NewBudget {
    pub org_id: Uuid,
    pub target: BudgetTarget,
    pub period: Period,
    pub limit: BudgetLimit,
    /// `None`: from the moment it is written.
    pub effective_from: Option<OffsetDateTime>,
}

/// A checked target, as stored.
#[derive(Clone, Copy)]
enum Resolved {
    Org,
    Team {
        scope: &'static str,
        team_id: Uuid,
    },
    Developer {
        team_id: Uuid,
        membership_id: Uuid,
    },
    Key {
        team_id: Uuid,
        membership_id: Uuid,
        key_id: Uuid,
    },
    EndUserPlan,
    EndUser {
        end_user_id: Uuid,
    },
}

impl Resolved {
    fn scope(self) -> &'static str {
        match self {
            Self::Org => "org",
            Self::Team { scope, .. } => scope,
            Self::Developer { .. } => "developer",
            Self::Key { .. } => "key",
            Self::EndUserPlan => "end_user_plan",
            Self::EndUser { .. } => "end_user",
        }
    }

    fn team_id(self) -> Option<Uuid> {
        match self {
            Self::Org | Self::EndUserPlan | Self::EndUser { .. } => None,
            Self::Team { team_id, .. }
            | Self::Developer { team_id, .. }
            | Self::Key { team_id, .. } => Some(team_id),
        }
    }

    fn membership_id(self) -> Option<Uuid> {
        match self {
            Self::Developer { membership_id, .. } | Self::Key { membership_id, .. } => {
                Some(membership_id)
            }
            Self::Org | Self::Team { .. } | Self::EndUserPlan | Self::EndUser { .. } => None,
        }
    }

    fn key_id(self) -> Option<Uuid> {
        match self {
            Self::Key { key_id, .. } => Some(key_id),
            Self::Org
            | Self::Team { .. }
            | Self::Developer { .. }
            | Self::EndUserPlan
            | Self::EndUser { .. } => None,
        }
    }

    fn end_user_id(self) -> Option<Uuid> {
        match self {
            Self::EndUser { end_user_id } => Some(end_user_id),
            Self::Org
            | Self::Team { .. }
            | Self::Developer { .. }
            | Self::Key { .. }
            | Self::EndUserPlan => None,
        }
    }
}

/// Locks the org for a version write and fails unless it is active.
async fn lock_org_for_versions(conn: &mut PgConnection, org_id: Uuid) -> Result<(), AdminError> {
    let active: Option<bool> =
        sqlx::query_scalar("SELECT archived_at IS NULL FROM orgs WHERE id = $1 FOR NO KEY UPDATE")
            .bind(org_id)
            .fetch_optional(conn)
            .await?;
    match active {
        None => Err(AdminError::NotFound(EntityKind::Org)),
        Some(false) => Err(AdminError::Inactive(EntityKind::Org)),
        Some(true) => Ok(()),
    }
}

/// Locks the org and checks that the target is active and belongs to it.
async fn resolve(
    conn: &mut PgConnection,
    org_id: Uuid,
    target: BudgetTarget,
) -> Result<Resolved, AdminError> {
    lock_org_for_versions(conn, org_id).await?;
    match target {
        BudgetTarget::Org => Ok(Resolved::Org),
        BudgetTarget::Team(team_id) => {
            require_active_team(conn, org_id, team_id).await?;
            Ok(Resolved::Team {
                scope: "team",
                team_id,
            })
        }
        BudgetTarget::TeamDefaultDeveloper(team_id) => {
            require_active_team(conn, org_id, team_id).await?;
            Ok(Resolved::Team {
                scope: "team_default_developer",
                team_id,
            })
        }
        BudgetTarget::Developer(membership_id) => {
            let (membership_org, team_id) = require_active_membership(conn, membership_id).await?;
            if membership_org != org_id {
                return Err(AdminError::NotFound(EntityKind::Membership));
            }
            Ok(Resolved::Developer {
                team_id,
                membership_id,
            })
        }
        BudgetTarget::Key(key_id) => {
            let row: Option<(Uuid, Uuid, Uuid, bool)> = sqlx::query_as(
                "SELECT m.org_id, m.team_id, k.membership_id,
                        k.status = 'active' AND m.removed_at IS NULL
                        AND t.archived_at IS NULL AND d.archived_at IS NULL
                        AND o.archived_at IS NULL
                 FROM keys k
                 JOIN memberships m ON m.id = k.membership_id
                 JOIN teams t ON t.id = m.team_id
                 JOIN developers d ON d.id = m.developer_id
                 JOIN orgs o ON o.id = m.org_id
                 WHERE k.id = $1
                 FOR SHARE OF k, m, t, d, o",
            )
            .bind(key_id)
            .fetch_optional(conn)
            .await?;
            match row {
                None => Err(AdminError::NotFound(EntityKind::Key)),
                Some((key_org, _, _, _)) if key_org != org_id => {
                    Err(AdminError::NotFound(EntityKind::Key))
                }
                Some((_, _, _, false)) => Err(AdminError::Inactive(EntityKind::Key)),
                Some((_, team_id, membership_id, true)) => Ok(Resolved::Key {
                    team_id,
                    membership_id,
                    key_id,
                }),
            }
        }
        BudgetTarget::EndUserPlan => Ok(Resolved::EndUserPlan),
        BudgetTarget::EndUser(end_user_id) => {
            let exists: Option<i32> =
                sqlx::query_scalar("SELECT 1 FROM end_users WHERE org_id = $1 AND id = $2")
                    .bind(org_id)
                    .bind(end_user_id)
                    .fetch_optional(conn)
                    .await?;
            if exists.is_none() {
                return Err(AdminError::NotFound(EntityKind::Budget));
            }
            Ok(Resolved::EndUser { end_user_id })
        }
    }
}

/// Adds a budget version. Spend is kept per subject and period, never per
/// version, so a new limit never resets what was spent.
///
/// # Errors
/// [`AdminError::NotFound`] or [`AdminError::Inactive`] for the org or
/// target; [`AdminError::Conflict`] if a version already starts then.
pub async fn create_budget(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    new: NewBudget,
) -> Result<Budget, AdminError> {
    let mut tx = conn.begin().await?;
    let target = resolve(&mut tx, new.org_id, new.target).await?;
    let before = latest_budget(&mut tx, new.org_id, target, new.period).await?;
    let version = Version {
        org_id: new.org_id,
        target,
        period: new.period,
        limit: Some(new.limit),
        effective_from: new.effective_from,
    };
    let after = insert_budget(&mut tx, ctx, version).await?;
    let change = Change::updated(
        "budget.create",
        EntityKind::Budget,
        after.id,
        before.as_ref(),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// Adds a disabled version, so the target has no limit for `period` from
/// `effective_from` (`None`: from the moment it is written).
///
/// # Errors
/// [`AdminError::NotFound`] with [`EntityKind::Budget`] if the target has no
/// budget for `period`; otherwise as [`create_budget`].
pub async fn disable_budget(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    org_id: Uuid,
    target: BudgetTarget,
    period: Period,
    effective_from: Option<OffsetDateTime>,
) -> Result<Budget, AdminError> {
    let mut tx = conn.begin().await?;
    let target = resolve(&mut tx, org_id, target).await?;
    let before = latest_budget(&mut tx, org_id, target, period)
        .await?
        .ok_or(AdminError::NotFound(EntityKind::Budget))?;
    let version = Version {
        org_id,
        target,
        period,
        limit: None,
        effective_from,
    };
    let after = insert_budget(&mut tx, ctx, version).await?;
    let change = Change::updated(
        "budget.disable",
        EntityKind::Budget,
        after.id,
        Some(&before),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// The latest-starting version for a target. One query per target shape,
/// with `IS NULL` / `=` rather than `IS NOT DISTINCT FROM`, so the unique
/// index `budgets_one_version_per_start` answers it.
async fn latest_budget(
    conn: &mut PgConnection,
    org_id: Uuid,
    target: Resolved,
    period: Period,
) -> Result<Option<Budget>, AdminError> {
    const ORG: &str = concat!(
        "SELECT ",
        budget_columns!(),
        " FROM budgets WHERE org_id = $1 AND scope = $2 AND period = $3
            AND team_id IS NULL AND membership_id IS NULL AND key_id IS NULL AND end_user_id IS NULL
          ORDER BY effective_from DESC LIMIT 1"
    );
    const TEAM: &str = concat!(
        "SELECT ",
        budget_columns!(),
        " FROM budgets WHERE org_id = $1 AND scope = $2 AND period = $3
            AND team_id = $4 AND membership_id IS NULL AND key_id IS NULL AND end_user_id IS NULL
          ORDER BY effective_from DESC LIMIT 1"
    );
    const DEVELOPER: &str = concat!(
        "SELECT ",
        budget_columns!(),
        " FROM budgets WHERE org_id = $1 AND scope = $2 AND period = $3
            AND team_id = $4 AND membership_id = $5 AND key_id IS NULL AND end_user_id IS NULL
          ORDER BY effective_from DESC LIMIT 1"
    );
    const KEY: &str = concat!(
        "SELECT ",
        budget_columns!(),
        " FROM budgets WHERE org_id = $1 AND scope = $2 AND period = $3
            AND team_id = $4 AND membership_id = $5 AND key_id = $6 AND end_user_id IS NULL
          ORDER BY effective_from DESC LIMIT 1"
    );
    const END_USER: &str = concat!(
        "SELECT ",
        budget_columns!(),
        " FROM budgets WHERE org_id = $1 AND scope = $2 AND period = $3
            AND team_id IS NULL AND membership_id IS NULL AND key_id IS NULL AND end_user_id = $4
          ORDER BY effective_from DESC LIMIT 1"
    );
    let base = |sql: &'static str| {
        sqlx::query_as::<_, Budget>(sql)
            .bind(org_id)
            .bind(target.scope())
            .bind(period.as_str())
    };
    let query = match target {
        Resolved::Org | Resolved::EndUserPlan => base(ORG),
        Resolved::Team { team_id, .. } => base(TEAM).bind(team_id),
        Resolved::Developer {
            team_id,
            membership_id,
        } => base(DEVELOPER).bind(team_id).bind(membership_id),
        Resolved::Key {
            team_id,
            membership_id,
            key_id,
        } => base(KEY).bind(team_id).bind(membership_id).bind(key_id),
        Resolved::EndUser { end_user_id } => base(END_USER).bind(end_user_id),
    };
    Ok(query.fetch_optional(conn).await?)
}

/// A budget version to insert: enabled with `limit`, or disabled when
/// `limit` is `None`.
struct Version {
    org_id: Uuid,
    target: Resolved,
    period: Period,
    limit: Option<BudgetLimit>,
    effective_from: Option<OffsetDateTime>,
}

async fn insert_budget(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    version: Version,
) -> Result<Budget, AdminError> {
    let limit = version.limit;
    let budget = sqlx::query_as(concat!(
        "INSERT INTO budgets (org_id, scope, team_id, membership_id, key_id, end_user_id, period, limit_micros,
                              limit_tokens, enabled, effective_from, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, COALESCE($11, clock_timestamp()), $12)
         RETURNING ",
        budget_columns!()
    ))
    .bind(version.org_id)
    .bind(version.target.scope())
    .bind(version.target.team_id())
    .bind(version.target.membership_id())
    .bind(version.target.key_id())
    .bind(version.target.end_user_id())
    .bind(version.period.as_str())
    .bind(limit.and_then(|limit| limit.micros))
    .bind(limit.and_then(|limit| limit.tokens))
    .bind(limit.is_some())
    .bind(version.effective_from)
    .bind(&ctx.caller)
    .fetch_one(conn)
    .await?;
    Ok(budget)
}

/// A policy version for an org (`team_id: None`) or one team. A `None`
/// setting inherits: team, then org, then the default.
#[derive(Debug, Clone, Copy)]
pub struct NewPolicy {
    pub org_id: Uuid,
    pub team_id: Option<Uuid>,
    pub on_store_unavailable: Option<StoreUnavailable>,
    pub on_budget_exhausted: Option<BudgetExhausted>,
    pub on_unknown_model: Option<UnknownModel>,
    pub enforcement: Option<Enforcement>,
    /// `None`: from the moment it is written.
    pub effective_from: Option<OffsetDateTime>,
}

/// # Errors
/// [`AdminError::NotFound`] or [`AdminError::Inactive`] for the org or team;
/// [`AdminError::Conflict`] if a version already starts then.
pub async fn set_policy(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    new: NewPolicy,
) -> Result<Policy, AdminError> {
    const ORG_WIDE: &str = concat!(
        "SELECT ",
        policy_columns!(),
        " FROM policies WHERE org_id = $1 AND team_id IS NULL
          ORDER BY effective_from DESC LIMIT 1"
    );
    const TEAM: &str = concat!(
        "SELECT ",
        policy_columns!(),
        " FROM policies WHERE org_id = $1 AND team_id = $2
          ORDER BY effective_from DESC LIMIT 1"
    );
    let mut tx = conn.begin().await?;
    lock_org_for_versions(&mut tx, new.org_id).await?;
    if let Some(team_id) = new.team_id {
        require_active_team(&mut tx, new.org_id, team_id).await?;
    }
    let before: Option<Policy> = match new.team_id {
        None => sqlx::query_as(ORG_WIDE).bind(new.org_id),
        Some(team_id) => sqlx::query_as(TEAM).bind(new.org_id).bind(team_id),
    }
    .fetch_optional(&mut *tx)
    .await?;
    let after: Policy = sqlx::query_as(concat!(
        "INSERT INTO policies (org_id, team_id, on_store_unavailable, on_budget_exhausted,
                               on_unknown_model, enforcement, effective_from, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, COALESCE($7, clock_timestamp()), $8)
         RETURNING ",
        policy_columns!()
    ))
    .bind(new.org_id)
    .bind(new.team_id)
    .bind(new.on_store_unavailable.map(StoreUnavailable::as_str))
    .bind(new.on_budget_exhausted.map(BudgetExhausted::as_str))
    .bind(new.on_unknown_model.map(UnknownModel::as_str))
    .bind(new.enforcement.map(Enforcement::as_str))
    .bind(new.effective_from)
    .bind(&ctx.caller)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::updated(
        "policy.set",
        EntityKind::Policy,
        after.id,
        before.as_ref(),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// Negotiated prices for one org: rates replacing the catalog's (all five,
/// in micro-USD per million tokens) and/or a discount in parts per million.
/// `model: None` applies to every model.
#[derive(Debug, Clone)]
pub struct NewPriceOverride {
    pub org_id: Uuid,
    /// The provider whose models it prices, such as `anthropic`.
    pub provider: String,
    pub model: Option<String>,
    /// `None`: from the moment it is written.
    pub effective_from: Option<OffsetDateTime>,
    pub rates: Option<Rates>,
    pub discount_ppm: i64,
}

/// Adds an override version. Its `version` is the org's next number; the
/// ledger records it on every entry it priced.
///
/// # Errors
/// [`AdminError::Price`] for unsound rates or discount (checked before the
/// database); [`AdminError::NotFound`] or [`AdminError::Inactive`] for the
/// org; [`AdminError::Conflict`] if a version for the model already starts
/// then.
pub async fn create_price_override(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    new: NewPriceOverride,
) -> Result<PriceOverrideVersion, AdminError> {
    const EVERY_MODEL: &str = concat!(
        "SELECT ",
        price_override_columns!(),
        " FROM price_overrides WHERE org_id = $1 AND provider = $2 AND model IS NULL
          ORDER BY effective_from DESC LIMIT 1"
    );
    const ONE_MODEL: &str = concat!(
        "SELECT ",
        price_override_columns!(),
        " FROM price_overrides WHERE org_id = $1 AND provider = $2 AND model = $3
          ORDER BY effective_from DESC LIMIT 1"
    );
    PriceOverride::check_terms(new.rates.as_ref(), new.discount_ppm)?;
    let mut tx = conn.begin().await?;
    lock_org_for_versions(&mut tx, new.org_id).await?;
    let before: Option<PriceOverrideVersion> = match &new.model {
        None => sqlx::query_as(EVERY_MODEL)
            .bind(new.org_id)
            .bind(&new.provider),
        Some(model) => sqlx::query_as(ONE_MODEL)
            .bind(new.org_id)
            .bind(&new.provider)
            .bind(model),
    }
    .fetch_optional(&mut *tx)
    .await?;
    let rate = |pick: fn(&Rates) -> Micros| new.rates.as_ref().map(|rates| pick(rates).get());
    let after: PriceOverrideVersion = sqlx::query_as(concat!(
        "INSERT INTO price_overrides (org_id, model, version, effective_from, input_micros,
             output_micros, cache_write_5m_micros, cache_write_1h_micros, cache_read_micros,
             discount_ppm, created_by, provider)
         VALUES ($1, $2,
                 (SELECT COALESCE(max(version), 0) + 1 FROM price_overrides WHERE org_id = $1),
                 COALESCE($3, clock_timestamp()), $4, $5, $6, $7, $8, $9::integer, $10, $11)
         RETURNING ",
        price_override_columns!()
    ))
    .bind(new.org_id)
    .bind(&new.model)
    .bind(new.effective_from)
    .bind(rate(|rates| rates.input))
    .bind(rate(|rates| rates.output))
    .bind(rate(|rates| rates.cache_write_5m))
    .bind(rate(|rates| rates.cache_write_1h))
    .bind(rate(|rates| rates.cache_read))
    .bind(new.discount_ppm)
    .bind(&ctx.caller)
    .bind(&new.provider)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::updated(
        "price_override.create",
        EntityKind::PriceOverride,
        after.id,
        before.as_ref(),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}
