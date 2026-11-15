//! Admin service keys: the credentials for the admin API. A new key is
//! returned once and stored only as its SHA-256, and a revoked one stays
//! revoked. Who may issue and revoke them is the admin API's rule
//! (`admin_api::admin_keys`): issuing takes the bootstrap token.

use sqlx::{Acquire, PgConnection};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    AdminError, ChangeContext, EntityKind,
    audit::{self, Change},
    lookup,
    model::{AdminKey, admin_key_columns},
};
use crate::{identity::hash_key, keygen::GeneratedKey};

/// What every admin key starts with. A gateway key (`sk-garmr-` then hex)
/// can never look like one, because `m` is not a hex digit.
pub const ADMIN_KEY_PREFIX: &str = "sk-garmr-admin-";
/// Lowercase hex characters after the prefix: 32 random bytes.
const ADMIN_KEY_HEX_LEN: usize = 64;

/// Whether `presented` has exactly the shape of an admin key: the prefix,
/// then 64 lowercase hex characters. Checked before any lookup, so a token
/// of any other shape costs no database work.
#[must_use]
pub fn is_admin_key_shaped(presented: &str) -> bool {
    presented.strip_prefix(ADMIN_KEY_PREFIX).is_some_and(|hex| {
        hex.len() == ADMIN_KEY_HEX_LEN
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// Issues a new admin key. The returned [`GeneratedKey`] is the only copy
/// of the key: hand it to its owner and drop it.
///
/// # Errors
/// [`AdminError::Conflict`] if the name is taken; [`AdminError::Invalid`]
/// for a bad name (one shaped like a UUID: `admin_keys_name_not_uuid`) or an
/// expiry that isn't in the future.
pub async fn create_admin_key(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    name: &str,
    expires_at: Option<OffsetDateTime>,
) -> Result<(AdminKey, GeneratedKey), AdminError> {
    lookup::refuse_uuid_shaped(name, "admin_keys_name_not_uuid")?;
    let generated =
        GeneratedKey::generate_with_prefix(ADMIN_KEY_PREFIX).map_err(AdminError::Random)?;
    let mut tx = conn.begin().await?;
    let key: AdminKey = sqlx::query_as(concat!(
        "INSERT INTO admin_keys (name, key_sha256, created_by, expires_at) \
         VALUES ($1, $2, $3, $4) RETURNING ",
        admin_key_columns!()
    ))
    .bind(name)
    .bind(generated.sha256().as_slice())
    .bind(&ctx.caller)
    .bind(expires_at)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::created("admin_key.create", EntityKind::AdminKey, key.id, &key)?;
    audit::commit(tx, ctx, change).await?;
    Ok((key, generated))
}

/// Revokes an admin key for good. It is refused from its next request on.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown key; [`AdminError::Inactive`] if
/// it is already revoked.
pub async fn revoke_admin_key(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    id: Uuid,
) -> Result<AdminKey, AdminError> {
    let mut tx = conn.begin().await?;
    let before = lock_active(&mut tx, id).await?;
    let after: AdminKey = sqlx::query_as(concat!(
        "UPDATE admin_keys SET status = 'revoked', revoked_at = now() WHERE id = $1 RETURNING ",
        admin_key_columns!()
    ))
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let change = Change::updated(
        "admin_key.revoke",
        EntityKind::AdminKey,
        id,
        Some(&before),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// The active, unexpired admin key whose secret is `presented`, if any.
/// Anything not shaped like an admin key ([`is_admin_key_shaped`]) is
/// `None` without a lookup.
///
/// # Errors
/// [`AdminError::Store`] if the database can't be read.
pub async fn find_active_admin_key(
    conn: &mut PgConnection,
    presented: &str,
) -> Result<Option<AdminKey>, AdminError> {
    if !is_admin_key_shaped(presented) {
        return Ok(None);
    }
    let found = sqlx::query_as(concat!(
        "SELECT ",
        admin_key_columns!(),
        " FROM admin_keys WHERE key_sha256 = $1 AND status = 'active' \
          AND (expires_at IS NULL OR expires_at > now())"
    ))
    .bind(hash_key(presented).as_slice())
    .fetch_optional(conn)
    .await?;
    Ok(found)
}

/// The admin key, locked for update, if it exists and is active.
async fn lock_active(conn: &mut PgConnection, id: Uuid) -> Result<AdminKey, AdminError> {
    let key: AdminKey = sqlx::query_as(concat!(
        "SELECT ",
        admin_key_columns!(),
        " FROM admin_keys WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(conn)
    .await?
    .ok_or(AdminError::NotFound(EntityKind::AdminKey))?;
    if key.status == "active" {
        Ok(key)
    } else {
        Err(AdminError::Inactive(EntityKind::AdminKey))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_admin_key_has_the_admin_key_shape() {
        // Arrange
        let generated = GeneratedKey::generate_with_prefix(ADMIN_KEY_PREFIX).unwrap();

        // Act + Assert
        assert!(is_admin_key_shaped(generated.key()));
    }

    #[test]
    fn only_the_prefix_and_64_lowercase_hex_characters_are_admin_key_shaped() {
        // Arrange
        let hex = "0123456789abcdef".repeat(4);
        let shaped = format!("{ADMIN_KEY_PREFIX}{hex}");
        let refused = [
            String::new(),
            ADMIN_KEY_PREFIX.to_owned(),
            format!("{shaped}0"),
            shaped[..shaped.len() - 1].to_owned(),
            format!("{ADMIN_KEY_PREFIX}{}", hex.to_uppercase()),
            format!("{ADMIN_KEY_PREFIX}{}", "g".repeat(64)),
            format!("sk-garmr-{hex}"),
            format!(" {shaped}"),
        ];

        // Act + Assert
        assert!(is_admin_key_shaped(&shaped));
        for token in refused {
            assert!(!is_admin_key_shaped(&token), "{token:?}");
        }
    }
}
