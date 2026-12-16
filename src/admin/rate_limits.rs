//! Per-team, per-member and per-key rate limits (milestone 5b, slice 1).
//! Each change inserts a new version; its audit row's `before` is the
//! latest-starting existing version for the same target, if any.

use sqlx::{Acquire, PgConnection};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    AdminError, ChangeContext, EntityKind,
    audit::{self, Change},
    directory::{require_active_membership, require_active_team},
    model::{RateLimit, rate_limit_columns},
};
use crate::rate_limit::{MAX_REQUESTS_PER_MINUTE, MAX_TOKENS_PER_MINUTE};

/// What a rate limit caps: requests per minute, tokens per minute, or both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitMeasure {
    requests_per_minute: Option<i64>,
    tokens_per_minute: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RateLimitMeasureError {
    #[error("a rate limit needs requests_per_minute, tokens_per_minute, or both")]
    NoMeasure,
    #[error("requests_per_minute must be between 1 and 1,000,000,000")]
    Requests,
    #[error("tokens_per_minute must be between 1 and 10^15")]
    Tokens,
}

impl RateLimitMeasure {
    /// # Errors
    /// No measure, or a limit outside its positive range.
    pub fn new(
        requests_per_minute: Option<u64>,
        tokens_per_minute: Option<u64>,
    ) -> Result<Self, RateLimitMeasureError> {
        if requests_per_minute.is_none() && tokens_per_minute.is_none() {
            return Err(RateLimitMeasureError::NoMeasure);
        }
        let rpm = requests_per_minute
            .map(|limit| {
                if !(1..=MAX_REQUESTS_PER_MINUTE).contains(&limit) {
                    return Err(RateLimitMeasureError::Requests);
                }
                i64::try_from(limit).map_err(|_| RateLimitMeasureError::Requests)
            })
            .transpose()?;
        let tpm = tokens_per_minute
            .map(|limit| {
                if !(1..=MAX_TOKENS_PER_MINUTE).contains(&limit) {
                    return Err(RateLimitMeasureError::Tokens);
                }
                i64::try_from(limit).map_err(|_| RateLimitMeasureError::Tokens)
            })
            .transpose()?;
        Ok(Self {
            requests_per_minute: rpm,
            tokens_per_minute: tpm,
        })
    }

    #[must_use]
    pub fn requests_per_minute(self) -> Option<u64> {
        self.requests_per_minute.and_then(|v| u64::try_from(v).ok())
    }

    #[must_use]
    pub fn tokens_per_minute(self) -> Option<u64> {
        self.tokens_per_minute.and_then(|v| u64::try_from(v).ok())
    }
}

/// Whom a rate limit applies to. The org is given separately.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitTarget {
    Team(Uuid),
    /// One member in one team (a membership).
    Developer(Uuid),
    /// One gateway key.
    Key(Uuid),
}

#[derive(Debug, Clone, Copy)]
pub struct NewRateLimit {
    pub org_id: Uuid,
    pub target: RateLimitTarget,
    pub limit: RateLimitMeasure,
    /// `None`: from the moment it is written.
    pub effective_from: Option<OffsetDateTime>,
}

#[derive(Clone, Copy)]
struct Resolved {
    scope: &'static str,
    team_id: Uuid,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
}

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

async fn require_active_key(
    conn: &mut PgConnection,
    org_id: Uuid,
    key_id: Uuid,
) -> Result<(Uuid, Uuid), AdminError> {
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
        Some((key_org, _, _, _)) if key_org != org_id => Err(AdminError::NotFound(EntityKind::Key)),
        Some((_, _, _, false)) => Err(AdminError::Inactive(EntityKind::Key)),
        Some((_, team_id, membership_id, true)) => Ok((team_id, membership_id)),
    }
}

