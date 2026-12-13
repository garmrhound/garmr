//! Loads active MCP allowlist grants from `allowlist_grants` into the control
//! snapshot (milestone 17 slice 2, behind `--features mcp`).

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

/// Active (unrevoked) MCP grants belonging to live orgs. Uses the partial
/// index `allowlist_grants_by_org_active` and filters `target_domain = 'mcp'`
/// so future milestone 6a `'model'` rows are ignored here.
const ACTIVE_MCP_GRANTS: &str = "
    SELECT g.id, g.org_id, g.principal_level, g.team_id, g.developer_id, g.key_id,
           g.server_slug::text AS server_slug, g.target_kind, g.target_name
    FROM allowlist_grants g
    JOIN orgs o ON o.id = g.org_id
    WHERE o.archived_at IS NULL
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

/// A row the schema or ingress validation should have refused: the reload
/// fails, and the gateway keeps its last snapshot. Never echoes row values.
fn undecodable(what: &'static str) -> sqlx::Error {
    sqlx::Error::Decode(what.into())
}

fn decode_row(row: GrantRow) -> Result<(GrantPrincipal, Uuid, Target), sqlx::Error> {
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
            return Err(undecodable(
                "an allowlist grant's principal does not match its level",
            ));
        }
    };

    let Some(server) = row.server_slug else {
        return Err(undecodable("an MCP allowlist grant is missing server_slug"));
    };
    if !provider::is_valid(&server) || matches!(server.as_str(), "other" | "none") {
        return Err(undecodable(
            "an MCP allowlist grant has an invalid server_slug",
        ));
    }

    let kind = match row.target_kind.as_str() {
        "tool" => TargetKind::Tool,
        "resource" => TargetKind::Resource,
        "prompt" => TargetKind::Prompt,
        "all" => TargetKind::All,
        _ => return Err(undecodable("an unknown MCP allowlist target kind")),
    };

    let name = if kind == TargetKind::Resource && row.target_name != "*" {
        ResourceGrant::parse(&row.target_name)
            .map_err(|_| undecodable("an MCP resource grant has a refused URI"))?
            .normalised()
            .to_owned()
    } else {
        row.target_name
    };

    let target = McpTarget::new(server, kind, name);
    if !target.is_valid() {
        return Err(undecodable("a malformed MCP allowlist target"));
    }

    Ok((principal, row.id, Target::Mcp(target)))
}

/// Loads every active MCP allowlist grant for live orgs into [`McpGrants`].
pub(super) async fn load(conn: &mut PgConnection) -> Result<McpGrants, sqlx::Error> {
    let rows: Vec<GrantRow> = sqlx::query_as(ACTIVE_MCP_GRANTS)
        .fetch_all(&mut *conn)
        .await?;
    let mut grants = McpGrants::new();
    for row in rows {
        let (principal, id, target) = decode_row(row)?;
        grants.push(principal, Some(id.to_string()), target);
    }
    Ok(grants)
}
