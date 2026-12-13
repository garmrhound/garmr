//! Audited admin service operations for MCP allowlist grants (milestone 17
//! slice 2, behind `--features mcp`).
//!
//! Every grant lives in `allowlist_grants` (migration `0009_allowlist_grants`):
//! - Rows are never deleted; revoking sets `revoked_at` and `revoked_by`, and
//!   once revoked a grant stays revoked.
//! - Every insert or revocation commits with exactly one `admin_audit` row in
//!   the same transaction, and Postgres's `allowlist_grants_notify` trigger
//!   sends `NOTIFY garmr_control, 'allowlist_grants'`.
//! - Resource grant patterns are validated and normalised once through
//!   [`ResourceGrant::parse`]; errors name the rule and never echo the URI.

use serde::Serialize;
use sqlx::{Acquire, PgConnection};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    AdminError, ChangeContext, EntityKind,
    audit::{self, Change},
    directory::{require_active_org, require_active_team},
    queries::MAX_PAGE,
};
use crate::{
    mcp::{
        grants::{McpTarget, PrincipalLevel, TargetKind},
        uri::ResourceGrant,
    },
    provider,
};

/// `allowlist_grants.target_domain` value for MCP grants.
pub const MCP_TARGET_DOMAIN: &str = "mcp";

/// Matches `allowlist_grants_target_name_bounded`.
const MAX_TARGET_NAME_CHARS: usize = 2048;

macro_rules! allowlist_grant_columns {
    () => {
        "id, org_id, principal_level, team_id, developer_id, membership_id, key_id, \
         target_domain, server_slug, target_kind, target_name, created_at, created_by, \
         revoked_at, revoked_by"
    };
}

/// One row from `allowlist_grants` for `target_domain = 'mcp'`.
///
/// Field names match the schema columns so audit documents stay consistent with
/// every other `admin::model` struct (`admin_api::views::public_audit_entry`
/// translates `developer_id` to `member_id` on read).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct McpGrant {
    pub id: Uuid,
    pub org_id: Uuid,
    /// `org`, `team`, `member` or `key`.
    pub principal_level: String,
    pub team_id: Option<Uuid>,
    pub developer_id: Option<Uuid>,
    pub membership_id: Option<Uuid>,
    pub key_id: Option<Uuid>,
    pub target_domain: String,
    pub server_slug: String,
    /// `all`, `tool`, `resource` or `prompt`.
    pub target_kind: String,
    pub target_name: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub created_by: String,
    #[serde(with = "time::serde::rfc3339::option")]
    pub revoked_at: Option<OffsetDateTime>,
    pub revoked_by: Option<String>,
}

/// Which principal inside `org_id` an MCP grant applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrantPrincipal {
    Org,
    Team(Uuid),
    Member(Uuid),
    Key(Uuid),
}

/// Parameters for creating one MCP allowlist grant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewMcpGrant {
    pub org_id: Uuid,
    pub principal: GrantPrincipal,
    pub server: String,
    pub kind: TargetKind,
    pub name: String,
}

/// Optional filters for [`list_mcp_grants`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpGrantFilter {
    pub org_id: Option<Uuid>,
    pub principal_level: Option<PrincipalLevel>,
    pub server: Option<String>,
    pub include_revoked: bool,
}

