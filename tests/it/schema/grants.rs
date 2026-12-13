//! Allowlist grants (milestone 17 slice 2, shaped for 6a): every constraint,
//! foreign key, active-uniqueness rule, append-only/revocation trigger, and
//! control-plane `NOTIFY` enforced by Postgres itself.

use std::time::Duration;

use sqlx::{PgPool, postgres::PgListener};
use uuid::Uuid;

use crate::schema::fixtures::*;

#[allow(clippy::too_many_arguments)]
async fn insert_grant(
    pool: &PgPool,
    org_id: Uuid,
    principal_level: &str,
    team_id: Option<Uuid>,
    developer_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    key_id: Option<Uuid>,
    target_domain: &str,
    server_slug: Option<&str>,
    target_kind: &str,
    target_name: &str,
) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar(
        "INSERT INTO allowlist_grants (
             org_id, principal_level, team_id, developer_id, membership_id, key_id,
             target_domain, server_slug, target_kind, target_name, created_by
         ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, 'test')
         RETURNING id",
    )
    .bind(org_id)
    .bind(principal_level)
    .bind(team_id)
    .bind(developer_id)
    .bind(membership_id)
    .bind(key_id)
    .bind(target_domain)
    .bind(server_slug)
    .bind(target_kind)
    .bind(target_name)
    .fetch_one(pool)
    .await
}

#[sqlx::test]
async fn org_team_member_and_key_grants_can_be_stored(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act & Assert: one valid row at each of today's four principal levels.
    insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "all",
        "*",
    )
    .await
    .expect("org grant");
    insert_grant(
        &pool,
        t.org,
        "team",
        Some(t.team),
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await
    .expect("team grant");
    insert_grant(
        &pool,
        t.org,
        "member",
        None,
        Some(t.developer),
        None,
        None,
        "mcp",
        Some("docs"),
        "resource",
        "file:///docs/",
    )
    .await
    .expect("member grant");
    insert_grant(
        &pool,
        t.org,
        "key",
        Some(t.team),
        None,
        Some(t.membership),
        Some(t.key),
        "mcp",
        Some("docs"),
        "prompt",
        "summarise",
    )
    .await
    .expect("key grant");
}

