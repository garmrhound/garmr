//! Budgets, policies and price overrides: each change is a new version.

use garmr::{
    admin::{
        self, AdminError, BudgetLimit, BudgetTarget, EntityKind, NameUpdate, NewBudget, NewPolicy,
        NewPriceOverride,
    },
    money::Micros,
    period::Period,
    policy::{BudgetExhausted, StoreUnavailable, UnknownModel},
    pricing::Rates,
};
use sqlx::PgPool;
use time::{OffsetDateTime, macros::datetime};

use crate::admin::fixtures::*;

fn dollars(amount: i64) -> Micros {
    Micros::new(amount * 1_000_000)
}

fn monthly(org: uuid::Uuid, target: BudgetTarget, limit: BudgetLimit) -> NewBudget {
    NewBudget {
        org_id: org,
        target,
        period: Period::Monthly,
        limit,
        effective_from: Some(datetime!(2026-11-01 00:00 UTC)),
    }
}

#[sqlx::test]
async fn every_budget_target_is_stored_with_its_scope(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let limit = BudgetLimit::new(Some(dollars(100)), None).expect("limit");
    let cases = [
        (BudgetTarget::Org, "org", None, None),
        (BudgetTarget::Team(t.team), "team", Some(t.team), None),
        (
            BudgetTarget::TeamDefaultDeveloper(t.team),
            "team_default_developer",
            Some(t.team),
            None,
        ),
        (
            BudgetTarget::Developer(t.membership),
            "developer",
            Some(t.team),
            Some(t.membership),
        ),
    ];

    for (target, scope, team, membership) in cases {
        // Act
        let budget = admin::create_budget(&mut conn, &ctx(), monthly(t.org, target, limit))
            .await
            .expect(scope);

        // Assert
        assert_eq!(
            (budget.scope.as_str(), budget.team_id, budget.membership_id),
            (scope, team, membership)
        );
        assert_eq!(budget.limit_micros, Some(100_000_000));
        assert_eq!(budget.created_by, "test-admin");
    }
}

#[sqlx::test]
async fn a_new_budget_version_records_the_one_it_replaces(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let first = BudgetLimit::new(Some(dollars(100)), None).expect("limit");
    let second = BudgetLimit::new(Some(dollars(250)), Some(5_000_000)).expect("limit");
    admin::create_budget(
        &mut conn,
        &ctx(),
        monthly(t.org, BudgetTarget::Team(t.team), first),
    )
    .await
    .expect("first");

    // Act
    let mut raised = monthly(t.org, BudgetTarget::Team(t.team), second);
    raised.effective_from = Some(datetime!(2026-11-15 00:00 UTC));
    admin::create_budget(&mut conn, &ctx(), raised)
        .await
        .expect("second");

    // Assert
    let last = audit_rows(&mut conn).await.pop().expect("row");
    assert_eq!(last.action, "budget.create");
    assert_eq!(
        last.before.as_ref().expect("before")["limit_micros"],
        100_000_000
    );
    let after = last.after.as_ref().expect("after");
    assert_eq!(after["limit_micros"], 250_000_000);
    assert_eq!(after["limit_tokens"], 5_000_000);
}

#[sqlx::test]
async fn changing_a_limit_leaves_spend_untouched(pool: PgPool) {
    // Arrange: the team has already spent $40 this month.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start,
                                     spent_micros, spent_tokens)
         VALUES ('team', $1, 'monthly', '2026-11-01', 40000000, 12345)",
    )
    .bind(t.team)
    .execute(&mut *conn)
    .await
    .expect("spend");
    let limit = BudgetLimit::new(Some(dollars(50)), None).expect("limit");
    admin::create_budget(
        &mut conn,
        &ctx(),
        monthly(t.org, BudgetTarget::Team(t.team), limit),
    )
    .await
    .expect("first");

    // Act: raise the limit mid-month.
    let raised = BudgetLimit::new(Some(dollars(500)), None).expect("limit");
    let mut version = monthly(t.org, BudgetTarget::Team(t.team), raised);
    version.effective_from = Some(datetime!(2026-11-20 00:00 UTC));
    admin::create_budget(&mut conn, &ctx(), version)
        .await
        .expect("raise");

    // Assert
    let spent: (i64, i64) = sqlx::query_as(
        "SELECT spent_micros, spent_tokens FROM spend_counters
         WHERE subject_kind = 'team' AND subject_id = $1",
    )
    .bind(t.team)
    .fetch_one(&mut *conn)
    .await
    .expect("spend");
    assert_eq!(spent, (40_000_000, 12_345));
}

