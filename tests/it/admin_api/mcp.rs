//! MCP admin API integration tests (milestone 17 slice 2, behind `--features mcp`):
//! declared server listing, allowlist grant CRUD, audit rows, and `NOTIFY garmr_control`.

use std::{sync::Arc, time::Duration};

use axum::{Router, http::StatusCode};
use garmr::{
    admin_api::{AdminState, build_admin_app},
    config::{McpServerConfig, Secret},
    control::{ControlCache, ControlSnapshot},
    mcp::McpServers,
};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgListener};
use url::Url;
use uuid::Uuid;

use crate::admin_api::fixtures::{TOKEN, admin, call, call_as, catalog, tenant};

fn admin_with_mcp(pool: &PgPool, servers: McpServers) -> Router {
    let cache = Arc::new(ControlCache::new(ControlSnapshot::new([])));
    let state = AdminState::new(pool.clone(), &Secret::new(TOKEN), cache, catalog())
        .with_mcp_servers(servers);
    build_admin_app(state)
}

async fn audit_rows(app: &Router) -> Vec<Value> {
    let reply = call(app, "GET", "/admin/v1/audit?limit=500", None).await;
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    reply.body["data"].as_array().expect("audit array").clone()
}

#[sqlx::test]
async fn declared_servers_are_listed_with_path_prices_and_trusted_and_never_url_or_credential(
    pool: PgPool,
) {
    // Arrange
    let secret_value = "mcp-top-secret-token-987654321";
    let configs = vec![
        McpServerConfig {
            slug: "files".to_owned(),
            base_url: Url::parse("https://files-upstream.internal:9443/mcp").unwrap(),
            credential: Some(Secret::new(secret_value)),
            trusted: true,
            allowed_origins: vec!["https://app.example".to_owned()],
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(600),
            price_per_call: None,
            prices: Default::default(),
        },
        McpServerConfig {
            slug: "search".to_owned(),
            base_url: Url::parse("http://127.0.0.1:9001/mcp").unwrap(),
            credential: None,
            trusted: false,
            allowed_origins: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(600),
            price_per_call: None,
            prices: Default::default(),
        },
    ];
    let servers = McpServers::from_config(&configs).unwrap();
    let app = admin_with_mcp(&pool, servers);

    // Act
    let reply = call(&app, "GET", "/admin/v1/mcp/servers", None).await;

    // Assert
    assert_eq!(reply.status, StatusCode::OK, "{reply:?}");
    let raw = reply.body.to_string();
    assert!(!raw.contains(secret_value), "leaked credential: {raw}");
    assert!(
        !raw.contains("files-upstream.internal"),
        "leaked upstream host: {raw}"
    );
    assert!(!raw.contains("127.0.0.1:9001"), "leaked base_url: {raw}");
    assert!(!raw.contains("base_url"), "must not expose base_url: {raw}");
    assert!(
        !raw.contains("credential"),
        "must not expose credential: {raw}"
    );

    let data = reply.body["data"].as_array().expect("data array");
    assert_eq!(data.len(), 2);
    assert_eq!(
        data[0],
        json!({
            "slug": "files",
            "path": "/mcp/files",
            "trusted": true,
            "prices": {
                "per_call_micros": null,
                "per_call_usd": null,
                "tools": {}
            }
        })
    );
    assert_eq!(
        data[1],
        json!({
            "slug": "search",
            "path": "/mcp/search",
            "trusted": false,
            "prices": {
                "per_call_micros": null,
                "per_call_usd": null,
                "tools": {}
            }
        })
    );
}