/// Validates `(server, kind, name)` and returns the canonical `target_name` to
/// store. Resource patterns (other than `"*"`) are validated and normalised
/// through [`ResourceGrant::parse`].
///
/// # Errors
/// [`AdminError::Invalid`] naming the broken rule; never echoes input text.
pub fn validate_target(server: &str, kind: TargetKind, name: &str) -> Result<String, AdminError> {
    if !provider::is_valid(server) || server == "other" || server == "none" {
        return Err(AdminError::Invalid {
            constraint: "allowlist_grants_server_slug".to_owned(),
        });
    }
    if name.is_empty() || name.trim() != name || name.chars().count() > MAX_TARGET_NAME_CHARS {
        return Err(AdminError::Invalid {
            constraint: "allowlist_grants_target_name_bounded".to_owned(),
        });
    }
    if !McpTarget::new(server, kind, name).is_valid() {
        return Err(AdminError::Invalid {
            constraint: "allowlist_grants_mcp_target_shape".to_owned(),
        });
    }

    match kind {
        TargetKind::All => Ok("*".to_owned()),
        TargetKind::Resource => {
            if name == "*" {
                return Ok("*".to_owned());
            }
            let parsed = ResourceGrant::parse(name).map_err(|err| AdminError::Invalid {
                constraint: format!("mcp_resource_uri_{}", err.rule()),
            })?;
            let normalised = parsed.normalised();
            if normalised.chars().count() > MAX_TARGET_NAME_CHARS {
                return Err(AdminError::Invalid {
                    constraint: "allowlist_grants_target_name_bounded".to_owned(),
                });
            }
            Ok(normalised.to_owned())
        }
        TargetKind::Tool | TargetKind::Prompt => {
            if name.bytes().any(|byte| byte.is_ascii_control()) {
                return Err(AdminError::Invalid {
                    constraint: "allowlist_grants_target_name_control".to_owned(),
                });
            }
            Ok(name.to_owned())
        }
    }
}

/// Creates one active MCP allowlist grant and writes one `admin_audit` row in
/// the same transaction.
///
/// # Errors
/// - [`AdminError::Invalid`] for a bad server slug, target shape or resource URI.
/// - [`AdminError::NotFound`] or [`AdminError::Inactive`] for a missing or
///   archived/removed/revoked org, team, member or key.
/// - [`AdminError::BadReference`] if a key belongs to another org.
/// - [`AdminError::Conflict`] if an identical active grant already exists.
pub async fn create_mcp_grant(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    new: &NewMcpGrant,
) -> Result<McpGrant, AdminError> {
    let stored_name = validate_target(&new.server, new.kind, &new.name)?;
    let mut tx = conn.begin().await?;

    let (level, team_id, developer_id, membership_id, key_id) = match new.principal {
        GrantPrincipal::Org => {
            require_active_org(&mut tx, new.org_id).await?;
            (PrincipalLevel::Org, None, None, None, None)
        }
        GrantPrincipal::Team(team_id) => {
            require_active_org(&mut tx, new.org_id).await?;
            require_active_team(&mut tx, new.org_id, team_id).await?;
            (PrincipalLevel::Team, Some(team_id), None, None, None)
        }
        GrantPrincipal::Member(developer_id) => {
            require_active_org(&mut tx, new.org_id).await?;
            require_active_developer(&mut tx, new.org_id, developer_id).await?;
            (PrincipalLevel::Member, None, Some(developer_id), None, None)
        }
        GrantPrincipal::Key(key_id) => {
            let (team_id, membership_id) =
                require_active_key_in_org(&mut tx, new.org_id, key_id).await?;
            (
                PrincipalLevel::Key,
                Some(team_id),
                None,
                Some(membership_id),
                Some(key_id),
            )
        }
    };

    let grant: McpGrant = sqlx::query_as(concat!(
        "INSERT INTO allowlist_grants (
            org_id, principal_level, team_id, developer_id, membership_id, key_id,
            target_domain, server_slug, target_kind, target_name, created_by
         )
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         RETURNING ",
        allowlist_grant_columns!()
    ))
    .bind(new.org_id)
    .bind(level.as_str())
    .bind(team_id)
    .bind(developer_id)
    .bind(membership_id)
    .bind(key_id)
    .bind(MCP_TARGET_DOMAIN)
    .bind(&new.server)
    .bind(new.kind.as_str())
    .bind(&stored_name)
    .bind(&ctx.caller)
    .fetch_one(&mut *tx)
    .await?;

    let change = Change::created(
        "allowlist_grant.create",
        EntityKind::AllowlistGrant,
        grant.id,
        &grant,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(grant)
}