#[test]
fn a_budget_limit_needs_a_measure_and_stays_in_range() {
    // Arrange
    let over = Micros::new(1_000_000_000_000_001);
    let cases = [
        ("no measure", BudgetLimit::new(None, None)),
        (
            "negative dollars",
            BudgetLimit::new(Some(Micros::new(-1)), None),
        ),
        ("over $1 billion", BudgetLimit::new(Some(over), None)),
        (
            "over 10^15 tokens",
            BudgetLimit::new(None, Some(1_000_000_000_000_001)),
        ),
    ];

    for (case, result) in cases {
        // Assert
        assert!(result.is_err(), "{case}: {result:?}");
    }
    assert!(
        BudgetLimit::new(Some(Micros::ZERO), Some(0)).is_ok(),
        "zero freezes spend"
    );
}

#[sqlx::test]
async fn a_developer_budget_is_refused_for_a_removed_membership(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    admin::remove_membership(&mut conn, &ctx(), t.membership)
        .await
        .expect("remove");
    let limit = BudgetLimit::new(Some(dollars(10)), None).expect("limit");

    // Act
    let result = admin::create_budget(
        &mut conn,
        &ctx(),
        monthly(t.org, BudgetTarget::Developer(t.membership), limit),
    )
    .await;

    // Assert
    assert!(
        matches!(result, Err(AdminError::Inactive(EntityKind::Membership))),
        "{result:?}"
    );
}

#[sqlx::test]
async fn a_budget_target_must_belong_to_the_org(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme").await;
    let globex = tenant(&mut conn, "globex").await;
    let limit = BudgetLimit::new(Some(dollars(10)), None).expect("limit");
    let cases = [
        ("team", BudgetTarget::Team(globex.team), EntityKind::Team),
        (
            "developer",
            BudgetTarget::Developer(globex.membership),
            EntityKind::Membership,
        ),
    ];

    for (case, target, kind) in cases {
        // Act
        let result =
            admin::create_budget(&mut conn, &ctx(), monthly(acme.org, target, limit)).await;

        // Assert
        assert!(
            matches!(&result, Err(AdminError::NotFound(found)) if *found == kind),
            "{case}: {result:?}"
        );
    }
    assert_eq!(count(&mut conn, "budgets").await, 0);
}

#[sqlx::test]
async fn disabling_a_budget_adds_a_disabled_version(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let limit = BudgetLimit::new(Some(dollars(10)), None).expect("limit");
    admin::create_budget(&mut conn, &ctx(), monthly(t.org, BudgetTarget::Org, limit))
        .await
        .expect("budget");

    // Act
    let disabled = admin::disable_budget(
        &mut conn,
        &ctx(),
        t.org,
        BudgetTarget::Org,
        Period::Monthly,
        Some(datetime!(2026-11-10 00:00 UTC)),
    )
    .await
    .expect("disable");

    // Assert
    assert!(!disabled.enabled);
    assert_eq!((disabled.limit_micros, disabled.limit_tokens), (None, None));
    assert_eq!(count(&mut conn, "budgets").await, 2);
    let last = audit_rows(&mut conn).await.pop().expect("row");
    assert_eq!(last.action, "budget.disable");
    assert_eq!(last.before.as_ref().expect("before")["enabled"], true);
}

#[sqlx::test]
async fn disabling_a_budget_that_never_existed_is_refused(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;

    // Act
    let result = admin::disable_budget(
        &mut conn,
        &ctx(),
        t.org,
        BudgetTarget::Team(t.team),
        Period::Daily,
        None,
    )
    .await;

    // Assert
    assert!(
        matches!(result, Err(AdminError::NotFound(EntityKind::Budget))),
        "{result:?}"
    );
}

#[sqlx::test]
async fn a_team_policy_version_records_the_one_it_replaces(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let policy = |from: OffsetDateTime, exhausted| NewPolicy {
        org_id: t.org,
        team_id: Some(t.team),
        on_store_unavailable: Some(StoreUnavailable::Allow),
        on_budget_exhausted: Some(exhausted),
        on_unknown_model: None,
        enforcement: None,
        effective_from: Some(from),
    };
    admin::set_policy(
        &mut conn,
        &ctx(),
        policy(datetime!(2026-11-01 00:00 UTC), BudgetExhausted::Block),
    )
    .await
    .expect("first");

    // Act
    let second = admin::set_policy(
        &mut conn,
        &ctx(),
        policy(datetime!(2026-11-02 00:00 UTC), BudgetExhausted::Alert),
    )
    .await
    .expect("second");

    // Assert
    assert_eq!(second.on_budget_exhausted.as_deref(), Some("alert"));
    assert_eq!(second.on_unknown_model, None);
    let last = audit_rows(&mut conn).await.pop().expect("row");
    assert_eq!(last.action, "policy.set");
    assert_eq!(
        last.before.as_ref().expect("before")["on_budget_exhausted"],
        "block"
    );
}