#[sqlx::test]
async fn grants_can_be_created_listed_filtered_and_revoked_with_one_audit_row_each(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let members = call(
        &app,
        "GET",
        &format!("/admin/v1/orgs/{}/members", t.org),
        None,
    )
    .await;
    let member_id = members.body["data"][0]["id"]
        .as_str()
        .expect("member id")
        .to_owned();
    let key_reply = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", t.membership),
        Some(json!({"label": "laptop"})),
    )
    .await;
    assert_eq!(key_reply.status, StatusCode::CREATED, "{key_reply:?}");
    let key_id = key_reply.body["key"]["id"]
        .as_str()
        .expect("key id")
        .to_owned();
    let audit_before = audit_rows(&app).await.len();

    // Act: create one grant at each of the four principal levels.
    let org_grant = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "org",
            "server": "files",
            "kind": "all",
            "name": "*"
        })),
    )
    .await;
    let team_grant = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "team",
            "team_id": t.team,
            "server": "files",
            "kind": "tool",
            "name": "read"
        })),
    )
    .await;
    let member_grant = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "member",
            "member_id": member_id,
            "server": "docs",
            "kind": "resource",
            "name": "x://Host/a%7Eb"
        })),
    )
    .await;
    let key_grant = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "key",
            "key_id": key_id,
            "server": "docs",
            "kind": "prompt",
            "name": "summarise"
        })),
    )
    .await;

    // Assert: created responses use public vocabulary and normalise resource URIs.
    assert_eq!(org_grant.status, StatusCode::CREATED, "{org_grant:?}");
    assert_eq!(team_grant.status, StatusCode::CREATED, "{team_grant:?}");
    assert_eq!(member_grant.status, StatusCode::CREATED, "{member_grant:?}");
    assert_eq!(key_grant.status, StatusCode::CREATED, "{key_grant:?}");

    assert_eq!(member_grant.body["member_id"], member_id);
    assert!(member_grant.body.get("developer_id").is_none());
    assert_eq!(member_grant.body["name"], "x://host/a~b");
    assert_eq!(key_grant.body["key_id"], key_id);
    assert_eq!(key_grant.body["membership_id"], t.membership);
    assert_eq!(key_grant.body["team_id"], t.team);
    assert_eq!(org_grant.body["created_by"], "bootstrap-admin");
    assert!(org_grant.body["revoked_at"].is_null());

    // Assert: each creation wrote exactly one audit row with public vocabulary.
    let audit_after_create = audit_rows(&app).await;
    assert_eq!(audit_after_create.len(), audit_before + 4);
    let member_audit = &audit_after_create[audit_before + 2];
    assert_eq!(member_audit["action"], "allowlist_grant.create");
    assert_eq!(member_audit["entity_kind"], "allowlist_grant");
    assert_eq!(member_audit["changed_by"], "bootstrap-admin");
    assert_eq!(member_audit["after"]["member_id"], member_id);
    assert!(member_audit["after"].get("developer_id").is_none());

    // Act + Assert: list all active grants, paginate, and filter.
    let listed = call(&app, "GET", "/admin/v1/mcp/grants", None).await;
    assert_eq!(listed.status, StatusCode::OK, "{listed:?}");
    assert_eq!(listed.body["data"].as_array().unwrap().len(), 4);

    let page1 = call(&app, "GET", "/admin/v1/mcp/grants?limit=2", None).await;
    assert_eq!(page1.status, StatusCode::OK, "{page1:?}");
    assert_eq!(page1.body["data"].as_array().unwrap().len(), 2);
    let cursor = page1.body["next_after"].as_str().expect("next_after");
    let page2 = call(
        &app,
        "GET",
        &format!("/admin/v1/mcp/grants?limit=2&after={cursor}"),
        None,
    )
    .await;
    assert_eq!(page2.status, StatusCode::OK, "{page2:?}");
    assert_eq!(page2.body["data"].as_array().unwrap().len(), 2);

    let by_server = call(&app, "GET", "/admin/v1/mcp/grants?server=docs", None).await;
    assert_eq!(by_server.status, StatusCode::OK, "{by_server:?}");
    assert_eq!(by_server.body["data"].as_array().unwrap().len(), 2);

    let by_level = call(
        &app,
        "GET",
        &format!("/admin/v1/mcp/grants?org_id={}&principal_level=team", t.org),
        None,
    )
    .await;
    assert_eq!(by_level.status, StatusCode::OK, "{by_level:?}");
    assert_eq!(by_level.body["data"].as_array().unwrap().len(), 1);
    assert_eq!(by_level.body["data"][0]["id"], team_grant.body["id"]);

    // Act: revoke the team grant.
    let team_grant_id = team_grant.id();
    let revoked = call(
        &app,
        "DELETE",
        &format!("/admin/v1/mcp/grants/{team_grant_id}"),
        None,
    )
    .await;

    // Assert: revocation returns 200, writes one audit row, and hides it from default list.
    assert_eq!(revoked.status, StatusCode::OK, "{revoked:?}");
    assert_eq!(revoked.body["id"], team_grant_id);
    assert!(revoked.body["revoked_at"].is_string());
    assert_eq!(revoked.body["revoked_by"], "bootstrap-admin");

    let audit_after_revoke = audit_rows(&app).await;
    assert_eq!(audit_after_revoke.len(), audit_before + 5);
    let revoke_audit = audit_after_revoke.last().unwrap();
    assert_eq!(revoke_audit["action"], "allowlist_grant.revoke");
    assert_eq!(revoke_audit["entity_kind"], "allowlist_grant");
    assert!(revoke_audit["before"]["revoked_at"].is_null());
    assert!(revoke_audit["after"]["revoked_at"].is_string());

    let active_after = call(&app, "GET", "/admin/v1/mcp/grants", None).await;
    assert_eq!(active_after.body["data"].as_array().unwrap().len(), 3);

    let all_after = call(
        &app,
        "GET",
        "/admin/v1/mcp/grants?include_revoked=true",
        None,
    )
    .await;
    assert_eq!(all_after.body["data"].as_array().unwrap().len(), 4);

    // Re-revoking is 409 inactive and writes no audit row.
    let second_revoke = call(
        &app,
        "DELETE",
        &format!("/admin/v1/mcp/grants/{team_grant_id}"),
        None,
    )
    .await;
    assert_eq!(second_revoke.status, StatusCode::CONFLICT);
    assert_eq!(second_revoke.kind(), "inactive");
    assert_eq!(audit_rows(&app).await.len(), audit_before + 5);

    // Re-granting the same target after revocation succeeds with a new id.
    let regranted = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "team",
            "team_id": t.team,
            "server": "files",
            "kind": "tool",
            "name": "read"
        })),
    )
    .await;
    assert_eq!(regranted.status, StatusCode::CREATED, "{regranted:?}");
    assert_ne!(regranted.id(), team_grant_id);
}