/// Revokes an active MCP allowlist grant for good and writes one `admin_audit`
/// row in the same transaction.
///
/// # Errors
/// [`AdminError::NotFound`] for an unknown grant; [`AdminError::Inactive`] if
/// it is already revoked.
pub async fn revoke_mcp_grant(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    id: Uuid,
) -> Result<McpGrant, AdminError> {
    let mut tx = conn.begin().await?;
    let before: McpGrant = sqlx::query_as(concat!(
        "SELECT ",
        allowlist_grant_columns!(),
        " FROM allowlist_grants
          WHERE id = $1 AND target_domain = $2
          FOR NO KEY UPDATE"
    ))
    .bind(id)
    .bind(MCP_TARGET_DOMAIN)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(AdminError::NotFound(EntityKind::AllowlistGrant))?;

    if before.revoked_at.is_some() {
        return Err(AdminError::Inactive(EntityKind::AllowlistGrant));
    }

    let after: McpGrant = sqlx::query_as(concat!(
        "UPDATE allowlist_grants
         SET revoked_at = now(), revoked_by = $2
         WHERE id = $1
         RETURNING ",
        allowlist_grant_columns!()
    ))
    .bind(id)
    .bind(&ctx.caller)
    .fetch_one(&mut *tx)
    .await?;

    let change = Change::updated(
        "allowlist_grant.revoke",
        EntityKind::AllowlistGrant,
        id,
        Some(&before),
        &after,
    )?;
    audit::commit(tx, ctx, change).await?;
    Ok(after)
}

/// Lists MCP allowlist grants in `id` order, paged by `after` and `limit`.
///
/// # Errors
/// [`AdminError::Invalid`] if `limit` is outside `1..=MAX_PAGE`;
/// [`AdminError::Store`] on database failure.
pub async fn list_mcp_grants(
    conn: &mut PgConnection,
    filter: &McpGrantFilter,
    after: Option<Uuid>,
    limit: u32,
) -> Result<Vec<McpGrant>, AdminError> {
    if !(1..=MAX_PAGE).contains(&limit) {
        return Err(AdminError::Invalid {
            constraint: "page_limit".to_owned(),
        });
    }
    let level = filter.principal_level.map(PrincipalLevel::as_str);
    let rows: Vec<McpGrant> = sqlx::query_as(concat!(
        "SELECT ",
        allowlist_grant_columns!(),
        " FROM allowlist_grants
          WHERE target_domain = $1
            AND id > COALESCE($2::uuid, '00000000-0000-0000-0000-000000000000')
            AND ($3::uuid IS NULL OR org_id = $3)
            AND ($4::text IS NULL OR principal_level = $4)
            AND ($5::text IS NULL OR server_slug::text = $5)
            AND ($6::boolean OR revoked_at IS NULL)
          ORDER BY id
          LIMIT $7"
    ))
    .bind(MCP_TARGET_DOMAIN)
    .bind(after)
    .bind(filter.org_id)
    .bind(level)
    .bind(filter.server.as_deref())
    .bind(filter.include_revoked)
    .bind(i64::from(limit))
    .fetch_all(conn)
    .await?;
    Ok(rows)
}

/// Fails unless the developer exists in `org_id` and is not archived.
async fn require_active_developer(
    conn: &mut PgConnection,
    org_id: Uuid,
    developer_id: Uuid,
) -> Result<(), AdminError> {
    let active: Option<bool> = sqlx::query_scalar(
        "SELECT archived_at IS NULL FROM developers WHERE id = $1 AND org_id = $2 FOR SHARE",
    )
    .bind(developer_id)
    .bind(org_id)
    .fetch_optional(conn)
    .await?;
    match active {
        None => Err(AdminError::NotFound(EntityKind::Developer)),
        Some(false) => Err(AdminError::Inactive(EntityKind::Developer)),
        Some(true) => Ok(()),
    }
}

