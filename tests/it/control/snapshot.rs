//! `PgStore::load_snapshot`: every usable key, and nothing else.

use garmr::{
    admin::{
        self, BudgetLimit, BudgetTarget, DeveloperUpdate, NameUpdate, NewBudget, NewPolicy,
        NewPriceOverride,
    },
    identity::{Identity, hash_key},
    money::Micros,
    period::Period,
    policy::Enforcement,
    pricing::{Catalog, Catalogs, PriceBook, PriceOverride},
    store::PgStore,
};
use sqlx::PgPool;
use std::sync::Arc;
use time::{Duration, OffsetDateTime};

use crate::control::fixtures::{ALICE_KEY, catalog, conn, ctx, tenant};

#[sqlx::test]
async fn a_live_key_loads_with_its_ids_and_slugs(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let alice = tenant(&mut conn, "acme", ALICE_KEY).await;

    // Act
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("load");

    // Assert
    let identity = snapshot
        .lookup(&hash_key(ALICE_KEY), OffsetDateTime::now_utc())
        .expect("alice's key loads");
    let expected = Identity {
        key_id: alice.key,
        key_label: "laptop".into(),
        membership_id: alice.membership,
        org_id: alice.org,
        org: "acme".into(),
        team_id: alice.team,
        team: "payments".into(),
        developer_id: alice.developer,
        developer: "alice".into(),
    };
    assert_eq!(*identity, expected);
    assert_eq!(snapshot.key_count(), 1);
}

#[sqlx::test]
async fn an_empty_control_plane_loads_no_keys(pool: PgPool) {
    // Act
    let snapshot = PgStore::from_pool(pool)
        .load_snapshot(&catalog())
        .await
        .expect("load");

    // Assert
    assert_eq!(snapshot.key_count(), 0);
}

#[sqlx::test]
async fn keys_that_cannot_be_used_are_left_out(pool: PgPool) {
    // Arrange: one tenant per reason, plus one live key.
    let mut conn = conn(&pool).await;
    let live = tenant(&mut conn, "live", "sk-garmr-live").await;

    let revoked = tenant(&mut conn, "revoked", "sk-garmr-revoked").await;
    admin::revoke_key(&mut conn, &ctx(), revoked.key)
        .await
        .expect("revoke");

    let expired = tenant(&mut conn, "expired", "sk-garmr-expired").await;
    let past = OffsetDateTime::now_utc() - Duration::minutes(1);
    admin::set_key_expiry(&mut conn, &ctx(), expired.key, Some(past))
        .await
        .expect("expire");

    // Directly, because removing through the service also revokes the key,
    // and this checks the membership on its own.
    let removed = tenant(&mut conn, "removed", "sk-garmr-removed").await;
    sqlx::query("UPDATE memberships SET removed_at = now() WHERE id = $1")
        .bind(removed.membership)
        .execute(&mut *conn)
        .await
        .expect("remove membership");

    let archive = NameUpdate {
        archived: Some(true),
        ..NameUpdate::default()
    };
    let team = tenant(&mut conn, "team-archived", "sk-garmr-team").await;
    admin::update_team(&mut conn, &ctx(), team.team, archive.clone())
        .await
        .expect("archive team");
    let org = tenant(&mut conn, "org-archived", "sk-garmr-org").await;
    admin::update_org(&mut conn, &ctx(), org.org, archive)
        .await
        .expect("archive org");
    let developer = tenant(&mut conn, "dev-archived", "sk-garmr-dev").await;
    let archive_developer = DeveloperUpdate {
        archived: Some(true),
        ..DeveloperUpdate::default()
    };
    admin::update_developer(&mut conn, &ctx(), developer.developer, archive_developer)
        .await
        .expect("archive developer");

    // Act
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("load");

    // Assert
    let now = OffsetDateTime::now_utc();
    let loaded = snapshot.lookup(&hash_key("sk-garmr-live"), now);
    assert_eq!(loaded.map(|identity| identity.key_id), Some(live.key));
    assert_eq!(snapshot.key_count(), 1, "every other key is left out");
}

#[sqlx::test]
async fn a_key_expiring_later_loads_and_stops_at_its_expiry(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let alice = tenant(&mut conn, "acme", ALICE_KEY).await;
    let expires_at = OffsetDateTime::now_utc() + Duration::hours(1);
    admin::set_key_expiry(&mut conn, &ctx(), alice.key, Some(expires_at))
        .await
        .expect("set expiry");

    // Act
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("load");

    // Assert
    let hash = hash_key(ALICE_KEY);
    assert!(snapshot.lookup(&hash, OffsetDateTime::now_utc()).is_some());
    assert!(snapshot.lookup(&hash, expires_at).is_none());
}

