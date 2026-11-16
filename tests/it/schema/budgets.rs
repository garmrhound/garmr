//! Budgets, policies and price overrides: versioned rows, never edited.

use sqlx::PgPool;

use crate::schema::fixtures::*;

#[sqlx::test]
async fn every_budget_scope_accepts_its_own_target(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let cases = [
        ("org", None, None),
        ("team", Some(t.team), None),
        ("team_default_developer", Some(t.team), None),
        ("developer", Some(t.team), Some(t.membership)),
    ];

    for (scope, team, membership) in cases {
        // Act
        let result = budget(&pool, t.org, scope, team, membership).await;

        // Assert
        assert!(result.is_ok(), "{scope}: {result:?}");
    }
}

#[sqlx::test]
async fn budget_scopes_reject_the_wrong_target(pool: PgPool) {
    // Arrange: a developer budget without its team is refused too, since the
    // team is what proves the membership belongs to the org.
    let t = tenant(&pool, "acme").await;
    let cases = [
        ("org", Some(t.team), None),
        ("org", Some(t.team), Some(t.membership)),
        ("org", None, Some(t.membership)),
        ("team", None, None),
        ("team", Some(t.team), Some(t.membership)),
        ("team_default_developer", None, None),
        ("team_default_developer", Some(t.team), Some(t.membership)),
        ("developer", Some(t.team), None),
        ("developer", None, Some(t.membership)),
        ("developer", None, None),
    ];

    for (scope, team, membership) in cases {
        // Act
        let result = budget(&pool, t.org, scope, team, membership).await;

        // Assert
        let case = format!("{scope} team={team:?} membership={membership:?}");
        assert_violates(result, CHECK, "budgets_target_matches_scope", &case);
    }
}

#[sqlx::test]
async fn budget_scope_must_be_known(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = budget(&pool, t.org, "everyone", Some(t.team), None).await;

    // Assert
    assert_violates(result, CHECK, "budgets_scope_known", "everyone");
}

#[sqlx::test]
async fn a_budget_rejects_a_team_from_another_org(pool: PgPool) {
    // Arrange
    let acme = tenant(&pool, "acme").await;
    let globex = tenant(&pool, "globex").await;

    // Act
    let result = budget(&pool, acme.org, "team", Some(globex.team), None).await;

    // Assert
    assert_violates(result, FOREIGN_KEY, "budgets_team_fk", "globex team");
}

#[sqlx::test]
async fn a_developer_budget_rejects_a_membership_of_another_team(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let search = team(&pool, t.org, "search").await;

    // Act
    let result = budget(&pool, t.org, "developer", Some(search), Some(t.membership)).await;

    // Assert
    assert_violates(result, FOREIGN_KEY, "budgets_membership_fk", "other team");
}

#[sqlx::test]
async fn one_budget_version_per_scope_period_and_start(pool: PgPool) {
    // Arrange: the org scope has NULL targets, which must still clash.
    let t = tenant(&pool, "acme").await;
    let cases = [
        ("org", None, None),
        ("team", Some(t.team), None),
        ("developer", Some(t.team), Some(t.membership)),
    ];

    for (scope, team, membership) in cases {
        budget(&pool, t.org, scope, team, membership)
            .await
            .expect("first version");

        // Act
        let result = budget(&pool, t.org, scope, team, membership).await;

        // Assert
        assert_violates(result, UNIQUE, "budgets_one_version_per_start", scope);
    }
}