#[sqlx::test]
async fn duplicate_active_grant_including_equivalent_resource_uri_is_conflict(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let first = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "org",
            "server": "docs",
            "kind": "resource",
            "name": "x://Host/a%7Eb"
        })),
    )
    .await;
    assert_eq!(first.status, StatusCode::CREATED, "{first:?}");
    let audit_before = audit_rows(&app).await.len();

    // Act: equivalent URI spelling normalises to the same active grant.
    let dup = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "org",
            "server": "docs",
            "kind": "resource",
            "name": "x://host/a~b"
        })),
    )
    .await;

    // Assert
    assert_eq!(dup.status, StatusCode::CONFLICT, "{dup:?}");
    assert_eq!(dup.kind(), "conflict");
    assert_eq!(audit_rows(&app).await.len(), audit_before);
}

#[sqlx::test]
async fn invalid_resource_uris_and_target_shapes_are_refused_without_echoing_input(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let audit_before = audit_rows(&app).await.len();

    let bad_cases = [
        (
            "dot segment",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "server": "docs",
                "kind": "resource",
                "name": "file:///docs/../secrets"
            }),
            "secrets",
        ),
        (
            "double encoding",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "server": "docs",
                "kind": "resource",
                "name": "file:///docs/%252e%252e/secrets"
            }),
            "secrets",
        ),
        (
            "encoded slash",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "server": "docs",
                "kind": "resource",
                "name": "file:///docs/..%2fsecrets"
            }),
            "secrets",
        ),
        (
            "empty segment",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "server": "docs",
                "kind": "resource",
                "name": "file:///docs//etc/passwd"
            }),
            "passwd",
        ),
        (
            "unreadable empty resource",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "server": "docs",
                "kind": "resource",
                "name": "x://"
            }),
            "x://",
        ),
        (
            "all kind requires star",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "server": "files",
                "kind": "all",
                "name": "read"
            }),
            "read",
        ),
        (
            "sentinel server slug other",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "server": "other",
                "kind": "tool",
                "name": "read"
            }),
            "other",
        ),
        (
            "invalid server slug",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "server": "Bad Server!",
                "kind": "tool",
                "name": "read"
            }),
            "Bad Server!",
        ),
        (
            "mismatched principal id for org level",
            json!({
                "org_id": t.org,
                "principal_level": "org",
                "team_id": t.team,
                "server": "files",
                "kind": "all",
                "name": "*"
            }),
            &t.team,
        ),
    ];

    for (label, body, forbidden_echo) in bad_cases {
        // Act
        let reply = call(&app, "POST", "/admin/v1/mcp/grants", Some(body)).await;

        // Assert
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{label}: {reply:?}");
        assert_eq!(reply.kind(), "invalid_request", "{label}: {reply:?}");
        assert!(
            !reply.message().contains(forbidden_echo),
            "{label}: message echoed input: {}",
            reply.message()
        );
    }

    assert_eq!(audit_rows(&app).await.len(), audit_before);
}