#[sqlx::test]
async fn each_org_s_budgets_policies_and_overrides_load_with_it(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme", ALICE_KEY).await;
    let quiet = tenant(&mut conn, "quiet", "sk-garmr-quiet").await;
    let limit = BudgetLimit::new(Some(Micros::new(5_000_000)), None).expect("limit");
    admin::create_budget(
        &mut conn,
        &ctx(),
        NewBudget {
            org_id: acme.org,
            target: BudgetTarget::Team(acme.team),
            period: Period::Daily,
            limit,
            effective_from: None,
        },
    )
    .await
    .expect("budget");
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: acme.org,
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: Some(Enforcement::Loose),
            effective_from: None,
        },
    )
    .await
    .expect("policy");
    for provider in ["anthropic", "bedrock"] {
        admin::create_price_override(
            &mut conn,
            &ctx(),
            NewPriceOverride {
                org_id: acme.org,
                provider: provider.into(),
                model: None,
                effective_from: None,
                rates: None,
                discount_ppm: 100_000,
            },
        )
        .await
        .expect("override");
    }

    // Act
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("load");

    // Assert
    let rules = snapshot.rules(acme.org).expect("acme has rules");
    assert_eq!(rules.budgets.len(), 1);
    assert_eq!(rules.policies.len(), 1);
    assert_eq!(rules.policies[0].enforcement, Some(Enforcement::Loose));
    let book = rules.prices.get("anthropic").expect("anthropic book");
    assert_eq!(book.catalog().provider(), "anthropic");
    assert_eq!(book.overrides().len(), 1);
    // Bedrock has no catalog, so its override has no book to go in.
    assert!(rules.prices.get("bedrock").is_none());
    let quiet_rules = snapshot
        .rules(quiet.org)
        .expect("every live org has an entry");
    assert!(quiet_rules.budgets.is_empty() && quiet_rules.policies.is_empty());
}

/// The built-in catalog's prices, under another provider's name.
fn catalog_for(provider: &str) -> Arc<Catalog> {
    let text = include_str!("../../../catalog/anthropic.toml").replacen(
        "provider = \"anthropic\"",
        &format!("provider = \"{provider}\""),
        1,
    );
    Arc::new(Catalog::from_toml(&text).expect("catalog"))
}

#[sqlx::test]
async fn each_providers_overrides_load_into_its_own_book(pool: PgPool) {
    // Arrange: anthropic gets a 10% discount, bedrock two discounts.
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme", ALICE_KEY).await;
    for (provider, discount_ppm) in [("anthropic", 100_000), ("bedrock", 200_000)] {
        admin::create_price_override(
            &mut conn,
            &ctx(),
            NewPriceOverride {
                org_id: acme.org,
                provider: provider.into(),
                model: None,
                effective_from: None,
                rates: None,
                discount_ppm,
            },
        )
        .await
        .expect("override");
    }
    // A second bedrock row, written directly, as any other writer might.
    sqlx::query(
        "INSERT INTO price_overrides (org_id, provider, model, version, effective_from,
             discount_ppm, created_by)
         VALUES ($1, 'bedrock', 'claude-opus-5-5', 3, now(), 300000, 'test')",
    )
    .bind(acme.org)
    .execute(&pool)
    .await
    .expect("direct override");
    let catalogs = Catalogs::new([catalog(), catalog_for("bedrock")]);

    // Act
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalogs)
        .await
        .expect("load");

    // Assert
    let rules = snapshot.rules(acme.org).expect("acme has rules");
    let anthropic = rules.prices.get("anthropic").expect("anthropic book");
    let bedrock = rules.prices.get("bedrock").expect("bedrock book");
    assert_eq!(anthropic.catalog().provider(), "anthropic");
    assert_eq!(bedrock.catalog().provider(), "bedrock");
    let versions = |book: &PriceBook| {
        let mut versions: Vec<i64> = book
            .overrides()
            .iter()
            .map(PriceOverride::version)
            .collect();
        versions.sort_unstable();
        versions
    };
    assert_eq!(versions(anthropic), [1]);
    assert_eq!(versions(bedrock), [2, 3]);
    assert_eq!(
        rules.prices.providers().collect::<Vec<_>>(),
        ["anthropic", "bedrock"]
    );
}