#[sqlx::test]
async fn budget_limits_and_dates_must_be_sound(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let insert = |values: &str| {
        format!(
            "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens, enabled,
                                  effective_from, created_by)
             VALUES ($1, 'org', {values}, 'test')"
        )
    };
    let from = "'2026-11-01T00:00:00Z'";
    let cases = [
        (
            "negative dollars",
            insert(&format!("'monthly', -1, NULL, true, {from}")),
            "budgets_limit_micros_range",
        ),
        (
            "over $1 billion",
            insert(&format!("'monthly', 1000000000000001, NULL, true, {from}")),
            "budgets_limit_micros_range",
        ),
        (
            "negative tokens",
            insert(&format!("'monthly', NULL, -1, true, {from}")),
            "budgets_limit_tokens_range",
        ),
        (
            "over 10^15 tokens",
            insert(&format!("'monthly', NULL, 1000000000000001, true, {from}")),
            "budgets_limit_tokens_range",
        ),
        (
            "enabled with no limit",
            insert(&format!("'monthly', NULL, NULL, true, {from}")),
            "budgets_enabled_has_limit",
        ),
        (
            "unknown period",
            insert(&format!("'hourly', 1, NULL, true, {from}")),
            "budgets_period_known",
        ),
        (
            "from the beginning of time",
            insert("'monthly', 1, NULL, true, '-infinity'"),
            "budgets_effective_from_finite",
        ),
    ];

    for (case, sql, constraint) in cases {
        // Act
        let result = sqlx::query(audited(&sql)).bind(org).execute(&pool).await;

        // Assert
        assert_violates(result, CHECK, constraint, case);
    }
}

#[sqlx::test]
async fn a_zero_limit_and_a_disabled_version_are_allowed(pool: PgPool) {
    // Arrange: zero freezes spending; a disabled version needs no limit.
    let org = org(&pool, "acme").await;
    let sql = "INSERT INTO budgets (org_id, scope, period, limit_micros, limit_tokens, enabled,
                                    effective_from, created_by)
               VALUES ($1, 'org', 'daily', 0, 0, true, '2026-11-01T00:00:00Z', 'test'),
                      ($1, 'org', 'daily', NULL, NULL, false, '2026-11-02T00:00:00Z', 'test')";

    // Act
    let result = sqlx::query(sql).bind(org).execute(&pool).await;

    // Assert
    assert_eq!(result.expect("insert").rows_affected(), 2);
}

#[sqlx::test]
async fn policies_accept_known_values_or_inherit(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = sqlx::query(
        "INSERT INTO policies (org_id, team_id, on_store_unavailable, on_budget_exhausted,
                               on_unknown_model, effective_from, created_by)
         VALUES ($1, NULL, 'block', 'block', 'charge_reservation', now(), 'test'),
                ($1, $2, 'allow', 'alert', 'block', now(), 'test'),
                ($1, $2, NULL, NULL, NULL, now() + interval '1 day', 'test')",
    )
    .bind(t.org)
    .bind(t.team)
    .execute(&pool)
    .await;

    // Assert
    assert_eq!(result.expect("insert").rows_affected(), 3);
}

#[sqlx::test]
async fn policies_reject_unknown_values_and_other_orgs_teams(pool: PgPool) {
    // Arrange
    let acme = tenant(&pool, "acme").await;
    let globex = tenant(&pool, "globex").await;
    let insert = |values: &str| {
        format!(
            "INSERT INTO policies (org_id, team_id, on_store_unavailable, on_budget_exhausted,
                                   on_unknown_model, effective_from, created_by)
             VALUES ($1, $2, {values}, 'test')"
        )
    };
    let cases = [
        (
            None,
            insert("'maybe', NULL, NULL, now()"),
            CHECK,
            "policies_on_store_unavailable_known",
        ),
        (
            None,
            insert("NULL, 'ignore', NULL, now()"),
            CHECK,
            "policies_on_budget_exhausted_known",
        ),
        (
            None,
            insert("NULL, NULL, 'free', now()"),
            CHECK,
            "policies_on_unknown_model_known",
        ),
        (
            None,
            insert("NULL, NULL, NULL, 'infinity'"),
            CHECK,
            "policies_effective_from_finite",
        ),
        (
            Some(globex.team),
            insert("'block', NULL, NULL, now()"),
            FOREIGN_KEY,
            "policies_team_fk",
        ),
    ];

    for (team, sql, code, constraint) in cases {
        // Act
        let result = sqlx::query(audited(&sql))
            .bind(acme.org)
            .bind(team)
            .execute(&pool)
            .await;

        // Assert
        assert_violates(result, code, constraint, constraint);
    }
}

#[sqlx::test]
async fn one_policy_version_per_org_team_and_start(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let sql = "INSERT INTO policies (org_id, on_budget_exhausted, effective_from, created_by)
               VALUES ($1, 'block', '2026-11-01T00:00:00Z', 'test')";
    sqlx::query(sql)
        .bind(org)
        .execute(&pool)
        .await
        .expect("first");

    // Act
    let result = sqlx::query(sql).bind(org).execute(&pool).await;

    // Assert
    assert_violates(result, UNIQUE, "policies_one_version_per_start", "again");
}

