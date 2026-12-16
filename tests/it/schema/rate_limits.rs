//! Rate limits: versioned per-team, per-member and per-key limits, never edited.

use sqlx::PgPool;
use uuid::Uuid;

use crate::schema::fixtures::*;

#[allow(clippy::too_many_arguments)]
async fn insert_rate_limit(
    pool: &PgPool,
    org: Uuid,
    scope: &str,
    team: Uuid,
    membership: Option<Uuid>,
    key: Option<Uuid>,
    rpm: Option<i64>,
    tpm: Option<i64>,
    enabled: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO rate_limits
             (org_id, scope, team_id, membership_id, key_id,
              requests_per_minute, tokens_per_minute, enabled,
              effective_from, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, '2026-12-01T00:00:00Z', 'seed')",
    )
    .bind(org)
    .bind(scope)
    .bind(team)
    .bind(membership)
    .bind(key)
    .bind(rpm)
    .bind(tpm)
    .bind(enabled)
    .execute(pool)
    .await
    .map(|_| ())
}

#[sqlx::test]
async fn every_rate_limit_scope_accepts_its_own_target(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let cases = [
        ("team", None, None),
        ("developer", Some(t.membership), None),
        ("key", Some(t.membership), Some(t.key)),
    ];

    for (scope, membership, key) in cases {
        // Act
        let result = insert_rate_limit(
            &pool,
            t.org,
            scope,
            t.team,
            membership,
            key,
            Some(60),
            Some(10_000),
            true,
        )
        .await;

        // Assert
        assert!(result.is_ok(), "{scope}: {result:?}");
    }
}

#[sqlx::test]
async fn rate_limit_scopes_reject_the_wrong_target(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    let cases = [
        ("team", Some(t.membership), None),
        ("team", Some(t.membership), Some(t.key)),
        ("team", None, Some(t.key)),
        ("developer", None, None),
        ("developer", Some(t.membership), Some(t.key)),
        ("developer", None, Some(t.key)),
        ("key", None, None),
        ("key", Some(t.membership), None),
        ("key", None, Some(t.key)),
    ];

    for (scope, membership, key) in cases {
        // Act
        let result = insert_rate_limit(
            &pool,
            t.org,
            scope,
            t.team,
            membership,
            key,
            Some(60),
            None,
            true,
        )
        .await;

        // Assert
        let case = format!("{scope} membership={membership:?} key={key:?}");
        assert_violates(result, CHECK, "rate_limits_target_matches_scope", &case);
    }
}

#[sqlx::test]
async fn rate_limit_scope_must_be_known(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act
    let result = insert_rate_limit(
        &pool,
        t.org,
        "org",
        t.team,
        None,
        None,
        Some(60),
        None,
        true,
    )
    .await;

    // Assert
    assert_violates(result, CHECK, "rate_limits_scope_known", "org");
}

#[sqlx::test]
async fn rate_limit_foreign_keys_enforce_tenant_and_key_ownership(pool: PgPool) {
    // Arrange
    let acme = tenant(&pool, "acme").await;
    let globex = tenant(&pool, "globex").await;
    let search = team(&pool, acme.org, "search").await;

    // Act & Assert: wrong org
    let res_org = insert_rate_limit(
        &pool,
        Uuid::new_v4(),
        "team",
        acme.team,
        None,
        None,
        Some(60),
        None,
        true,
    )
    .await;
    assert_violates(res_org, FOREIGN_KEY, "rate_limits_org_fk", "unknown org");

    // Wrong team (from another org)
    let res_team = insert_rate_limit(
        &pool,
        acme.org,
        "team",
        globex.team,
        None,
        None,
        Some(60),
        None,
        true,
    )
    .await;
    assert_violates(res_team, FOREIGN_KEY, "rate_limits_team_fk", "globex team");

    // Membership from another team
    let res_mem = insert_rate_limit(
        &pool,
        acme.org,
        "developer",
        search,
        Some(acme.membership),
        None,
        Some(60),
        None,
        true,
    )
    .await;
    assert_violates(
        res_mem,
        FOREIGN_KEY,
        "rate_limits_membership_fk",
        "other team",
    );

    // Key from another membership
    let res_key = insert_rate_limit(
        &pool,
        acme.org,
        "key",
        acme.team,
        Some(acme.membership),
        Some(globex.key),
        Some(60),
        None,
        true,
    )
    .await;
    assert_violates(res_key, FOREIGN_KEY, "rate_limits_key_fk", "other key");
}