#[sqlx::test]
async fn an_org_policy_ignores_team_versions_when_finding_the_one_it_replaces(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let team_policy = NewPolicy {
        org_id: t.org,
        team_id: Some(t.team),
        on_store_unavailable: None,
        on_budget_exhausted: None,
        on_unknown_model: Some(UnknownModel::Block),
        enforcement: None,
        effective_from: None,
    };
    admin::set_policy(&mut conn, &ctx(), team_policy)
        .await
        .expect("team");

    // Act
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            team_id: None,
            on_unknown_model: Some(UnknownModel::ChargeReservation),
            enforcement: None,
            ..team_policy
        },
    )
    .await
    .expect("org");

    // Assert
    let last = audit_rows(&mut conn).await.pop().expect("row");
    assert_eq!(last.before, None);
}

#[sqlx::test]
async fn a_policy_for_an_archived_team_is_refused(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    admin::update_team(
        &mut conn,
        &ctx(),
        t.team,
        NameUpdate {
            name: None,
            archived: Some(true),
        },
    )
    .await
    .expect("archive");

    // Act
    let result = admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: t.org,
            team_id: Some(t.team),
            on_store_unavailable: Some(StoreUnavailable::Block),
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: None,
            effective_from: None,
        },
    )
    .await;

    // Assert
    assert!(
        matches!(result, Err(AdminError::Inactive(EntityKind::Team))),
        "{result:?}"
    );
}

fn opus_rates() -> Rates {
    Rates {
        input: dollars(4),
        output: dollars(20),
        cache_write_5m: dollars(5),
        cache_write_1h: dollars(8),
        cache_read: Micros::new(400_000),
    }
}

#[sqlx::test]
async fn price_overrides_get_the_next_version_for_their_org(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let acme = tenant(&mut conn, "acme").await;
    let globex = tenant(&mut conn, "globex").await;
    let discount = |org| NewPriceOverride {
        org_id: org,
        provider: "anthropic".into(),
        model: None,
        effective_from: None,
        rates: None,
        discount_ppm: 150_000,
    };

    // Act
    let first = admin::create_price_override(&mut conn, &ctx(), discount(acme.org))
        .await
        .expect("first");
    let other_org = admin::create_price_override(&mut conn, &ctx(), discount(globex.org))
        .await
        .expect("other org");
    let second = admin::create_price_override(
        &mut conn,
        &ctx(),
        NewPriceOverride {
            model: Some("claude-opus-5-5".into()),
            rates: Some(opus_rates()),
            discount_ppm: 0,
            ..discount(acme.org)
        },
    )
    .await
    .expect("second");

    // Assert
    assert_eq!(
        (first.version, other_org.version, second.version),
        (1, 1, 2)
    );
    assert_eq!(second.input_micros, Some(4_000_000));
    let last = audit_rows(&mut conn).await.pop().expect("row");
    assert_eq!(last.action, "price_override.create");
    assert_eq!(last.after.as_ref().expect("after")["version"], 2);
}

#[sqlx::test]
async fn unsound_override_terms_are_refused_before_the_database(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let too_dear = Rates {
        output: Micros::new(1_000_000_001),
        ..opus_rates()
    };
    let free = Rates {
        cache_read: Micros::ZERO,
        ..opus_rates()
    };
    let cases = [
        ("100% discount", None, 1_000_000),
        ("negative discount", None, -1),
        ("rate above $1,000/MTok", Some(too_dear), 0),
        ("zero rate", Some(free), 0),
    ];

    for (case, rates, discount_ppm) in cases {
        // Act
        let result = admin::create_price_override(
            &mut conn,
            &ctx(),
            NewPriceOverride {
                org_id: t.org,
                provider: "anthropic".into(),
                model: Some("claude-opus-5-5".into()),
                effective_from: None,
                rates,
                discount_ppm,
            },
        )
        .await;

        // Assert
        assert!(
            matches!(result, Err(AdminError::Price(_))),
            "{case}: {result:?}"
        );
    }
    assert_eq!(
        audit_count(&mut conn).await,
        4,
        "only the tenant's own rows"
    );
}