#[sqlx::test]
async fn grants_refuse_inactive_or_missing_principals_and_unknown_revocations(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let key_reply = call(
        &app,
        "POST",
        &format!("/admin/v1/memberships/{}/keys", t.membership),
        Some(json!({"label": "revoked-key"})),
    )
    .await;
    let key_id = key_reply.body["key"]["id"].as_str().unwrap().to_owned();
    let revoke_key = call(
        &app,
        "POST",
        &format!("/admin/v1/keys/{key_id}/revoke"),
        None,
    )
    .await;
    assert_eq!(revoke_key.status, StatusCode::OK);

    // Act + Assert: revoked key refused with 409 inactive.
    let on_revoked_key = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "key",
            "key_id": key_id,
            "server": "files",
            "kind": "tool",
            "name": "read"
        })),
    )
    .await;
    assert_eq!(
        on_revoked_key.status,
        StatusCode::CONFLICT,
        "{on_revoked_key:?}"
    );
    assert_eq!(on_revoked_key.kind(), "inactive");

    // Archive org -> org grant refused with 409 inactive.
    let archived = call(
        &app,
        "PATCH",
        &format!("/admin/v1/orgs/{}", t.org),
        Some(json!({"archived": true})),
    )
    .await;
    assert_eq!(archived.status, StatusCode::OK);

    let on_archived_org = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "org",
            "server": "files",
            "kind": "all",
            "name": "*"
        })),
    )
    .await;
    assert_eq!(
        on_archived_org.status,
        StatusCode::CONFLICT,
        "{on_archived_org:?}"
    );
    assert_eq!(on_archived_org.kind(), "inactive");

    // Unknown grant revocation -> 404 not_found.
    let missing = call(
        &app,
        "DELETE",
        &format!("/admin/v1/mcp/grants/{}", Uuid::new_v4()),
        None,
    )
    .await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND, "{missing:?}");
    assert_eq!(missing.kind(), "not_found");
}

#[sqlx::test]
async fn admin_key_caller_can_manage_mcp_grants_and_is_recorded_in_audit(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let issued = call(
        &app,
        "POST",
        "/admin/v1/admin-keys",
        Some(json!({"name": "mcp-operator"})),
    )
    .await;
    assert_eq!(issued.status, StatusCode::CREATED, "{issued:?}");
    let admin_secret = issued.body["secret"].as_str().expect("secret");

    // Act
    let servers = call_as(&app, admin_secret, "GET", "/admin/v1/mcp/servers", None).await;
    let created = call_as(
        &app,
        admin_secret,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "org",
            "server": "files",
            "kind": "all",
            "name": "*"
        })),
    )
    .await;
    let grant_id = created.id();
    let revoked = call_as(
        &app,
        admin_secret,
        "DELETE",
        &format!("/admin/v1/mcp/grants/{grant_id}"),
        None,
    )
    .await;

    // Assert
    assert_eq!(servers.status, StatusCode::OK, "{servers:?}");
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");
    assert_eq!(created.body["created_by"], "admin-key:mcp-operator");
    assert_eq!(revoked.status, StatusCode::OK, "{revoked:?}");
    assert_eq!(revoked.body["revoked_by"], "admin-key:mcp-operator");

    let audits = audit_rows(&app).await;
    let last_two = &audits[audits.len() - 2..];
    assert_eq!(last_two[0]["changed_by"], "admin-key:mcp-operator");
    assert_eq!(last_two[0]["action"], "allowlist_grant.create");
    assert_eq!(last_two[1]["changed_by"], "admin-key:mcp-operator");
    assert_eq!(last_two[1]["action"], "allowlist_grant.revoke");
}

#[sqlx::test]
async fn creating_and_revoking_a_grant_notifies_garmr_control(pool: PgPool) {
    // Arrange
    let app = admin(&pool);
    let t = tenant(&app).await;
    let mut listener = PgListener::connect_with(&pool).await.expect("listener");
    listener.listen("garmr_control").await.expect("listen");

    // Act: create grant
    let created = call(
        &app,
        "POST",
        "/admin/v1/mcp/grants",
        Some(json!({
            "org_id": t.org,
            "principal_level": "org",
            "server": "files",
            "kind": "all",
            "name": "*"
        })),
    )
    .await;
    assert_eq!(created.status, StatusCode::CREATED, "{created:?}");

    let create_notice = tokio::time::timeout(Duration::from_secs(5), listener.recv())
        .await
        .expect("create notice within 5s")
        .expect("recv");

    // Act: revoke grant
    let grant_id = created.id();
    let revoked = call(
        &app,
        "DELETE",
        &format!("/admin/v1/mcp/grants/{grant_id}"),
        None,
    )
    .await;
    assert_eq!(revoked.status, StatusCode::OK, "{revoked:?}");

    let revoke_notice = tokio::time::timeout(Duration::from_secs(5), listener.recv())
        .await
        .expect("revoke notice within 5s")
        .expect("recv");

    // Assert
    assert_eq!(create_notice.payload(), "allowlist_grants");
    assert_eq!(revoke_notice.payload(), "allowlist_grants");
}