#[sqlx::test]
async fn rate_limit_ranges_and_enabled_checks_are_enforced(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;

    // Act & Assert: rpm <= 0 or > 1_000_000_000
    let zero_rpm = insert_rate_limit(
        &pool,
        t.org,
        "team",
        t.team,
        None,
        None,
        Some(0),
        None,
        true,
    )
    .await;
    assert_violates(zero_rpm, CHECK, "rate_limits_rpm_range", "rpm=0");

    let huge_rpm = insert_rate_limit(
        &pool,
        t.org,
        "team",
        t.team,
        None,
        None,
        Some(1_000_000_001),
        None,
        true,
    )
    .await;
    assert_violates(huge_rpm, CHECK, "rate_limits_rpm_range", "rpm>max");

    // tpm <= 0 or > 10^15
    let zero_tpm = insert_rate_limit(
        &pool,
        t.org,
        "team",
        t.team,
        None,
        None,
        None,
        Some(0),
        true,
    )
    .await;
    assert_violates(zero_tpm, CHECK, "rate_limits_tpm_range", "tpm=0");

    let huge_tpm = insert_rate_limit(
        &pool,
        t.org,
        "team",
        t.team,
        None,
        None,
        None,
        Some(1_000_000_000_000_001),
        true,
    )
    .await;
    assert_violates(huge_tpm, CHECK, "rate_limits_tpm_range", "tpm>max");

    // enabled=true needs at least one measure
    let empty_enabled =
        insert_rate_limit(&pool, t.org, "team", t.team, None, None, None, None, true).await;
    assert_violates(
        empty_enabled,
        CHECK,
        "rate_limits_enabled_has_limit",
        "enabled without measure",
    );

    // enabled=false with no measures is allowed
    let disabled =
        insert_rate_limit(&pool, t.org, "team", t.team, None, None, None, None, false).await;
    assert!(disabled.is_ok(), "disabled version: {disabled:?}");

    // Duplicate effective_from for same target
    let dup = insert_rate_limit(
        &pool,
        t.org,
        "team",
        t.team,
        None,
        None,
        Some(10),
        None,
        true,
    )
    .await;
    assert_violates(
        dup,
        UNIQUE,
        "rate_limits_one_version_per_start",
        "duplicate",
    );

    // Infinite effective_from
    let inf = sqlx::query(
        "INSERT INTO rate_limits
             (org_id, scope, team_id, requests_per_minute, enabled, effective_from, created_by)
         VALUES ($1, 'team', $2, 60, true, 'infinity', 'seed')",
    )
    .bind(t.org)
    .bind(t.team)
    .execute(&pool)
    .await
    .map(|_| ());
    assert_violates(inf, CHECK, "rate_limits_effective_from_finite", "infinity");
}

#[sqlx::test]
async fn rate_limits_are_append_only(pool: PgPool) {
    // Arrange
    let t = tenant(&pool, "acme").await;
    insert_rate_limit(
        &pool,
        t.org,
        "team",
        t.team,
        None,
        None,
        Some(60),
        None,
        true,
    )
    .await
    .expect("insert");

    // Act & Assert: UPDATE, DELETE, TRUNCATE all raise GR001
    let assert_gr001 = |res: Result<(), sqlx::Error>, label: &str| {
        let err = res.expect_err(label);
        let db = err.as_database_error().expect(label);
        assert_eq!(
            db.code().as_deref(),
            Some(garmr::store::FORBIDDEN_CHANGE_SQLSTATE),
            "{label}: {db:?}"
        );
    };

    let upd = sqlx::query("UPDATE rate_limits SET requests_per_minute = 120")
        .execute(&pool)
        .await
        .map(|_| ());
    assert_gr001(upd, "update rate_limits");

    let del = sqlx::query("DELETE FROM rate_limits")
        .execute(&pool)
        .await
        .map(|_| ());
    assert_gr001(del, "delete rate_limits");

    let trunc = sqlx::query("TRUNCATE rate_limits")
        .execute(&pool)
        .await
        .map(|_| ());
    assert_gr001(trunc, "truncate rate_limits");
}