const OVERRIDE_COLUMNS: &str = "org_id, model, version, effective_from, input_micros,
    output_micros, cache_write_5m_micros, cache_write_1h_micros, cache_read_micros,
    discount_ppm, created_by";

#[sqlx::test]
async fn price_overrides_accept_rates_or_a_discount(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let sql = format!(
        "INSERT INTO price_overrides ({OVERRIDE_COLUMNS}) VALUES
         ($1, 'claude-opus-5-5', 1, now(), 4000000, 20000000, 5000000, 8000000, 400000, 0, 'test'),
         ($1, NULL, 2, now(), NULL, NULL, NULL, NULL, NULL, 150000, 'test')"
    );

    // Act
    let result = sqlx::query(audited(&sql)).bind(org).execute(&pool).await;

    // Assert
    assert_eq!(result.expect("insert").rows_affected(), 2);
}

#[sqlx::test]
async fn price_overrides_reject_unsound_prices(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let insert = |values: &str| {
        format!("INSERT INTO price_overrides ({OVERRIDE_COLUMNS}) VALUES ($1, {values}, 'test')")
    };
    let rates = "1, 2, 3, 4, 5";
    let cases = [
        (
            "some rates missing",
            insert("NULL, 1, now(), 1, 2, NULL, 4, 5, 0"),
            "price_overrides_rates_all_or_none",
        ),
        (
            "zero rate",
            insert("NULL, 1, now(), 0, 2, 3, 4, 5, 0"),
            "garmr_rate_range",
        ),
        (
            "negative rate",
            insert("NULL, 1, now(), 1, -2, 3, 4, 5, 0"),
            "garmr_rate_range",
        ),
        (
            "rate above $1,000/MTok",
            insert("NULL, 1, now(), 1000000001, 2, 3, 4, 5, 0"),
            "garmr_rate_range",
        ),
        (
            "negative discount",
            insert(&format!("NULL, 1, now(), {rates}, -1")),
            "price_overrides_discount_range",
        ),
        (
            "100% discount",
            insert(&format!("NULL, 1, now(), {rates}, 1000000")),
            "price_overrides_discount_range",
        ),
        (
            "zero version",
            insert(&format!("NULL, 0, now(), {rates}, 0")),
            "price_overrides_version_positive",
        ),
        (
            "malformed model",
            insert(&format!("'two words', 1, now(), {rates}, 0")),
            "garmr_model_format",
        ),
        (
            "infinite start",
            insert(&format!("NULL, 1, 'infinity', {rates}, 0")),
            "price_overrides_effective_from_finite",
        ),
    ];

    for (case, sql, constraint) in cases {
        // Act
        let result = sqlx::query(audited(&sql)).bind(org).execute(&pool).await;

        // Assert
        assert_violates(result, CHECK, constraint, case);
    }
}

#[sqlx::test]
async fn price_override_versions_and_starts_are_unique_per_org(pool: PgPool) {
    // Arrange
    let org = org(&pool, "acme").await;
    let insert = |model: &str, version: i64, from: &str| {
        format!(
            "INSERT INTO price_overrides (org_id, model, version, effective_from, discount_ppm,
                                          created_by)
             VALUES ($1, {model}, {version}, '{from}', 100000, 'test')"
        )
    };
    sqlx::query(audited(&insert("NULL", 1, "2026-11-01T00:00:00Z")))
        .bind(org)
        .execute(&pool)
        .await
        .expect("first");
    let cases = [
        (
            "same version",
            insert("'claude-opus-5-5'", 1, "2026-12-01T00:00:00Z"),
            "price_overrides_version_unique",
        ),
        (
            "org-wide twice at one start",
            insert("NULL", 2, "2026-11-01T00:00:00Z"),
            "price_overrides_one_version_per_provider_start",
        ),
    ];

    for (case, sql, constraint) in cases {
        // Act
        let result = sqlx::query(audited(&sql)).bind(org).execute(&pool).await;

        // Assert
        assert_violates(result, UNIQUE, constraint, case);
    }
}