#[sqlx::test]
async fn versions_written_together_without_a_start_get_distinct_starts(pool: PgPool) {
    // Arrange: inside one transaction (as in the seed), "now" must be the
    // moment each version is written, not when the transaction began.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let mut tx = sqlx::Acquire::begin(&mut *conn).await.expect("begin");
    let policy = NewPolicy {
        org_id: t.org,
        team_id: None,
        on_store_unavailable: None,
        on_budget_exhausted: Some(BudgetExhausted::Block),
        on_unknown_model: None,
        enforcement: None,
        effective_from: None,
    };

    // Act
    let first = admin::set_policy(&mut tx, &ctx(), policy)
        .await
        .expect("first");
    let second = admin::set_policy(&mut tx, &ctx(), policy).await;
    tx.commit().await.expect("commit");

    // Assert
    let second = second.expect("second");
    assert!(second.effective_from > first.effective_from);
}

#[test]
fn limit_error_no_measure_names_the_available_measures() {
    // Act
    #[cfg(feature = "mcp")]
    let error = BudgetLimit::with_tool_calls(None, None, None).unwrap_err();
    #[cfg(not(feature = "mcp"))]
    let error = BudgetLimit::new(None, None).unwrap_err();

    // Assert
    #[cfg(feature = "mcp")]
    assert_eq!(
        error.to_string(),
        "a budget needs a dollar limit, a token limit or a tool-call limit"
    );
    #[cfg(not(feature = "mcp"))]
    assert_eq!(
        error.to_string(),
        "a budget needs a dollar limit, a token limit or both"
    );
}

#[cfg(feature = "mcp")]
#[sqlx::test]
async fn a_tool_calls_budget_records_limit_tool_calls_in_audit_on_create_update_and_disable(
    pool: PgPool,
) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme").await;
    let first = BudgetLimit::with_tool_calls(None, None, Some(300)).expect("first limit");
    let second = BudgetLimit::with_tool_calls(None, None, Some(500)).expect("second limit");

    // Act: create 300, update to 500, then disable.
    let created = admin::create_budget(&mut conn, &ctx(), monthly(t.org, BudgetTarget::Org, first))
        .await
        .expect("create");
    let mut updated_req = monthly(t.org, BudgetTarget::Org, second);
    updated_req.effective_from = Some(datetime!(2026-11-15 00:00 UTC));
    let updated = admin::create_budget(&mut conn, &ctx(), updated_req)
        .await
        .expect("update");
    let disabled = admin::disable_budget(
        &mut conn,
        &ctx(),
        t.org,
        BudgetTarget::Org,
        Period::Monthly,
        Some(datetime!(2026-11-20 00:00 UTC)),
    )
    .await
    .expect("disable");

    // Assert: returned Budgets preserve limit_tool_calls.
    assert_eq!(created.limit_tool_calls, Some(300));
    assert_eq!(updated.limit_tool_calls, Some(500));
    assert_eq!(disabled.limit_tool_calls, None);
    assert!(!disabled.enabled);

    // Assert: every budget audit row carries limit_tool_calls in before/after.
    let rows: Vec<_> = audit_rows(&mut conn)
        .await
        .into_iter()
        .filter(|row| row.action == "budget.create" || row.action == "budget.disable")
        .collect();
    assert_eq!(rows.len(), 3);

    assert_eq!(rows[0].action, "budget.create");
    assert_eq!(rows[0].before, None);
    assert_eq!(
        rows[0].after.as_ref().expect("create after")["limit_tool_calls"],
        300
    );

    assert_eq!(rows[1].action, "budget.create");
    assert_eq!(
        rows[1].before.as_ref().expect("update before")["limit_tool_calls"],
        300
    );
    assert_eq!(
        rows[1].after.as_ref().expect("update after")["limit_tool_calls"],
        500
    );

    assert_eq!(rows[2].action, "budget.disable");
    assert_eq!(
        rows[2].before.as_ref().expect("disable before")["limit_tool_calls"],
        500
    );
    let disable_after = rows[2].after.as_ref().expect("disable after");
    assert_eq!(disable_after["enabled"], false);
    assert_eq!(
        disable_after.get("limit_tool_calls"),
        Some(&serde_json::Value::Null)
    );
}