#[sqlx::test]
async fn principal_level_must_be_known(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = insert_grant(
        &pool,
        t.org,
        "idp_group",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;

    // Assert
    assert_violates(
        result,
        CHECK,
        "allowlist_grants_principal_level_known",
        "unknown level",
    );
}

#[sqlx::test]
async fn principal_columns_must_match_principal_level(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act & Assert: org with a team_id, team without team_id, member without developer_id, key without membership_id.
    let org_with_team = insert_grant(
        &pool,
        t.org,
        "org",
        Some(t.team),
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "all",
        "*",
    )
    .await;
    assert_violates(
        org_with_team,
        CHECK,
        "allowlist_grants_principal_matches_level",
        "org with team",
    );

    let team_without_id = insert_grant(
        &pool,
        t.org,
        "team",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;
    assert_violates(
        team_without_id,
        CHECK,
        "allowlist_grants_principal_matches_level",
        "team without team_id",
    );

    let member_without_id = insert_grant(
        &pool,
        t.org,
        "member",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;
    assert_violates(
        member_without_id,
        CHECK,
        "allowlist_grants_principal_matches_level",
        "member without developer_id",
    );

    let key_without_membership = insert_grant(
        &pool,
        t.org,
        "key",
        Some(t.team),
        None,
        None,
        Some(t.key),
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;
    assert_violates(
        key_without_membership,
        CHECK,
        "allowlist_grants_principal_matches_level",
        "key without membership_id",
    );
}

#[sqlx::test]
async fn cross_org_foreign_keys_are_refused(pool: PgPool) {
    // Arrange
    let a = tenant(&pool, "acme").await;
    let b = tenant(&pool, "globex").await;

    // Act & Assert
    let bad_org = insert_grant(
        &pool,
        Uuid::new_v4(),
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "all",
        "*",
    )
    .await;
    assert_violates(
        bad_org,
        FOREIGN_KEY,
        "allowlist_grants_org_fk",
        "missing org",
    );

    let cross_team = insert_grant(
        &pool,
        a.org,
        "team",
        Some(b.team),
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;
    assert_violates(
        cross_team,
        FOREIGN_KEY,
        "allowlist_grants_team_fk",
        "team from other org",
    );

    let cross_member = insert_grant(
        &pool,
        a.org,
        "member",
        None,
        Some(b.developer),
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;
    assert_violates(
        cross_member,
        FOREIGN_KEY,
        "allowlist_grants_developer_fk",
        "developer from other org",
    );

    let cross_membership = insert_grant(
        &pool,
        a.org,
        "key",
        Some(a.team),
        None,
        Some(b.membership),
        Some(b.key),
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;
    assert_violates(
        cross_membership,
        FOREIGN_KEY,
        "allowlist_grants_membership_fk",
        "membership from other org",
    );

    let wrong_key = insert_grant(
        &pool,
        a.org,
        "key",
        Some(a.team),
        None,
        Some(a.membership),
        Some(b.key),
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;
    assert_violates(
        wrong_key,
        FOREIGN_KEY,
        "allowlist_grants_key_fk",
        "key from other membership",
    );
}

#[sqlx::test]
async fn target_domain_kind_slug_and_name_are_constrained(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act & Assert
    let bad_domain = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "model",
        Some("files"),
        "all",
        "*",
    )
    .await;
    assert_violates(
        bad_domain,
        CHECK,
        "allowlist_grants_target_domain_known",
        "unknown target domain",
    );

    let bad_kind = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "subscription",
        "*",
    )
    .await;
    assert_violates(
        bad_kind,
        CHECK,
        "allowlist_grants_target_kind_known",
        "unknown target kind",
    );

    for sentinel in ["other", "none"] {
        let result = insert_grant(
            &pool,
            t.org,
            "org",
            None,
            None,
            None,
            None,
            "mcp",
            Some(sentinel),
            "tool",
            "read",
        )
        .await;
        assert_violates(
            result,
            CHECK,
            "allowlist_grants_server_slug_not_sentinel",
            sentinel,
        );
    }

    let missing_server = insert_grant(
        &pool, t.org, "org", None, None, None, None, "mcp", None, "tool", "read",
    )
    .await;
    assert_violates(
        missing_server,
        CHECK,
        "allowlist_grants_mcp_target_shape",
        "mcp grant without server_slug",
    );

    let all_without_star = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "all",
        "read",
    )
    .await;
    assert_violates(
        all_without_star,
        CHECK,
        "allowlist_grants_mcp_target_shape",
        "all kind without *",
    );

    let empty_name = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "",
    )
    .await;
    assert_violates(
        empty_name,
        CHECK,
        "allowlist_grants_target_name_bounded",
        "empty target_name",
    );
}

#[sqlx::test]
async fn target_kind_constraint_is_scoped_to_mcp_domain(pool: PgPool) {
    // Arrange: simulate milestone 6a extending only the target-domain allowlist
    // with `model`, leaving `allowlist_grants_target_kind_known` untouched.
    let t = tenant(&pool, "acme").await;
    sqlx::query(
        "ALTER TABLE allowlist_grants
             DROP CONSTRAINT allowlist_grants_target_domain_known,
             ADD CONSTRAINT allowlist_grants_target_domain_known
                 CHECK (target_domain IN ('mcp', 'model'))",
    )
    .execute(&pool)
    .await
    .expect("extend target_domain_known");

    // Act & Assert: non-mcp rows may use milestone 6a kinds (`name`, `tag`),
    // while `mcp` rows remain constrained to the four MCP kinds.
    insert_grant(
        &pool, t.org, "org", None, None, None, None, "model", None, "name", "gpt-4o",
    )
    .await
    .expect("model grant by name");

    insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "model",
        None,
        "tag",
        "tier:prod",
    )
    .await
    .expect("model grant by tag");

    let mcp_with_model_kind = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "name",
        "read",
    )
    .await;
    assert_violates(
        mcp_with_model_kind,
        CHECK,
        "allowlist_grants_target_kind_known",
        "mcp row with non-mcp kind",
    );
}

#[sqlx::test]
async fn duplicate_active_grant_is_refused_but_regrant_after_revoke_is_allowed(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let first_id = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await
    .expect("first grant");

    // Act: duplicate active grant fails.
    let dup = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await;
    assert_violates(
        dup,
        UNIQUE,
        "allowlist_grants_active_unique",
        "duplicate active grant",
    );

    // Revoke the first grant, then re-granting the same target succeeds.
    sqlx::query(
        "UPDATE allowlist_grants SET revoked_at = now(), revoked_by = 'admin' WHERE id = $1",
    )
    .bind(first_id)
    .execute(&pool)
    .await
    .expect("revoke");

    insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await
    .expect("re-grant after revoke");
}

#[sqlx::test]
async fn grants_cannot_be_deleted_truncated_edited_or_unrevoked(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let id = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await
    .expect("grant");

    // Act & Assert: DELETE and TRUNCATE forbidden.
    let deleted = exec(&pool, "DELETE FROM allowlist_grants").await;
    assert_eq!(sqlstate(deleted), FORBIDDEN, "DELETE");
    let truncated = exec(&pool, "TRUNCATE allowlist_grants CASCADE").await;
    assert_eq!(sqlstate(truncated), FORBIDDEN, "TRUNCATE");

    // Editing a non-revocation column is forbidden.
    let edited = sqlx::query("UPDATE allowlist_grants SET target_name = 'write' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await;
    assert_eq!(sqlstate(edited), FORBIDDEN, "edit target_name");

    // Half-revocation violates allowlist_grants_revoked_pair.
    let half = sqlx::query("UPDATE allowlist_grants SET revoked_at = now() WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await;
    assert_violates(
        half,
        CHECK,
        "allowlist_grants_revoked_pair",
        "revoked_at only",
    );

    // Valid revocation succeeds, then un-revoking is forbidden.
    sqlx::query(
        "UPDATE allowlist_grants SET revoked_at = now(), revoked_by = 'admin' WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .expect("revoke");

    let unrevoked = sqlx::query(
        "UPDATE allowlist_grants SET revoked_at = NULL, revoked_by = NULL WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await;
    assert_eq!(sqlstate(unrevoked), FORBIDDEN, "unrevoke");
}

#[sqlx::test]
async fn grant_insert_and_revoke_notify_garmr_control(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let mut listener = PgListener::connect_with(&pool).await.expect("listener");
    listener.listen("garmr_control").await.expect("listen");

    // Act
    let id = insert_grant(
        &pool,
        t.org,
        "org",
        None,
        None,
        None,
        None,
        "mcp",
        Some("files"),
        "tool",
        "read",
    )
    .await
    .expect("grant");
    sqlx::query(
        "UPDATE allowlist_grants SET revoked_at = now(), revoked_by = 'admin' WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .expect("revoke");

    // Assert
    for step in ["insert", "revoke"] {
        let msg = tokio::time::timeout(Duration::from_secs(5), listener.recv())
            .await
            .expect("notification within 5 s")
            .expect(step);
        assert_eq!(msg.payload(), "allowlist_grants");
    }
}
