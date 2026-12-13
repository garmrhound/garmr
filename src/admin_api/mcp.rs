//! Admin HTTP routes for MCP declared servers and allowlist grants
//! (milestone 17 slice 2, behind `--features mcp`):
//! - `GET /admin/v1/mcp/servers`
//! - `GET /admin/v1/mcp/grants`
//! - `POST /admin/v1/mcp/grants`
//! - `DELETE /admin/v1/mcp/grants/{id}`

use std::collections::BTreeMap;

use axum::{
    Extension, Json,
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    AdminCaller, AdminState, change,
    error::ApiError,
    extract::{Body, DEFAULT_PAGE, Id, Listed},
};
use crate::{
    admin::{
        mcp_grants::{self, GrantPrincipal, McpGrant, McpGrantFilter, NewMcpGrant},
        queries::Page,
    },
    mcp::{
        McpServer,
        grants::{PrincipalLevel, TargetKind},
    },
    request_id::RequestId,
};

type Created<T> = (StatusCode, Json<T>);

/// Read-only list of declared MCP servers (`GET /admin/v1/mcp/servers`).
#[derive(Debug, Serialize)]
pub struct McpServerList {
    data: Vec<McpServerView>,
}

/// Public view of one declared MCP server: slug, gateway path, prices and
/// trusted flag. Deliberately omits `base_url` and `credential`.
#[derive(Debug, Serialize)]
struct McpServerView {
    slug: String,
    path: String,
    trusted: bool,
    prices: McpServerPricesView,
}

/// Per-call and per-tool prices for a declared MCP server. Slice 3 reads
/// configured prices; in slice 2 every server reports no prices.
#[derive(Debug, Default, Serialize)]
struct McpServerPricesView {
    per_call_micros: Option<i64>,
    per_call_usd: Option<String>,
    tools: BTreeMap<String, McpToolPriceView>,
}

/// One tool's per-call price in micros and decimal USD.
#[derive(Debug, Serialize)]
struct McpToolPriceView {
    per_call_micros: i64,
    per_call_usd: String,
}

impl From<&McpServer> for McpServerView {
    fn from(server: &McpServer) -> Self {
        Self {
            slug: server.slug().to_owned(),
            path: format!("/mcp/{}", server.slug()),
            trusted: server.is_trusted(),
            prices: McpServerPricesView::default(),
        }
    }
}