/// Fails unless the key exists in `org_id` and the key, its membership, team,
/// developer and org are all active. Returns `(team_id, membership_id)`.
async fn require_active_key_in_org(
    conn: &mut PgConnection,
    org_id: Uuid,
    key_id: Uuid,
) -> Result<(Uuid, Uuid), AdminError> {
    let row: Option<(Uuid, Uuid, Uuid, bool)> = sqlx::query_as(
        "SELECT m.org_id, m.team_id, m.id,
                k.status = 'active'
                AND m.removed_at IS NULL
                AND t.archived_at IS NULL
                AND d.archived_at IS NULL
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
        Some((key_org_id, _, _, _)) if key_org_id != org_id => Err(AdminError::BadReference {
            constraint: "allowlist_grants_key_fk".to_owned(),
        }),
        Some((_, _, _, false)) => Err(AdminError::Inactive(EntityKind::Key)),
        Some((_, team_id, membership_id, true)) => Ok((team_id, membership_id)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_targets_pass_and_resource_uris_are_normalised() {
        // Act + Assert
        assert_eq!(validate_target("files", TargetKind::All, "*").unwrap(), "*");
        assert_eq!(
            validate_target("files", TargetKind::Tool, "read").unwrap(),
            "read"
        );
        assert_eq!(
            validate_target("docs", TargetKind::Prompt, "summarise").unwrap(),
            "summarise"
        );
        assert_eq!(
            validate_target("docs", TargetKind::Resource, "*").unwrap(),
            "*"
        );
        assert_eq!(
            validate_target("docs", TargetKind::Resource, "x://Host/a%7Eb").unwrap(),
            "x://host/a~b"
        );
        assert_eq!(
            validate_target("docs", TargetKind::Resource, "file:///docs/").unwrap(),
            "file:///docs/"
        );
    }

    #[test]
    fn invalid_server_slugs_and_sentinels_are_refused() {
        for slug in ["", "*", "other", "none", "Bad", "1abc", "a b"] {
            // Act
            let err = validate_target(slug, TargetKind::Tool, "read").unwrap_err();

            // Assert
            assert!(
                matches!(err, AdminError::Invalid { ref constraint } if constraint == "allowlist_grants_server_slug"),
                "{slug:?}: {err:?}"
            );
        }
    }

    #[test]
    fn invalid_resource_uris_are_refused_with_rule_name_and_no_echo() {
        let cases = [
            ("file:///docs/../secrets", "mcp_resource_uri_dot_segment"),
            (
                "file:///docs/%252e%252e/secrets",
                "mcp_resource_uri_double_encoding",
            ),
            (
                "file:///docs/..%2fsecrets",
                "mcp_resource_uri_encoded_slash",
            ),
            ("file:///docs//etc/passwd", "mcp_resource_uri_empty_segment"),
            (
                "file:///docs/..%00/secrets",
                "mcp_resource_uri_disallowed_encoding",
            ),
            ("x://", "mcp_resource_uri_unreadable"),
        ];

        for (uri, expected_constraint) in cases {
            // Act
            let err = validate_target("docs", TargetKind::Resource, uri).unwrap_err();

            // Assert
            assert!(
                matches!(err, AdminError::Invalid { ref constraint } if constraint == expected_constraint),
                "{uri}: {err:?}"
            );
            assert!(!err.to_string().contains(uri), "echoed uri: {err}");
        }
    }

    #[test]
    fn all_kind_requires_star_and_control_characters_are_refused() {
        // Act + Assert
        assert!(matches!(
            validate_target("files", TargetKind::All, "read"),
            Err(AdminError::Invalid { constraint }) if constraint == "allowlist_grants_mcp_target_shape"
        ));
        assert!(matches!(
            validate_target("files", TargetKind::Tool, "read\nwrite"),
            Err(AdminError::Invalid { constraint }) if constraint == "allowlist_grants_target_name_control"
        ));
        assert!(matches!(
            validate_target("files", TargetKind::Tool, " read "),
            Err(AdminError::Invalid { constraint }) if constraint == "allowlist_grants_target_name_bounded"
        ));
    }
}
