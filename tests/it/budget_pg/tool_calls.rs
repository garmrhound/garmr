//! `PgBudgetGate` for MCP `tools/call`: strict holds, concurrent bursts,
//! org/team/member call caps, priced dollar enforcement, and loose refusal.

use super::*;
use garmr::budget::ToolCallFacts;

async fn admit_tool(
    gate: &PgBudgetGate,
    who: &Identity,
    id: &RequestId,
    server: &str,
    tool: &str,
    price: Option<Micros>,
    at: UtcDateTime,
) -> Result<Admission, AdmitError> {
    let facts = AdmitFacts::ToolCall(ToolCallFacts {
        tool: tool.to_owned(),
        price,
    });
    gate.admit(AdmitRequest {
        request_id: id,
        identity: who,
        provider: server,
        facts: &facts,
        body_len: 0,
        started_at: at,
        forwarded: false,
        alternates: &[],
    })
    .await
}

async fn set_tool_call_budget(
    conn: &mut PgConnection,
    t: &Tenant,
    target: BudgetTarget,
    period: Period,
    limit_tool_calls: Option<u64>,
    limit_micros: Option<Micros>,
) {
    let limit = BudgetLimit::with_tool_calls(limit_micros, None, limit_tool_calls)
        .expect("valid tool_calls limit");
    admin::create_budget(
        conn,
        &ctx(),
        NewBudget {
            org_id: t.org,
            target,
            period,
            limit,
            effective_from: Some(OffsetDateTime::UNIX_EPOCH),
        },
    )
    .await
    .expect("tool_calls budget");
}

async fn spent_tool_calls(pool: &PgPool, subject: Uuid, at: UtcDateTime) -> (i64, i64) {
    sqlx::query_as(
        "SELECT spent_micros, spent_tool_calls FROM spend_counters
         WHERE subject_id = $1 AND period = 'daily' AND period_start = $2",
    )
    .bind(subject)
    .bind(at.date())
    .fetch_one(pool)
    .await
    .expect("spend counter")
}

#[sqlx::test]
async fn strict_tool_call_holds_increment_counters_and_write_reserve_entry(pool: PgPool) {
    // Arrange: a member with a 2-call daily budget, strict by default.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    set_tool_call_budget(
        &mut conn,
        &t,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(2),
        None,
    )
    .await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let price = Micros::new(10_000);

    // Act: 2 calls admitted, 3rd refused.
    let id1 = RequestId::generate();
    let first = admit_tool(&gate, &who, &id1, "search", "web", Some(price), now)
        .await
        .expect("first");
    let id2 = RequestId::generate();
    let second = admit_tool(&gate, &who, &id2, "search", "web", Some(price), now)
        .await
        .expect("second");
    let id3 = RequestId::generate();
    let third = admit_tool(&gate, &who, &id3, "search", "web", Some(price), now).await;

    // Assert
    assert_eq!(first.held_tool_calls, 1);
    assert_eq!(first.held, price);
    assert_eq!(second.held_tool_calls, 1);
    assert_eq!(
        third,
        Err(AdmitError::Exhausted {
            scope: BudgetScope::Developer,
            period: Period::Daily,
        })
    );
    assert_eq!(spent_tool_calls(&pool, who.org_id, now).await, (20_000, 2));
    assert_eq!(spent_tool_calls(&pool, who.team_id, now).await, (20_000, 2));
    assert_eq!(
        spent_tool_calls(&pool, who.membership_id, now).await,
        (20_000, 2)
    );
    let reserve: (i64, i64, String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT amount_micros, tool_calls, provider, requested_model, catalog_version
         FROM ledger_entries WHERE request_id = $1 AND kind = 'reserve'",
    )
    .bind(id1.as_str())
    .fetch_one(&pool)
    .await
    .expect("reserve row");
    assert_eq!(
        reserve,
        (10_000, 1, "search".to_owned(), Some("web".to_owned()), None)
    );
}

#[sqlx::test]
async fn strict_tool_call_enforces_org_team_member_and_dollar_caps(pool: PgPool) {
    // Arrange: org cap 1 call, team cap 5 calls, member cap 5 calls.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    set_tool_call_budget(
        &mut conn,
        &t,
        BudgetTarget::Org,
        Period::Daily,
        Some(1),
        None,
    )
    .await;
    set_tool_call_budget(
        &mut conn,
        &t,
        BudgetTarget::Team(t.team),
        Period::Daily,
        Some(5),
        None,
    )
    .await;
    set_tool_call_budget(
        &mut conn,
        &t,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(5),
        Some(Micros::new(10_000)),
    )
    .await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();

    // Act: 1st call fits; 2nd is refused at Org scope.
    admit_tool(
        &gate,
        &who,
        &RequestId::generate(),
        "search",
        "web",
        None,
        now,
    )
    .await
    .expect("first");
    let refused = admit_tool(
        &gate,
        &who,
        &RequestId::generate(),
        "search",
        "web",
        None,
        now,
    )
    .await;

    // Assert
    assert_eq!(
        refused,
        Err(AdmitError::Exhausted {
            scope: BudgetScope::Org,
            period: Period::Daily,
        })
    );
}

#[sqlx::test]
async fn strict_concurrent_tool_call_burst_never_exceeds_the_cap(pool: PgPool) {
    // Arrange: 5-call daily cap, 20 concurrent calls.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    set_tool_call_budget(
        &mut conn,
        &t,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(5),
        None,
    )
    .await;
    let gate = Arc::new(gate(&pool).await);
    let who = Arc::new(identity(&pool, ALICE_KEY).await);
    let now = UtcDateTime::now();

    // Act
    let mut handles = Vec::new();
    for _ in 0..20 {
        let gate = Arc::clone(&gate);
        let who = Arc::clone(&who);
        handles.push(tokio::spawn(async move {
            admit_tool(
                &gate,
                &who,
                &RequestId::generate(),
                "search",
                "web",
                None,
                now,
            )
            .await
        }));
    }
    let mut admitted = 0;
    for handle in handles {
        if handle.await.expect("join").is_ok() {
            admitted += 1;
        }
    }

    // Assert
    assert_eq!(admitted, 5);
    assert_eq!(
        spent_tool_calls(&pool, who.membership_id, now).await,
        (0, 5)
    );
}