/// `GET /admin/v1/mcp/servers`: returns every declared MCP server's slug,
/// gateway path, prices and trusted flag. Never exposes credentials or base
/// URLs.
pub async fn list_servers(State(state): State<AdminState>) -> Json<McpServerList> {
    let data = state.mcp_servers.iter().map(McpServerView::from).collect();
    Json(McpServerList { data })
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PrincipalLevelInput {
    Org,
    Team,
    Member,
    Key,
}

impl From<PrincipalLevelInput> for PrincipalLevel {
    fn from(input: PrincipalLevelInput) -> Self {
        match input {
            PrincipalLevelInput::Org => Self::Org,
            PrincipalLevelInput::Team => Self::Team,
            PrincipalLevelInput::Member => Self::Member,
            PrincipalLevelInput::Key => Self::Key,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum TargetKindInput {
    All,
    Tool,
    Resource,
    Prompt,
}

impl From<TargetKindInput> for TargetKind {
    fn from(input: TargetKindInput) -> Self {
        match input {
            TargetKindInput::All => Self::All,
            TargetKindInput::Tool => Self::Tool,
            TargetKindInput::Resource => Self::Resource,
            TargetKindInput::Prompt => Self::Prompt,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMcpGrantBody {
    org_id: Uuid,
    principal_level: PrincipalLevelInput,
    team_id: Option<Uuid>,
    member_id: Option<Uuid>,
    key_id: Option<Uuid>,
    server: String,
    kind: TargetKindInput,
    name: String,
}

fn principal_of(body: &NewMcpGrantBody) -> Result<GrantPrincipal, ApiError> {
    match (
        body.principal_level,
        body.team_id,
        body.member_id,
        body.key_id,
    ) {
        (PrincipalLevelInput::Org, None, None, None) => Ok(GrantPrincipal::Org),
        (PrincipalLevelInput::Team, Some(team_id), None, None) => Ok(GrantPrincipal::Team(team_id)),
        (PrincipalLevelInput::Member, None, Some(member_id), None) => {
            Ok(GrantPrincipal::Member(member_id))
        }
        (PrincipalLevelInput::Key, None, None, Some(key_id)) => Ok(GrantPrincipal::Key(key_id)),
        _ => Err(ApiError::bad_request(
            "principal_level org takes no ids; team takes team_id; member takes member_id; \
             key takes key_id",
        )),
    }
}

/// Public API view of an MCP allowlist grant (uses `member_id` rather than the
/// schema's `developer_id`).
#[derive(Debug, Serialize)]
pub struct McpGrantView {
    pub id: Uuid,
    pub org_id: Uuid,
    pub principal_level: String,
    pub team_id: Option<Uuid>,
    pub member_id: Option<Uuid>,
    pub membership_id: Option<Uuid>,
    pub key_id: Option<Uuid>,
    pub server: String,
    pub kind: String,
    pub name: String,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    pub created_by: String,
    #[serde(with = "time::serde::rfc3339::option")]
    pub revoked_at: Option<OffsetDateTime>,
    pub revoked_by: Option<String>,
}

impl From<McpGrant> for McpGrantView {
    fn from(grant: McpGrant) -> Self {
        Self {
            id: grant.id,
            org_id: grant.org_id,
            principal_level: grant.principal_level,
            team_id: grant.team_id,
            member_id: grant.developer_id,
            membership_id: grant.membership_id,
            key_id: grant.key_id,
            server: grant.server_slug,
            kind: grant.target_kind,
            name: grant.target_name,
            created_at: grant.created_at,
            created_by: grant.created_by,
            revoked_at: grant.revoked_at,
            revoked_by: grant.revoked_by,
        }
    }
}

/// `POST /admin/v1/mcp/grants`: creates one audited MCP allowlist grant.
pub async fn create_grant(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Body(body): Body<NewMcpGrantBody>,
) -> Result<Created<McpGrantView>, ApiError> {
    let principal = principal_of(&body)?;
    let new = NewMcpGrant {
        org_id: body.org_id,
        principal,
        server: body.server,
        kind: body.kind.into(),
        name: body.name,
    };
    let mut conn = state.conn().await?;
    let grant = mcp_grants::create_mcp_grant(&mut conn, &change(&caller, &id), &new).await?;
    Ok((StatusCode::CREATED, Json(McpGrantView::from(grant))))
}

/// Query parameters for `GET /admin/v1/mcp/grants`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListMcpGrantsParams {
    org_id: Option<Uuid>,
    principal_level: Option<PrincipalLevelInput>,
    server: Option<String>,
    include_revoked: Option<bool>,
    after: Option<Uuid>,
    limit: Option<u32>,
}

/// `GET /admin/v1/mcp/grants`: lists MCP allowlist grants, paged by `id`.
pub async fn list_grants(
    State(state): State<AdminState>,
    params: Result<Query<ListMcpGrantsParams>, QueryRejection>,
) -> Result<Json<Listed<McpGrantView, Uuid>>, ApiError> {
    let Query(params) = params.map_err(|_| {
        ApiError::bad_request(
            "the query string is not valid: use org_id, principal_level, server, \
             include_revoked, after and limit=1..500",
        )
    })?;
    let limit = params.limit.unwrap_or(DEFAULT_PAGE);
    let page = Page::new(params.after, limit)
        .ok_or_else(|| ApiError::bad_request("limit must be from 1 to 500"))?;
    let filter = McpGrantFilter {
        org_id: params.org_id,
        principal_level: params.principal_level.map(Into::into),
        server: params.server,
        include_revoked: params.include_revoked.unwrap_or(false),
    };
    let mut conn = state.conn().await?;
    let grants = mcp_grants::list_mcp_grants(&mut conn, &filter, params.after, limit).await?;
    let views: Vec<McpGrantView> = grants.into_iter().map(McpGrantView::from).collect();
    Ok(Json(Listed::new(views, page, |grant| grant.id)))
}

/// `DELETE /admin/v1/mcp/grants/{id}`: revokes one MCP allowlist grant.
pub async fn revoke_grant(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(grant_id): Id<Uuid>,
) -> Result<Json<McpGrantView>, ApiError> {
    let mut conn = state.conn().await?;
    let grant = mcp_grants::revoke_mcp_grant(&mut conn, &change(&caller, &id), grant_id).await?;
    Ok(Json(McpGrantView::from(grant)))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use url::Url;

    use super::*;
    use crate::{
        config::{McpServerConfig, Secret},
        mcp::McpServers,
    };

    #[test]
    fn server_view_never_serialises_base_url_or_credential() {
        // Arrange
        let configs = vec![McpServerConfig {
            slug: "files".to_owned(),
            base_url: Url::parse("https://secret-host.internal:8443/mcp").unwrap(),
            credential: Some(Secret::new("super-secret-upstream-token")),
            trusted: true,
            allowed_origins: vec!["https://app.example".to_owned()],
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(600),
            price_per_call: None,
            prices: Default::default(),
        }];
        let servers = McpServers::from_config(&configs).unwrap();
        let view = McpServerView::from(servers.get("files").unwrap());

        // Act
        let json = serde_json::to_string(&view).unwrap();

        // Assert
        assert!(!json.contains("secret-host.internal"), "{json}");
        assert!(!json.contains("super-secret-upstream-token"), "{json}");
        assert!(!json.contains("base_url"), "{json}");
        assert!(!json.contains("credential"), "{json}");
        assert!(json.contains("\"slug\":\"files\""), "{json}");
        assert!(json.contains("\"path\":\"/mcp/files\""), "{json}");
        assert!(json.contains("\"trusted\":true"), "{json}");
    }
}
