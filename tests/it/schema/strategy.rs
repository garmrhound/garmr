//! Migration 0003: providers on prices and spend, the enforcement strategy,
//! and the settle-only fields Anthropic's request ID and usage details.

use sqlx::PgPool;

use crate::schema::fixtures::{
    CHECK, FOREIGN_KEY, UNIQUE, assert_violates, ledger_entry, org, request_id, tenant,
};

#[sqlx::test]
async fn a_policy_enforces_strictly_loosely_or_inherits(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let policy = |enforcement: Option<&'static str>, at: &'static str| {
        sqlx::query(
            "INSERT INTO policies (org_id, enforcement, effective_from, created_by)
             VALUES ($1, $2, $3::timestamptz, 'test')",
        )
        .bind(org)
        .bind(enforcement)
        .bind(at)
        .execute(&pool)
    };

    // Act + Assert
    policy(Some("strict"), "2026-01-01T00:00:00Z")
        .await
        .expect("strict");
    policy(Some("loose"), "2026-02-01T00:00:00Z")
        .await
        .expect("loose");
    policy(None, "2026-03-01T00:00:00Z").await.expect("inherit");
    assert_violates(
        policy(Some("fast"), "2026-04-01T00:00:00Z").await,
        CHECK,
        "policies_enforcement_known",
        "an unknown strategy",
    );
}

#[sqlx::test]
async fn providers_are_lowercase_slugs(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;

    for (provider, ok) in [
        ("anthropic", true),
        ("bedrock", true),
        ("vertex-ai", true),
        ("open_models", true),
        ("Anthropic", false),
        ("", false),
        ("9lives", false),
        ("a b", false),
    ] {
        // Act
        let result = sqlx::query(
            "INSERT INTO price_overrides (org_id, provider, version, effective_from,
                                          discount_ppm, created_by)
             VALUES ($1, $2, (SELECT COALESCE(max(version), 0) + 1 FROM price_overrides),
                     now(), 1, 'test')",
        )
        .bind(org)
        .bind(provider)
        .execute(&pool)
        .await;

        // Assert
        if ok {
            result.expect(provider);
        } else {
            assert_violates(result, CHECK, "price_overrides_provider_format", provider);
        }
    }
}

#[sqlx::test]
async fn an_override_version_starts_once_per_provider_and_model(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let insert = |provider: &'static str, version: i64| {
        sqlx::query(
            "INSERT INTO price_overrides (org_id, provider, version, effective_from,
                                          discount_ppm, created_by)
             VALUES ($1, $2, $3, '2026-11-01T00:00:00Z', 1, 'test')",
        )
        .bind(org)
        .bind(provider)
        .bind(version)
        .execute(&pool)
    };

    // Act
    insert("anthropic", 1).await.expect("anthropic");
    insert("bedrock", 2)
        .await
        .expect("the same start for another provider");
    let again = insert("anthropic", 3).await;

    // Assert
    assert_violates(
        again,
        UNIQUE,
        "price_overrides_one_version_per_provider_start",
        "two versions starting together",
    );
}

#[sqlx::test]
async fn rows_from_before_providers_default_to_anthropic_and_strict(pool: PgPool) {
    // Arrange: written the way an older gateway writes them.
    let tenant = tenant(&pool, "acme").await;
    let id = request_id();

    // Act
    ledger_entry(&pool, tenant, &id, "reserve")
        .await
        .expect("reserve");
    let (provider, enforcement): (String, String) =
        sqlx::query_as("SELECT provider, enforcement FROM ledger_entries WHERE request_id = $1")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .expect("row");

    // Assert
    assert_eq!(
        (provider.as_str(), enforcement.as_str()),
        ("anthropic", "strict")
    );
}