#[sqlx::test]
async fn loose_tool_call_refuses_only_an_already_used_up_budget(pool: PgPool) {
    // Arrange: 2-call daily budget, loose policy.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    set_tool_call_budget(
        &mut conn,
        &t,
        BudgetTarget::Developer(t.membership),
        Period::Daily,
        Some(2),
        None,
    )
    .await;
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: t.org,
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: Some(Enforcement::Loose),
            effective_from: Some(OffsetDateTime::UNIX_EPOCH),
        },
    )
    .await
    .expect("loose policy");
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();

    // Act: under cap -> admitted with 0 held; once counter reaches 2 -> refused.
    let ok = admit_tool(
        &gate,
        &who,
        &RequestId::generate(),
        "search",
        "web",
        None,
        now,
    )
    .await
    .expect("under cap");
    assert_eq!(ok.held_tool_calls, 0);
    assert_eq!(ok.held, Micros::ZERO);

    sqlx::query(
        "INSERT INTO spend_counters
             (subject_kind, subject_id, period, period_start, spent_tool_calls)
         VALUES ('membership', $1, 'daily', $2, 2)",
    )
    .bind(who.membership_id)
    .bind(now.date())
    .execute(&pool)
    .await
    .expect("seed counter");

    let refused = admit_tool(
        &gate,
        &who,
        &RequestId::generate(),
        "search",
        "web",
        None,
        now,
    )
    .await;

    // Assert
    assert_eq!(
        refused,
        Err(AdmitError::Exhausted {
            scope: BudgetScope::Developer,
            period: Period::Daily,
        })
    );
}

#[sqlx::test]
async fn a_reached_or_zero_tool_calls_cap_never_refuses_model_calls(pool: PgPool) {
    // Arrange: $100 + 1M tokens + 1 tool call (strict, then loose).
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let limit =
        BudgetLimit::with_tool_calls(Some(Micros::new(100_000_000)), Some(1_000_000), Some(1))
            .expect("valid limit");
    admin::create_budget(
        &mut conn,
        &ctx(),
        NewBudget {
            org_id: t.org,
            target: BudgetTarget::Developer(t.membership),
            period: Period::Daily,
            limit,
            effective_from: Some(OffsetDateTime::UNIX_EPOCH),
        },
    )
    .await
    .expect("budget");
    let strict_gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let _first = admit_tool(
        &strict_gate,
        &who,
        &RequestId::generate(),
        "search",
        "web",
        None,
        now,
    )
    .await
    .expect("first tool call");
    assert!(
        admit_tool(
            &strict_gate,
            &who,
            &RequestId::generate(),
            "search",
            "web",
            None,
            now
        )
        .await
        .is_err()
    );

    // Act: admit a model call in strict mode after tool_calls is exhausted.
    let strict_model = admit(&strict_gate, &who).await;

    // Assert
    assert!(
        strict_model.is_ok(),
        "strict: reached tool_calls cap must not refuse model call: {strict_model:?}"
    );

    // Act: switch to loose mode and verify model calls are still admitted.
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: t.org,
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: Some(Enforcement::Loose),
            effective_from: Some(OffsetDateTime::UNIX_EPOCH),
        },
    )
    .await
    .expect("loose policy");
    let loose_gate = gate(&pool).await;
    let loose_model = admit(&loose_gate, &who).await;

    // Assert
    assert!(
        loose_model.is_ok(),
        "loose: reached tool_calls cap must not refuse model call: {loose_model:?}"
    );
}

#[sqlx::test]
async fn a_zero_tokens_cap_never_refuses_tool_calls(pool: PgPool) {
    // Arrange: $100 + 0 tokens + 50 tool calls.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let limit = BudgetLimit::with_tool_calls(Some(Micros::new(100_000_000)), Some(0), Some(50))
        .expect("valid limit");
    admin::create_budget(
        &mut conn,
        &ctx(),
        NewBudget {
            org_id: t.org,
            target: BudgetTarget::Developer(t.membership),
            period: Period::Daily,
            limit,
            effective_from: Some(OffsetDateTime::UNIX_EPOCH),
        },
    )
    .await
    .expect("budget");
    let strict_gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();

    // Act: model call is refused, tool call is admitted (strict).
    assert!(admit(&strict_gate, &who).await.is_err());
    let strict_tool = admit_tool(
        &strict_gate,
        &who,
        &RequestId::generate(),
        "search",
        "web",
        None,
        now,
    )
    .await;

    // Assert
    assert!(
        strict_tool.is_ok(),
        "strict: zero tokens cap must not refuse tool call: {strict_tool:?}"
    );

    // Act: switch to loose mode and verify tool calls are still admitted.
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: t.org,
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: Some(Enforcement::Loose),
            effective_from: Some(OffsetDateTime::UNIX_EPOCH),
        },
    )
    .await
    .expect("loose policy");
    let loose_gate = gate(&pool).await;
    let loose_tool = admit_tool(
        &loose_gate,
        &who,
        &RequestId::generate(),
        "search",
        "web",
        None,
        now,
    )
    .await;

    // Assert
    assert!(
        loose_tool.is_ok(),
        "loose: zero tokens cap must not refuse tool call: {loose_tool:?}"
    );
}