#[cfg(feature = "mcp")]
mod mcp_grants_snapshot {
    use garmr::{
        admin::{self, NameUpdate},
        identity::hash_key,
        mcp::{
            grants::{
                Decision, McpRequest, McpTarget, PrincipalChain, PrincipalLevel, ResourceMatcher,
                Target,
            },
            uri::{ResourceGrant, ResourceUri},
        },
        store::PgStore,
    };
    use sqlx::PgPool;
    use time::OffsetDateTime;
    use uuid::Uuid;

    use crate::control::fixtures::{ALICE_KEY, catalog, conn, ctx, tenant};

    struct TestUriMatcher;

    impl ResourceMatcher for TestUriMatcher {
        fn is_admissible_uri(&self, uri: &str) -> bool {
            ResourceUri::parse(uri).is_ok()
        }

        fn is_admissible_template(&self, template: &str) -> bool {
            template.contains('{') || ResourceUri::parse(template).is_ok()
        }

        fn matches(&self, grant: &str, uri: &str) -> bool {
            let (Ok(grant), Ok(uri)) = (ResourceGrant::parse(grant), ResourceUri::parse(uri))
            else {
                return false;
            };
            grant.matches(&uri)
        }

        fn matches_template(&self, grant: &str, template: &str) -> bool {
            ResourceGrant::parse(grant)
                .map(|grant| grant.matches_template(template))
                .unwrap_or(false)
        }
    }

    #[sqlx::test]
    async fn active_mcp_grants_load_across_all_four_levels_and_evaluate(pool: PgPool) {
        // Arrange: one live tenant with grants at org, team, member and key levels,
        // including a resource grant whose URI normalises under RFC 3986 6.2.2.
        let mut conn = conn(&pool).await;
        let alice = tenant(&mut conn, "acme", ALICE_KEY).await;

        let org_grant_id: Uuid = sqlx::query_scalar(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'org', 'mcp', 'files', 'all', '*', 'test')
             RETURNING id",
        )
        .bind(alice.org)
        .fetch_one(&mut *conn)
        .await
        .expect("org grant");

