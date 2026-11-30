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
