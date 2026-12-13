//! Loads active MCP allowlist grants from `allowlist_grants` into the control
//! snapshot (milestone 17 slice 2, behind `--features mcp`).

use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex, PoisonError},
};

use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    control::{GrantPrincipal, McpGrants},
    mcp::{
        grants::{McpTarget, Target, TargetKind},
        uri::ResourceGrant,
    },
    provider,
};

/// Active (unrevoked) MCP grants belonging to live principals (live org, and
/// when scoped to a team, member or key, live team, developer, membership and
/// active key). Uses the partial index `allowlist_grants_by_org_active` and
/// filters `target_domain = 'mcp'` so future milestone 6a `'model'` rows are
/// ignored here.
const ACTIVE_MCP_GRANTS: &str = "
    SELECT g.id, g.org_id, g.principal_level, g.team_id, g.developer_id, g.key_id,
           g.server_slug::text AS server_slug, g.target_kind, g.target_name
    FROM allowlist_grants g
    JOIN orgs o ON o.id = g.org_id
    LEFT JOIN teams t ON t.id = g.team_id
    LEFT JOIN developers d ON d.id = g.developer_id
    LEFT JOIN memberships m ON m.id = g.membership_id
    LEFT JOIN developers md ON md.id = m.developer_id
    LEFT JOIN keys k ON k.id = g.key_id
    WHERE o.archived_at IS NULL
      AND (g.team_id IS NULL OR t.archived_at IS NULL)
      AND (g.developer_id IS NULL OR d.archived_at IS NULL)
      AND (g.membership_id IS NULL OR (m.removed_at IS NULL AND md.archived_at IS NULL))
      AND (g.key_id IS NULL OR k.status = 'active')
      AND g.revoked_at IS NULL
      AND g.target_domain = 'mcp'";

#[derive(sqlx::FromRow)]
struct GrantRow {
    id: Uuid,
    org_id: Uuid,
    principal_level: String,
    team_id: Option<Uuid>,
    developer_id: Option<Uuid>,
    key_id: Option<Uuid>,
    server_slug: Option<String>,
    target_kind: String,
    target_name: String,
}

/// Grant IDs already warned about, so reloads do not repeat the same warning.
/// Bounded by the refused rows in `allowlist_grants`.
static WARNED_GRANTS: LazyLock<Mutex<HashSet<Uuid>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

/// Returns `true` the first time `id` is recorded in `seen`.
fn first_seen(seen: &mut HashSet<Uuid>, id: Uuid) -> bool {
    seen.insert(id)
}

/// Logs a warning once per process for a refused stored grant, naming only the
/// grant ID and static reason (never any row value).
fn warn_refused_grant(id: Uuid, reason: &'static str) {
    let mut warned = WARNED_GRANTS.lock().unwrap_or_else(PoisonError::into_inner);
    if first_seen(&mut warned, id) {
        tracing::warn!(
            grant_id = %id,
            reason,
            "stored MCP allowlist grant refused by parser; loaded as a never-matching entry so \
             its level still narrows"
        );
    }
}

/// A target on `server` that never matches any request (`TargetKind::All` with
/// an empty name) while still occupying its `(level, server)` bucket so lower
/// levels continue to narrow the org ceiling instead of widening access.
fn never_matching_target(server: String) -> Target {
    Target::Mcp(McpTarget::new(server, TargetKind::All, ""))
}