        let team_grant_id: Uuid = sqlx::query_scalar(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, team_id, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'team', $2, 'mcp', 'files', 'tool', 'read', 'test')
             RETURNING id",
        )
        .bind(alice.org)
        .bind(alice.team)
        .fetch_one(&mut *conn)
        .await
        .expect("team grant");

        let team_res_id: Uuid = sqlx::query_scalar(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, team_id, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'team', $2, 'mcp', 'files', 'resource', 'x://Host/a%7Eb', 'test')
             RETURNING id",
        )
        .bind(alice.org)
        .bind(alice.team)
        .fetch_one(&mut *conn)
        .await
        .expect("team resource grant");

        let member_grant_id: Uuid = sqlx::query_scalar(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, developer_id, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'member', $2, 'mcp', 'files', 'all', '*', 'test')
             RETURNING id",
        )
        .bind(alice.org)
        .bind(alice.developer)
        .fetch_one(&mut *conn)
        .await
        .expect("member grant");

        let key_grant_id: Uuid = sqlx::query_scalar(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, team_id, membership_id, key_id,
                  target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'key', $2, $3, $4, 'mcp', 'files', 'all', '*', 'test')
             RETURNING id",
        )
        .bind(alice.org)
        .bind(alice.team)
        .bind(alice.membership)
        .bind(alice.key)
        .fetch_one(&mut *conn)
        .await
        .expect("key grant");

        // Act
        let snapshot = PgStore::from_pool(pool.clone())
            .load_snapshot(&catalog())
            .await
            .expect("load");
        let identity = snapshot
            .lookup(&hash_key(ALICE_KEY), OffsetDateTime::now_utc())
            .expect("alice identity");
        let grants = snapshot.grants_for(&identity);

        // Assert
        assert_eq!(snapshot.mcp_grants().len(), 5);
        assert_eq!(grants.entries().len(), 5);
        assert!(grants.entries().iter().any(|g| {
            g.id.as_deref() == Some(&org_grant_id.to_string())
                && g.level == PrincipalLevel::Org
                && g.target == Target::Mcp(McpTarget::server_all("files"))
        }));
        assert!(grants.entries().iter().any(|g| {
            g.id.as_deref() == Some(&team_grant_id.to_string())
                && g.level == PrincipalLevel::Team
                && g.target == Target::Mcp(McpTarget::tool("files", "read"))
        }));
        assert!(grants.entries().iter().any(|g| {
            g.id.as_deref() == Some(&team_res_id.to_string())
                && g.level == PrincipalLevel::Team
                && g.target == Target::Mcp(McpTarget::resource("files", "x://host/a~b"))
        }));
        assert!(grants.entries().iter().any(|g| {
            g.id.as_deref() == Some(&member_grant_id.to_string())
                && g.level == PrincipalLevel::Member
        }));
        assert!(grants.entries().iter().any(|g| {
            g.id.as_deref() == Some(&key_grant_id.to_string()) && g.level == PrincipalLevel::Key
        }));

        let chain = PrincipalChain::single(grants);
        let matcher = TestUriMatcher;
        assert!(matches!(
            chain.decide(
                &McpRequest::ToolsCall {
                    server: "files".into(),
                    name: "read".into(),
                },
                &matcher,
            ),
            Decision::Allowed { .. }
        ));
        assert!(matches!(
            chain.decide(
                &McpRequest::ToolsCall {
                    server: "files".into(),
                    name: "write".into(),
                },
                &matcher,
            ),
            Decision::Denied { .. }
        ));
        assert!(matches!(
            chain.decide(
                &McpRequest::ResourcesRead {
                    server: "files".into(),
                    uri: "x://HOST/a%7eb".into(),
                },
                &matcher,
            ),
            Decision::Allowed { .. }
        ));
    }

    #[sqlx::test]
    async fn revoked_and_archived_org_mcp_grants_are_left_out_of_snapshot(pool: PgPool) {
        // Arrange
        let mut conn = conn(&pool).await;
        let live = tenant(&mut conn, "live", "sk-garmr-live").await;
        let archived = tenant(&mut conn, "archived", "sk-garmr-archived").await;

        let active_id: Uuid = sqlx::query_scalar(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'org', 'mcp', 'files', 'tool', 'read', 'test')
             RETURNING id",
        )
        .bind(live.org)
        .fetch_one(&mut *conn)
        .await
        .expect("active grant");

        let revoked_id: Uuid = sqlx::query_scalar(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'org', 'mcp', 'files', 'tool', 'delete', 'test')
             RETURNING id",
        )
        .bind(live.org)
        .fetch_one(&mut *conn)
        .await
        .expect("revoked grant");
        sqlx::query(
            "UPDATE allowlist_grants SET revoked_at = now(), revoked_by = 'test' WHERE id = $1",
        )
        .bind(revoked_id)
        .execute(&mut *conn)
        .await
        .expect("revoke");

        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'org', 'mcp', 'files', 'all', '*', 'test')",
        )
        .bind(archived.org)
        .execute(&mut *conn)
        .await
        .expect("archived org grant");

        admin::update_org(
            &mut conn,
            &ctx(),
            archived.org,
            NameUpdate {
                archived: Some(true),
                ..NameUpdate::default()
            },
        )
        .await
        .expect("archive org");

        // Act
        let snapshot = PgStore::from_pool(pool.clone())
            .load_snapshot(&catalog())
            .await
            .expect("load");
        let live_id = snapshot
            .lookup(&hash_key("sk-garmr-live"), OffsetDateTime::now_utc())
            .expect("live identity");

        // Assert
        assert_eq!(snapshot.mcp_grants().len(), 1);
        let entries = snapshot.grants_for(&live_id);
        assert_eq!(entries.entries().len(), 1);
        assert_eq!(
            entries.entries()[0].id.as_deref(),
            Some(active_id.to_string().as_str())
        );
        assert_eq!(
            entries.entries()[0].target,
            Target::Mcp(McpTarget::tool("files", "read"))
        );
    }

    #[sqlx::test]
    async fn a_stored_resource_grant_with_a_refused_uri_loads_as_a_never_matching_entry_that_still_narrows(
        pool: PgPool,
    ) {
        // Arrange:
        // - `acme` has an org ceiling `files:*`, and a team-level grant with a refused
        //   traversal URI. Replacing the bad team row with a never-matching entry must
        //   still narrow the team (denying `files`), NOT widen the team to the org ceiling.
        // - `beta` has only an org-level grant with a refused URI; it must also deny.
        let mut conn = conn(&pool).await;
        let alice = tenant(&mut conn, "acme", ALICE_KEY).await;
        let beta = tenant(&mut conn, "beta", "sk-garmr-beta").await;
        let bad_uri = "file:///docs/../secret-token-value";

        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'org', 'mcp', 'files', 'all', '*', 'test')",
        )
        .bind(alice.org)
        .execute(&mut *conn)
        .await
        .expect("insert org grant");

        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, team_id, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'team', $2, 'mcp', 'files', 'resource', $3, 'test')",
        )
        .bind(alice.org)
        .bind(alice.team)
        .bind(bad_uri)
        .execute(&mut *conn)
        .await
        .expect("insert bad team resource grant");

        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'org', 'mcp', 'files', 'resource', $2, 'test')",
        )
        .bind(beta.org)
        .bind(bad_uri)
        .execute(&mut *conn)
        .await
        .expect("insert bad org resource grant");

        // Act
        let snapshot = PgStore::from_pool(pool)
            .load_snapshot(&catalog())
            .await
            .expect("bad stored URI must not fail snapshot load");

        // Assert
        assert_eq!(snapshot.mcp_grants().refused_rows(), 2);
        let matcher = TestUriMatcher;
        let alice_id = snapshot
            .lookup(&hash_key(ALICE_KEY), OffsetDateTime::now_utc())
            .expect("alice identity");
        let alice_chain = PrincipalChain::single(snapshot.grants_for(&alice_id));
        assert!(matches!(
            alice_chain.decide(
                &McpRequest::ToolsCall {
                    server: "files".into(),
                    name: "read".into(),
                },
                &matcher,
            ),
            Decision::Denied { .. }
        ));
        assert!(matches!(
            alice_chain.decide(
                &McpRequest::ServerDiscover {
                    server: "files".into(),
                },
                &matcher,
            ),
            Decision::Denied { .. }
        ));

        let beta_id = snapshot
            .lookup(&hash_key("sk-garmr-beta"), OffsetDateTime::now_utc())
            .expect("beta identity");
        let beta_chain = PrincipalChain::single(snapshot.grants_for(&beta_id));
        assert!(matches!(
            beta_chain.decide(
                &McpRequest::ResourcesRead {
                    server: "files".into(),
                    uri: "file:///docs/readme.md".into(),
                },
                &matcher,
            ),
            Decision::Denied { .. }
        ));
    }

    #[sqlx::test]
    async fn grants_for_archived_teams_members_removed_memberships_and_revoked_keys_are_left_out(
        pool: PgPool,
    ) {
        // Arrange: one live org with an active org grant, plus grants on a team,
        // a member, a membership's key, and a second revoked key that will all
        // become inactive.
        let mut conn = conn(&pool).await;
        let live = tenant(&mut conn, "acme", ALICE_KEY).await;

        let inactive_team = admin::create_team(&mut conn, &ctx(), live.org, "old", "Old")
            .await
            .expect("inactive team");
        let inactive_dev = admin::create_developer(
            &mut conn,
            &ctx(),
            live.org,
            admin::NewDeveloper {
                slug: "bob".into(),
                display_name: "Bob".into(),
                email: None,
            },
        )
        .await
        .expect("inactive dev");
        let removed_dev = admin::create_developer(
            &mut conn,
            &ctx(),
            live.org,
            admin::NewDeveloper {
                slug: "carol".into(),
                display_name: "Carol".into(),
                email: None,
            },
        )
        .await
        .expect("removed dev");
        let removed_membership =
            admin::add_membership(&mut conn, &ctx(), live.team, removed_dev.id)
                .await
                .expect("removed membership");
        let removed_key = admin::import_key(
            &mut conn,
            &ctx(),
            removed_membership.id,
            "carol-key",
            hash_key("sk-garmr-carol"),
        )
        .await
        .expect("carol key");
        let revoked_key = admin::import_key(
            &mut conn,
            &ctx(),
            live.membership,
            "revoked-key",
            hash_key("sk-garmr-revoked"),
        )
        .await
        .expect("revoked key");

        // Active org grant (should remain).
        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'org', 'mcp', 'files', 'tool', 'read', 'test')",
        )
        .bind(live.org)
        .execute(&mut *conn)
        .await
        .expect("org grant");

        // Team grant on soon-to-be-archived team.
        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, team_id, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'team', $2, 'mcp', 'files', 'tool', 'read', 'test')",
        )
        .bind(live.org)
        .bind(inactive_team.id)
        .execute(&mut *conn)
        .await
        .expect("team grant");

        // Member grant on soon-to-be-archived developer.
        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, developer_id, target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'member', $2, 'mcp', 'files', 'tool', 'read', 'test')",
        )
        .bind(live.org)
        .bind(inactive_dev.id)
        .execute(&mut *conn)
        .await
        .expect("member grant");

        // Key grant on soon-to-be-removed membership.
        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, team_id, membership_id, key_id,
                  target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'key', $2, $3, $4, 'mcp', 'files', 'tool', 'read', 'test')",
        )
        .bind(live.org)
        .bind(live.team)
        .bind(removed_membership.id)
        .bind(removed_key.id)
        .execute(&mut *conn)
        .await
        .expect("removed-membership key grant");

        // Key grant on soon-to-be-revoked key.
        sqlx::query(
            "INSERT INTO allowlist_grants
                 (org_id, principal_level, team_id, membership_id, key_id,
                  target_domain, server_slug, target_kind, target_name, created_by)
             VALUES ($1, 'key', $2, $3, $4, 'mcp', 'files', 'tool', 'read', 'test')",
        )
        .bind(live.org)
        .bind(live.team)
        .bind(live.membership)
        .bind(revoked_key.id)
        .execute(&mut *conn)
        .await
        .expect("revoked-key grant");

        // Deactivate team, developer, membership, and key.
        admin::update_team(
            &mut conn,
            &ctx(),
            inactive_team.id,
            NameUpdate {
                archived: Some(true),
                ..NameUpdate::default()
            },
        )
        .await
        .expect("archive team");
        admin::update_developer(
            &mut conn,
            &ctx(),
            inactive_dev.id,
            admin::DeveloperUpdate {
                archived: Some(true),
                ..admin::DeveloperUpdate::default()
            },
        )
        .await
        .expect("archive developer");
        admin::remove_membership(&mut conn, &ctx(), removed_membership.id)
            .await
            .expect("remove membership");
        admin::revoke_key(&mut conn, &ctx(), revoked_key.id)
            .await
            .expect("revoke key");

        // Act
        let snapshot = PgStore::from_pool(pool)
            .load_snapshot(&catalog())
            .await
            .expect("load");

        // Assert: only the single active org grant was loaded.
        assert_eq!(snapshot.mcp_grants().len(), 1);
    }

    #[sqlx::test]
    async fn a_tool_calls_budget_loads_from_postgres_into_the_org_rules(pool: PgPool) {
        use super::{BudgetLimit, BudgetTarget, Micros, NewBudget, Period};

        // Arrange: one org budget with only limit_tool_calls and one team budget
        // combining limit_micros, limit_tokens, and limit_tool_calls.
        let mut conn = conn(&pool).await;
        let live = tenant(&mut conn, "acme", ALICE_KEY).await;
        let start = OffsetDateTime::now_utc() - time::Duration::hours(1);
        admin::create_budget(
            &mut conn,
            &ctx(),
            NewBudget {
                org_id: live.org,
                target: BudgetTarget::Org,
                period: Period::Daily,
                limit: BudgetLimit::with_tool_calls(None, None, Some(250)).expect("limit"),
                effective_from: Some(start),
            },
        )
        .await
        .expect("org tool_calls budget");
        admin::create_budget(
            &mut conn,
            &ctx(),
            NewBudget {
                org_id: live.org,
                target: BudgetTarget::Team(live.team),
                period: Period::Monthly,
                limit: BudgetLimit::with_tool_calls(
                    Some(Micros::new(10_000_000)),
                    Some(500_000),
                    Some(1_000),
                )
                .expect("limit"),
                effective_from: Some(start),
            },
        )
        .await
        .expect("team combined budget");

        // Act
        let snapshot = PgStore::from_pool(pool)
            .load_snapshot(&catalog())
            .await
            .expect("load snapshot");
        let now = OffsetDateTime::now_utc();
        let alice = snapshot.lookup(&hash_key(ALICE_KEY), now).expect("alice");
        let rules = snapshot.rules(live.org).expect("org rules");
        let limits = rules.limits(&alice, now.to_utc());

        // Assert
        assert_eq!(limits.len(), 2);
        assert_eq!(limits[0].scope, garmr::budget::BudgetScope::Org);
        assert_eq!(limits[0].period, Period::Daily);
        assert_eq!(limits[0].micros, None);
        assert_eq!(limits[0].tokens, None);
        assert_eq!(limits[0].tool_calls, Some(250));

        assert_eq!(limits[1].scope, garmr::budget::BudgetScope::Team);
        assert_eq!(limits[1].period, Period::Monthly);
        assert_eq!(limits[1].micros, Some(Micros::new(10_000_000)));
        assert_eq!(limits[1].tokens, Some(500_000));
        assert_eq!(limits[1].tool_calls, Some(1_000));
    }
}