async fn resolve(
    conn: &mut PgConnection,
    org_id: Uuid,
    target: RateLimitTarget,
) -> Result<Resolved, AdminError> {
    lock_org_for_versions(conn, org_id).await?;
    match target {
        RateLimitTarget::Team(team_id) => {
            require_active_team(conn, org_id, team_id).await?;
            Ok(Resolved {
                scope: "team",
                team_id,
                membership_id: None,
                key_id: None,
            })
        }
        RateLimitTarget::Developer(membership_id) => {
            let (membership_org, team_id) = require_active_membership(conn, membership_id).await?;
            if membership_org != org_id {
                return Err(AdminError::NotFound(EntityKind::Membership));
            }
            Ok(Resolved {
                scope: "developer",
                team_id,
                membership_id: Some(membership_id),
                key_id: None,
            })
        }
        RateLimitTarget::Key(key_id) => {
            let (team_id, membership_id) = require_active_key(conn, org_id, key_id).await?;
            Ok(Resolved {
                scope: "key",
                team_id,
                membership_id: Some(membership_id),
                key_id: Some(key_id),
            })
        }
    }
}

async fn latest_rate_limit(
    conn: &mut PgConnection,
    org_id: Uuid,
    target: Resolved,
) -> Result<Option<RateLimit>, AdminError> {
    const SQL: &str = concat!(
        "SELECT ",
        rate_limit_columns!(),
        " FROM rate_limits
          WHERE org_id = $1
            AND scope = $2
            AND team_id = $3
            AND membership_id IS NOT DISTINCT FROM $4
            AND key_id IS NOT DISTINCT FROM $5
          ORDER BY effective_from DESC
          LIMIT 1"
    );
    Ok(sqlx::query_as(SQL)
        .bind(org_id)
        .bind(target.scope)
        .bind(target.team_id)
        .bind(target.membership_id)
        .bind(target.key_id)
        .fetch_optional(conn)
        .await?)
}

/// Adds a rate-limit version.
///
/// # Errors
/// [`AdminError::NotFound`] or [`AdminError::Inactive`] for the org or
/// target; [`AdminError::Conflict`] if a version already starts then.
pub async fn create_rate_limit(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    new: NewRateLimit,
) -> Result<RateLimit, AdminError> {
    let mut tx = conn.begin().await?;
    let target = resolve(&mut tx, new.org_id, new.target).await?;
    let before = latest_rate_limit(&mut tx, new.org_id, target).await?;
    const SQL: &str = concat!(
        "INSERT INTO rate_limits
             (org_id, scope, team_id, membership_id, key_id,
              requests_per_minute, tokens_per_minute, enabled,
              effective_from, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, true, COALESCE($8, clock_timestamp()), $9)
         RETURNING ",
        rate_limit_columns!()
    );
    let after: RateLimit = sqlx::query_as(SQL)
        .bind(new.org_id)
        .bind(target.scope)
        .bind(target.team_id)
        .bind(target.membership_id)
        .bind(target.key_id)
        .bind(new.limit.requests_per_minute)
        .bind(new.limit.tokens_per_minute)
        .bind(new.effective_from)
        .bind(&ctx.caller)
        .fetch_one(&mut *tx)
        .await?;
    let change = Change::updated(
        "rate_limit.set",
        EntityKind::RateLimit,
        after.id,
        before.as_ref(),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// Adds a disabled rate-limit version, removing the limit for that target
/// from `effective_from` (or now) onward.
///
/// # Errors
/// [`AdminError::NotFound`] or [`AdminError::Inactive`] for the org or
/// target; [`AdminError::Conflict`] if a version already starts then.
pub async fn disable_rate_limit(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    org_id: Uuid,
    target: RateLimitTarget,
    effective_from: Option<OffsetDateTime>,
) -> Result<RateLimit, AdminError> {
    let mut tx = conn.begin().await?;
    let target = resolve(&mut tx, org_id, target).await?;
    let before = latest_rate_limit(&mut tx, org_id, target).await?;
    const SQL: &str = concat!(
        "INSERT INTO rate_limits
             (org_id, scope, team_id, membership_id, key_id,
              requests_per_minute, tokens_per_minute, enabled,
              effective_from, created_by)
         VALUES ($1, $2, $3, $4, $5, NULL, NULL, false, COALESCE($6, clock_timestamp()), $7)
         RETURNING ",
        rate_limit_columns!()
    );
    let after: RateLimit = sqlx::query_as(SQL)
        .bind(org_id)
        .bind(target.scope)
        .bind(target.team_id)
        .bind(target.membership_id)
        .bind(target.key_id)
        .bind(effective_from)
        .bind(&ctx.caller)
        .fetch_one(&mut *tx)
        .await?;
    let change = Change::updated(
        "rate_limit.disable",
        EntityKind::RateLimit,
        after.id,
        before.as_ref(),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}