/// Migration 0008: since 5a slice 5's aliases, a request held for its
/// first target may be answered, and so settled, by a later one; the
/// settle names the provider that answered. Everything else must still
/// match its reserve.
#[sqlx::test]
async fn a_settle_must_keep_its_reserves_strategy_but_may_name_another_provider(pool: PgPool) {
    // Arrange
    let tenant = tenant(&pool, "acme").await;
    let id = request_id();
    ledger_entry(&pool, tenant, &id, "reserve")
        .await
        .expect("reserve");
    let settle = |provider: &'static str, enforcement: &'static str| {
        sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                 membership_id, key_id, amount_micros, tokens, outcome, provider, enforcement)
             VALUES ($1, 'settle', '2026-11-05T10:00:00Z', $2, $3, $4, $5, 1, 1,
                     'completed', $6, $7)",
        )
        .bind(&id)
        .bind(tenant.org)
        .bind(tenant.team)
        .bind(tenant.membership)
        .bind(tenant.key)
        .bind(provider)
        .bind(enforcement)
        .execute(&pool)
    };

    // Act + Assert
    for (provider, enforcement) in [("anthropic", "loose"), ("bedrock", "loose")] {
        assert_violates(
            settle(provider, enforcement).await,
            FOREIGN_KEY,
            "ledger_entries_settle_matches_reserve",
            &format!("{provider} {enforcement}"),
        );
    }
    settle("bedrock", "strict")
        .await
        .expect("a settle by the provider an alias fell back to");
}

#[sqlx::test]
async fn request_ids_and_usage_details_are_checked_and_settle_only(pool: PgPool) {
    // Arrange
    let tenant = tenant(&pool, "acme").await;
    let reserve_id = request_id();
    ledger_entry(&pool, tenant, &reserve_id, "reserve")
        .await
        .expect("reserve");
    let insert = |kind: &'static str, upstream: Option<String>, detail: Option<String>| {
        let id = if kind == "reserve" {
            request_id()
        } else {
            reserve_id.clone()
        };
        sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                 membership_id, key_id, amount_micros, tokens, outcome,
                 upstream_request_id, usage_detail)
             VALUES ($1, $2, '2026-11-05T10:00:00Z', $3, $4, $5, $6, 1, 1,
                     CASE WHEN $2 = 'settle' THEN 'completed' END, $7, $8::jsonb)",
        )
        .bind(id)
        .bind(kind)
        .bind(tenant.org)
        .bind(tenant.team)
        .bind(tenant.membership)
        .bind(tenant.key)
        .bind(upstream)
        .bind(detail)
        .execute(&pool)
    };
    let big = format!(r#"{{"x":"{}"}}"#, "a".repeat(5000));
    let id_format = "ledger_entries_upstream_request_id_format";
    let detail_shape = "ledger_entries_usage_detail_shape";
    let settle_only = "ledger_entries_settle_only_fields";

    // Act + Assert
    let cases = [
        (
            insert("settle", Some("bad id".into()), None).await,
            id_format,
        ),
        (
            insert("settle", Some("a".repeat(129)), None).await,
            id_format,
        ),
        (
            insert("settle", None, Some("[1]".into())).await,
            detail_shape,
        ),
        (insert("settle", None, Some(big)).await, detail_shape),
        (
            insert("reserve", Some("req_1".into()), None).await,
            settle_only,
        ),
        (
            insert("reserve", None, Some("{}".into())).await,
            settle_only,
        ),
    ];
    for (result, constraint) in cases {
        assert_violates(result, CHECK, constraint, constraint);
    }
    insert(
        "settle",
        Some("req_011CUpstream-1".into()),
        Some(r#"{"geo":"eu"}"#.into()),
    )
    .await
    .expect("a sound settle");
}

#[sqlx::test]
async fn a_ledger_entry_s_provider_is_a_slug(pool: PgPool) {
    // Arrange
    let tenant = tenant(&pool, "acme").await;

    // Act
    let result = sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, provider)
         VALUES ($1, 'reserve', '2026-11-05T10:00:00Z', $2, $3, $4, $5, 1, 1, 'Bed Rock')",
    )
    .bind(request_id())
    .bind(tenant.org)
    .bind(tenant.team)
    .bind(tenant.membership)
    .bind(tenant.key)
    .execute(&pool)
    .await;

    // Assert
    assert_violates(
        result,
        CHECK,
        "ledger_entries_provider_format",
        "a bad provider",
    );
}
