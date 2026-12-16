//! Gateway keys. A new key is returned once and stored only as its SHA-256.

use sqlx::{Acquire, PgConnection};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    AdminError, ChangeContext, EntityKind,
    audit::{self, Change},
    directory::require_active_membership,
    lookup,
    model::{Key, key_columns},
};
use crate::keygen::GeneratedKey;

/// Most active keys one membership may hold, counting expired keys that
/// were never revoked (removing the membership revokes those too). Keeps a
/// removal's audit row, which lists the keys it revokes, inside the audit
/// document cap. Revoke expired keys to make room.
pub const MAX_ACTIVE_KEYS_PER_MEMBERSHIP: i64 = 100;
/// First key of the two-key advisory lock taken while issuing keys ("kiss").
const KEY_ISSUE_LOCK_CLASS: i32 = 0x6b69_7373;

/// Issues a new key to an active membership. The returned [`GeneratedKey`]
/// is the only copy of the key: hand it to its owner and drop it.
///
/// # Errors
/// [`AdminError::NotFound`] or [`AdminError::Inactive`] for the membership
/// (or its team, developer or org); [`AdminError::Conflict`] if the label is
/// taken for the membership; [`AdminError::Invalid`]
/// (`keys_label_not_uuid`) for a label shaped like a UUID, which a path
/// would read as an id (`lookup`).
pub async fn create_key(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    membership_id: Uuid,
    label: &str,
) -> Result<(Key, GeneratedKey), AdminError> {
    create_key_with_trust(conn, ctx, membership_id, label, false).await
}

/// Issues a new key to an active membership, optionally marked `trusted` to
/// assert an end user per request.
///
/// # Errors
/// As [`create_key`].
pub async fn create_key_with_trust(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    membership_id: Uuid,
    label: &str,
    trusted: bool,
) -> Result<(Key, GeneratedKey), AdminError> {
    let generated = GeneratedKey::generate().map_err(AdminError::Random)?;
    let key = insert(
        conn,
        ctx,
        membership_id,
        label,
        generated.sha256(),
        trusted,
        "key.create",
    )
    .await?;
    Ok((key, generated))
}

/// Registers an existing key by its SHA-256, such as one moved from a
/// gateway config file.
///
/// # Errors
/// As [`create_key`], plus [`AdminError::Conflict`] if the hash is in use.
pub async fn import_key(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    membership_id: Uuid,
    label: &str,
    key_sha256: [u8; 32],
) -> Result<Key, AdminError> {
    import_key_with_trust(conn, ctx, membership_id, label, key_sha256, false).await
}

/// Registers an existing key by its SHA-256, optionally marked `trusted`.
///
/// # Errors
/// As [`import_key`].
pub async fn import_key_with_trust(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    membership_id: Uuid,
    label: &str,
    key_sha256: [u8; 32],
    trusted: bool,
) -> Result<Key, AdminError> {
    insert(
        conn,
        ctx,
        membership_id,
        label,
        key_sha256,
        trusted,
        "key.import",
    )
    .await
}

async fn insert(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    membership_id: Uuid,
    label: &str,
    key_sha256: [u8; 32],
    trusted: bool,
    action: &'static str,
) -> Result<Key, AdminError> {
    lookup::refuse_uuid_shaped(label, "keys_label_not_uuid")?;
    let mut tx = conn.begin().await?;
    // Issuers for one membership take turns, so the count below can't race.
    // An advisory lock, not a row lock: nothing else takes it, so it can't
    // join a lock cycle with the org-then-membership order of version writes.
    sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2::text))")
        .bind(KEY_ISSUE_LOCK_CLASS)
        .bind(membership_id)
        .execute(&mut *tx)
        .await?;
    require_active_membership(&mut tx, membership_id).await?;
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM keys WHERE membership_id = $1 AND status = 'active'",
    )
    .bind(membership_id)
    .fetch_one(&mut *tx)
    .await?;
    if active >= MAX_ACTIVE_KEYS_PER_MEMBERSHIP {
        return Err(AdminError::TooManyKeys);
    }
    let key: Key = sqlx::query_as(concat!(
        "INSERT INTO keys (membership_id, label, key_sha256, trusted) VALUES ($1, $2, $3, $4) RETURNING ",
        key_columns!()
    ))
    .bind(membership_id)
    .bind(label)
    .bind(key_sha256.as_slice())
    .bind(trusted)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::created(action, EntityKind::Key, key.id, &key)?;
    audit::commit(tx, ctx, change).await?;
    Ok(key)
}

/// Revokes a key for good.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown key; [`AdminError::Inactive`] if
/// it is already revoked.
pub async fn revoke_key(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    id: Uuid,
) -> Result<Key, AdminError> {
    let mut tx = conn.begin().await?;
    let before = lock_active(&mut tx, id).await?;
    let after: Key = sqlx::query_as(concat!(
        "UPDATE keys SET status = 'revoked', revoked_at = now() WHERE id = $1 RETURNING ",
        key_columns!()
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::updated("key.revoke", EntityKind::Key, id, Some(&before), &after)?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// Sets or clears (`None`) an active key's expiry.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown key; [`AdminError::Inactive`] for
/// a revoked one.
pub async fn set_key_expiry(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    id: Uuid,
    expires_at: Option<OffsetDateTime>,
) -> Result<Key, AdminError> {
    let mut tx = conn.begin().await?;
    let before = lock_active(&mut tx, id).await?;
    let after: Key = sqlx::query_as(concat!(
        "UPDATE keys SET expires_at = $2 WHERE id = $1 RETURNING ",
        key_columns!()
    ))
    .bind(id)
    .bind(expires_at)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::updated("key.set_expiry", EntityKind::Key, id, Some(&before), &after)?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// The key, locked for update, if it exists and is active.
async fn lock_active(conn: &mut PgConnection, id: Uuid) -> Result<Key, AdminError> {
    let key: Key = sqlx::query_as(concat!(
        "SELECT ",
        key_columns!(),
        " FROM keys WHERE id = $1 FOR NO KEY UPDATE"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or(AdminError::NotFound(EntityKind::Key))?;
    if key.status == "active" {
        Ok(key)
    } else {
        Err(AdminError::Inactive(EntityKind::Key))
    }
}