enum DecodedRow {
    Valid {
        principal: GrantPrincipal,
        id: Uuid,
        target: Target,
    },
    /// Valid `(principal, server)` with a refused target: loaded as a
    /// never-matching entry so its level still narrows.
    RefusedNarrowing {
        principal: GrantPrincipal,
        id: Uuid,
        target: Target,
        reason: &'static str,
    },
    /// Corrupt principal or server slug (impossible under schema constraints):
    /// no valid level/server to narrow, so warn once, count, and skip.
    Unusable { id: Uuid, reason: &'static str },
}

fn decode_row(row: GrantRow) -> DecodedRow {
    let id = row.id;
    let principal = match (
        row.principal_level.as_str(),
        row.team_id,
        row.developer_id,
        row.key_id,
    ) {
        ("org", None, None, None) => GrantPrincipal::Org { org_id: row.org_id },
        ("team", Some(team_id), None, None) => GrantPrincipal::Team {
            org_id: row.org_id,
            team_id,
        },
        ("member", None, Some(developer_id), None) => GrantPrincipal::Member {
            org_id: row.org_id,
            developer_id,
        },
        ("key", Some(_), None, Some(key_id)) => GrantPrincipal::Key {
            org_id: row.org_id,
            key_id,
        },
        _ => {
            return DecodedRow::Unusable {
                id,
                reason: "principal does not match level",
            };
        }
    };

    let Some(server) = row.server_slug else {
        return DecodedRow::Unusable {
            id,
            reason: "missing server_slug",
        };
    };
    if !provider::is_valid(&server) || matches!(server.as_str(), "other" | "none") {
        return DecodedRow::Unusable {
            id,
            reason: "invalid server_slug",
        };
    }

    let kind = match row.target_kind.as_str() {
        "tool" => TargetKind::Tool,
        "resource" => TargetKind::Resource,
        "prompt" => TargetKind::Prompt,
        "all" => TargetKind::All,
        _ => {
            return DecodedRow::RefusedNarrowing {
                principal,
                id,
                target: never_matching_target(server),
                reason: "unknown target_kind",
            };
        }
    };

    let name = match kind {
        TargetKind::Resource if row.target_name != "*" => {
            let Ok(parsed) = ResourceGrant::parse(&row.target_name) else {
                return DecodedRow::RefusedNarrowing {
                    principal,
                    id,
                    target: never_matching_target(server),
                    reason: "resource URI refused by parser",
                };
            };
            parsed.normalised().to_owned()
        }
        TargetKind::Tool | TargetKind::Prompt
            if row.target_name.bytes().any(|byte| byte.is_ascii_control()) =>
        {
            return DecodedRow::RefusedNarrowing {
                principal,
                id,
                target: never_matching_target(server),
                reason: "target name contains control characters",
            };
        }
        _ => row.target_name,
    };

    let target = McpTarget::new(server.clone(), kind, name);
    if !target.is_valid() {
        return DecodedRow::RefusedNarrowing {
            principal,
            id,
            target: never_matching_target(server),
            reason: "malformed target",
        };
    }

    DecodedRow::Valid {
        principal,
        id,
        target: Target::Mcp(target),
    }
}

/// Loads every active MCP allowlist grant for live principals into [`McpGrants`].
///
/// A row refused by Rust-side validation (for example a resource URI written
/// under an older parser rule) never fails the snapshot load: it is counted on
/// [`McpGrants::refused_rows`], logged once by grant ID (never echoing its
/// value), and kept as a never-matching entry on the same principal and server
/// so lower levels continue to narrow.
pub(super) async fn load(conn: &mut PgConnection) -> Result<McpGrants, sqlx::Error> {
    let rows: Vec<GrantRow> = sqlx::query_as(ACTIVE_MCP_GRANTS)
        .fetch_all(&mut *conn)
        .await?;
    let mut grants = McpGrants::new();
    for row in rows {
        match decode_row(row) {
            DecodedRow::Valid {
                principal,
                id,
                target,
            } => grants.push(principal, Some(id.to_string()), target),
            DecodedRow::RefusedNarrowing {
                principal,
                id,
                target,
                reason,
            } => {
                warn_refused_grant(id, reason);
                grants.record_refused();
                grants.push(principal, Some(id.to_string()), target);
            }
            DecodedRow::Unusable { id, reason } => {
                warn_refused_grant(id, reason);
                grants.record_refused();
            }
        }
    }
    Ok(grants)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_grant_is_warned_once_per_grant_id() {
        // Arrange
        let mut seen = HashSet::new();
        let first = Uuid::from_u128(1);
        let second = Uuid::from_u128(2);

        // Act + Assert
        assert!(first_seen(&mut seen, first));
        assert!(!first_seen(&mut seen, first));
        assert!(first_seen(&mut seen, second));
    }
}
