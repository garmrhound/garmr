//! Orgs, teams, developers and memberships.

use serde::Serialize;
use sqlx::{Acquire, PgConnection};
use uuid::Uuid;

use super::{
    AdminError, ChangeContext, EntityKind,
    audit::{self, Change},
    model::{
        Developer, Membership, Org, Team, developer_columns, membership_columns, org_columns,
        team_columns,
    },
};

/// A rename and/or archive of an org or team. `None` leaves that part as it
/// is; `archived: Some(false)` restores an archived one.
#[derive(Debug, Clone, Default)]
pub struct NameUpdate {
    pub name: Option<String>,
    pub archived: Option<bool>,
}

impl NameUpdate {
    fn is_empty(&self) -> bool {
        self.name.is_none() && self.archived.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewDeveloper {
    pub slug: String,
    pub display_name: String,
    pub email: Option<String>,
}

/// Changes to a developer. `email: Some(None)` clears the address.
#[derive(Debug, Clone, Default)]
pub struct DeveloperUpdate {
    pub display_name: Option<String>,
    pub email: Option<Option<String>>,
    pub archived: Option<bool>,
}

impl DeveloperUpdate {
    fn is_empty(&self) -> bool {
        self.display_name.is_none() && self.email.is_none() && self.archived.is_none()
    }
}

/// `archived_at` after an update: kept, set now (keeping an earlier time),
/// or cleared. `$3` is the `archived` flag.
macro_rules! archive_change {
    () => {
        "archived_at = CASE WHEN $3::boolean IS NULL THEN archived_at \
                            WHEN $3 THEN COALESCE(archived_at, now()) \
                            ELSE NULL END"
    };
}

/// Fails unless the org exists and is not archived. Locks it against
/// archiving until the caller's transaction ends.
pub(super) async fn require_active_org(
    conn: &mut PgConnection,
    org_id: Uuid,
) -> Result<(), AdminError> {
    let active: Option<bool> =
        sqlx::query_scalar("SELECT archived_at IS NULL FROM orgs WHERE id = $1 FOR SHARE")
            .bind(org_id)
            .fetch_optional(conn)
            .await?;
    require(active, EntityKind::Org)
}

/// Fails unless the team exists in `org_id` and is not archived.
pub(super) async fn require_active_team(
    conn: &mut PgConnection,
    org_id: Uuid,
    team_id: Uuid,
) -> Result<(), AdminError> {
    let active: Option<bool> = sqlx::query_scalar(
        "SELECT archived_at IS NULL FROM teams WHERE id = $1 AND org_id = $2 FOR SHARE",
    )
    .bind(team_id)
    .bind(org_id)
    .fetch_optional(conn)
    .await?;
    require(active, EntityKind::Team)
}

/// The org and team of a membership whose whole chain (membership, team,
/// developer, org) is active, locked against changes until the caller's
/// transaction ends.
pub(super) async fn require_active_membership(
    conn: &mut PgConnection,
    membership_id: Uuid,
) -> Result<(Uuid, Uuid), AdminError> {
    let row: Option<(Uuid, Uuid, bool)> = sqlx::query_as(
        "SELECT m.org_id, m.team_id,
                m.removed_at IS NULL AND t.archived_at IS NULL
                AND d.archived_at IS NULL AND o.archived_at IS NULL
         FROM memberships m
         JOIN teams t ON t.id = m.team_id
         JOIN developers d ON d.id = m.developer_id
         JOIN orgs o ON o.id = m.org_id
         WHERE m.id = $1
         FOR SHARE OF m, t, d, o",
    )
    .bind(membership_id)
    .fetch_optional(conn)
    .await?;
    match row {
        None => Err(AdminError::NotFound(EntityKind::Membership)),
        Some((_, _, false)) => Err(AdminError::Inactive(EntityKind::Membership)),
        Some((org_id, team_id, true)) => Ok((org_id, team_id)),
    }
}

/// Before restoring a team or developer: fails unless its org is active.
/// Locks the org before the row being restored, the same order as version
/// writes (org, then team or membership), so the two can't deadlock.
async fn require_active_org_of(
    conn: &mut PgConnection,
    org_of: &'static str,
    id: Uuid,
    kind: EntityKind,
) -> Result<(), AdminError> {
    let org_id: Option<Uuid> = sqlx::query_scalar(org_of)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await?;
    require_active_org(conn, org_id.ok_or(AdminError::NotFound(kind))?).await
}

/// `active` from a lookup: missing, inactive or fine.
fn require(active: Option<bool>, kind: EntityKind) -> Result<(), AdminError> {
    match active {
        None => Err(AdminError::NotFound(kind)),
        Some(false) => Err(AdminError::Inactive(kind)),
        Some(true) => Ok(()),
    }
}

/// # Errors
/// [`AdminError::Conflict`] if the slug is taken; [`AdminError::Invalid`] for
/// a malformed slug or name.
pub async fn create_org(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    slug: &str,
    name: &str,
) -> Result<Org, AdminError> {
    let mut tx = conn.begin().await?;
    let org: Org = sqlx::query_as(concat!(
        "INSERT INTO orgs (slug, name) VALUES ($1, $2) RETURNING ",
        org_columns!()
    ))
    .bind(slug)
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::created("org.create", EntityKind::Org, org.id, &org)?;
    audit::commit(tx, ctx, change).await?;
    Ok(org)
}

/// Renames and/or archives or restores an org.
///
/// # Errors
/// [`AdminError::NoChange`] for an empty update; [`AdminError::NotFound`]
/// for an unknown org; [`AdminError::Invalid`] for a malformed name.
pub async fn update_org(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    id: Uuid,
    update: NameUpdate,
) -> Result<Org, AdminError> {
    if update.is_empty() {
        return Err(AdminError::NoChange);
    }
    let mut tx = conn.begin().await?;
    let before: Org = sqlx::query_as(concat!(
        "SELECT ",
        org_columns!(),
        " FROM orgs WHERE id = $1 FOR NO KEY UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AdminError::NotFound(EntityKind::Org))?;
    let after: Org = sqlx::query_as(concat!(
        "UPDATE orgs SET name = COALESCE($2, name), ",
        archive_change!(),
        " WHERE id = $1 RETURNING ",
        org_columns!()
    ))
    .bind(id)
    .bind(update.name)
    .bind(update.archived)
    .fetch_one(&mut *tx)
    .await?;
    if after == before {
        return Ok(after);
    }
    let change = Change::updated("org.update", EntityKind::Org, id, Some(&before), &after)?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// # Errors
/// [`AdminError::NotFound`] or [`AdminError::Inactive`] for the org;
/// [`AdminError::Conflict`] if the slug is taken in the org.
pub async fn create_team(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    org_id: Uuid,
    slug: &str,
    name: &str,
) -> Result<Team, AdminError> {
    let mut tx = conn.begin().await?;
    require_active_org(&mut tx, org_id).await?;
    let team: Team = sqlx::query_as(concat!(
        "INSERT INTO teams (org_id, slug, name) VALUES ($1, $2, $3) RETURNING ",
        team_columns!()
    ))
    .bind(org_id)
    .bind(slug)
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::created("team.create", EntityKind::Team, team.id, &team)?;
    audit::commit(tx, ctx, change).await?;
    Ok(team)
}

/// Renames and/or archives or restores a team. Archiving leaves its keys
/// as they are: the gateway refuses any key whose chain is inactive, and
/// restoring the team makes them work again.
///
/// # Errors
/// [`AdminError::NoChange`] for an empty update; [`AdminError::NotFound`]
/// for an unknown team; [`AdminError::Inactive`] when restoring a team of an
/// archived org.
pub async fn update_team(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    id: Uuid,
    update: NameUpdate,
) -> Result<Team, AdminError> {
    if update.is_empty() {
        return Err(AdminError::NoChange);
    }
    let mut tx = conn.begin().await?;
    if update.archived == Some(false) {
        let org_of = "SELECT org_id FROM teams WHERE id = $1";
        require_active_org_of(&mut tx, org_of, id, EntityKind::Team).await?;
    }
    let before: Team = sqlx::query_as(concat!(
        "SELECT ",
        team_columns!(),
        " FROM teams WHERE id = $1 FOR NO KEY UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AdminError::NotFound(EntityKind::Team))?;
    let after: Team = sqlx::query_as(concat!(
        "UPDATE teams SET name = COALESCE($2, name), ",
        archive_change!(),
        " WHERE id = $1 RETURNING ",
        team_columns!()
    ))
    .bind(id)
    .bind(update.name)
    .bind(update.archived)
    .fetch_one(&mut *tx)
    .await?;
    if after == before {
        return Ok(after);
    }
    let change = Change::updated("team.update", EntityKind::Team, id, Some(&before), &after)?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// # Errors
/// [`AdminError::NotFound`] or [`AdminError::Inactive`] for the org;
/// [`AdminError::Conflict`] if the slug is taken in the org.
pub async fn create_developer(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    org_id: Uuid,
    new: NewDeveloper,
) -> Result<Developer, AdminError> {
    let mut tx = conn.begin().await?;
    require_active_org(&mut tx, org_id).await?;
    let developer: Developer = sqlx::query_as(concat!(
        "INSERT INTO developers (org_id, slug, display_name, email) VALUES ($1, $2, $3, $4) \
         RETURNING ",
        developer_columns!()
    ))
    .bind(org_id)
    .bind(new.slug)
    .bind(new.display_name)
    .bind(new.email)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::created(
        "developer.create",
        EntityKind::Developer,
        developer.id,
        &developer,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(developer)
}

/// # Errors
/// [`AdminError::NoChange`] for an empty update; [`AdminError::NotFound`]
/// for an unknown developer; [`AdminError::Inactive`] when restoring a
/// developer of an archived org.
pub async fn update_developer(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    id: Uuid,
    update: DeveloperUpdate,
) -> Result<Developer, AdminError> {
    if update.is_empty() {
        return Err(AdminError::NoChange);
    }
    let mut tx = conn.begin().await?;
    if update.archived == Some(false) {
        let org_of = "SELECT org_id FROM developers WHERE id = $1";
        require_active_org_of(&mut tx, org_of, id, EntityKind::Developer).await?;
    }
    let before: Developer = sqlx::query_as(concat!(
        "SELECT ",
        developer_columns!(),
        " FROM developers WHERE id = $1 FOR NO KEY UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AdminError::NotFound(EntityKind::Developer))?;
    let after: Developer = sqlx::query_as(concat!(
        "UPDATE developers SET display_name = COALESCE($2, display_name), ",
        archive_change!(),
        ", email = CASE WHEN $4 THEN $5 ELSE email END WHERE id = $1 RETURNING ",
        developer_columns!()
    ))
    .bind(id)
    .bind(update.display_name)
    .bind(update.archived)
    .bind(update.email.is_some())
    .bind(update.email.flatten())
    .fetch_one(&mut *tx)
    .await?;
    if after == before {
        return Ok(after);
    }
    let change = Change::updated(
        "developer.update",
        EntityKind::Developer,
        id,
        Some(&before),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// Adds a developer to a team of the same org. If they were in the team
/// before, the same membership is restored (`membership.restore`): its
/// spend carries on, and its old keys stay revoked.
///
/// # Errors
/// [`AdminError::NotFound`] or [`AdminError::Inactive`] for the team, its org
/// or the developer; [`AdminError::BadReference`] if the developer is in
/// another org; [`AdminError::Conflict`] if they are already in the team.
pub async fn add_membership(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    team_id: Uuid,
    developer_id: Uuid,
) -> Result<Membership, AdminError> {
    let mut tx = conn.begin().await?;
    let team: Option<(Uuid, bool)> =
        sqlx::query_as("SELECT org_id, archived_at IS NULL FROM teams WHERE id = $1 FOR SHARE")
            .bind(team_id)
            .fetch_optional(&mut *tx)
            .await?;
    let org_id = match team {
        None => return Err(AdminError::NotFound(EntityKind::Team)),
        Some((_, false)) => return Err(AdminError::Inactive(EntityKind::Team)),
        Some((org_id, true)) => org_id,
    };
    require_active_org(&mut tx, org_id).await?;
    let developer: Option<bool> =
        sqlx::query_scalar("SELECT archived_at IS NULL FROM developers WHERE id = $1 FOR SHARE")
            .bind(developer_id)
            .fetch_optional(&mut *tx)
            .await?;
    require(developer, EntityKind::Developer)?;
    let earlier: Option<Membership> = sqlx::query_as(concat!(
        "SELECT ",
        membership_columns!(),
        " FROM memberships WHERE team_id = $1 AND developer_id = $2 FOR NO KEY UPDATE"
    ))
    .bind(team_id)
    .bind(developer_id)
    .fetch_optional(&mut *tx)
    .await?;
    let (membership, change) = match earlier {
        Some(current) if current.removed_at.is_none() => {
            return Err(AdminError::Conflict {
                constraint: "memberships_once_per_team".into(),
            });
        }
        Some(removed) => {
            let restored: Membership = sqlx::query_as(concat!(
                "UPDATE memberships SET removed_at = NULL WHERE id = $1 RETURNING ",
                membership_columns!()
            ))
            .bind(removed.id)
            .fetch_one(&mut *tx)
            .await?;
            let change = Change::updated(
                "membership.restore",
                EntityKind::Membership,
                restored.id,
                Some(&removed),
                &restored,
            )?;
            (restored, change)
        }
        None => {
            let added: Membership = sqlx::query_as(concat!(
                "INSERT INTO memberships (org_id, team_id, developer_id) VALUES ($1, $2, $3) \
                 RETURNING ",
                membership_columns!()
            ))
            .bind(org_id)
            .bind(team_id)
            .bind(developer_id)
            .fetch_one(&mut *tx)
            .await?;
            let change =
                Change::created("membership.add", EntityKind::Membership, added.id, &added)?;
            (added, change)
        }
    };
    audit::commit(tx, ctx, change).await?;
    Ok(membership)
}

/// The audit document of a removal: the membership and the keys it revoked.
#[derive(Serialize)]
struct Removal<'a> {
    #[serde(flatten)]
    membership: &'a Membership,
    revoked_key_ids: Vec<Uuid>,
}

/// Removes a developer from a team and revokes the membership's active keys,
/// as one audited change. The audit row's `after` lists `revoked_key_ids`
/// (at most [`super::MAX_ACTIVE_KEYS_PER_MEMBERSHIP`], sorted).
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown membership;
/// [`AdminError::Inactive`] if it is already removed.
pub async fn remove_membership(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    id: Uuid,
) -> Result<Membership, AdminError> {
    let mut tx = conn.begin().await?;
    let before: Membership = sqlx::query_as(concat!(
        "SELECT ",
        membership_columns!(),
        " FROM memberships WHERE id = $1 FOR NO KEY UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AdminError::NotFound(EntityKind::Membership))?;
    if before.removed_at.is_some() {
        return Err(AdminError::Inactive(EntityKind::Membership));
    }
    let after: Membership = sqlx::query_as(concat!(
        "UPDATE memberships SET removed_at = now() WHERE id = $1 RETURNING ",
        membership_columns!()
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let mut revoked_key_ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE keys SET status = 'revoked', revoked_at = now()
         WHERE membership_id = $1 AND status = 'active'
         RETURNING id",
    )
    .bind(id)
    .fetch_all(&mut *tx)
    .await?;
    revoked_key_ids.sort_unstable();
    let removal = Removal {
        membership: &after,
        revoked_key_ids,
    };
    let change = Change::updated(
        "membership.remove",
        EntityKind::Membership,
        id,
        Some(&before),
        &removal,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}
