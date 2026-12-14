//! Postgres settlement, batching, reaping, and claims for MCP `tools/call`
//! (ADR 0009 section 4, milestone 17 slice 3).

use super::*;
use garmr::{
    budget::{BudgetScope, ToolCallFacts, rules::Limit},
    record::ToolCallOutcome,
    store::{BudgetClaims, BudgetKey, Held, HoldReaper, ReaperTiming},
};

async fn admit_tool(
    gate: &PgBudgetGate,
    who: &Identity,
    id: &RequestId,
    server: &str,
    tool: &str,
    price: Option<Micros>,
    at: UtcDateTime,
) -> Admission {
    let facts = AdmitFacts::ToolCall(ToolCallFacts::new(tool, price));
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
    .expect("admitted")
}

fn tool_record(
    who: &Arc<Identity>,
    id: &RequestId,
    admission: Admission,
    outcome: ToolCallOutcome,
) -> UsageRecord {
    let uncertain = outcome == ToolCallOutcome::LostAnswer;
    UsageRecord {
        request_id: id.as_str().to_owned(),
        identity: Arc::clone(who),
        provider: Some(admission.provider().to_owned()),
        model: Some("web".into()),
        alias: None,
        response_model: None,
        status: Some(StatusCode::OK),
        upstream_status: (!uncertain).then_some(StatusCode::OK),
        stream: false,
        usage: None,
        outcome: None,
        body_end: (!uncertain).then_some(BodyEnd::Complete),
        usage_uncertain: uncertain,
        latency: Duration::from_millis(5),
        admission: Some(admission),
        upstream_request_id: None,
        decisions: Vec::new(),
        tool_call_outcome: Some(outcome),
    }
}

async fn counter_of(pool: &PgPool, who: &Identity, at: UtcDateTime) -> (i64, i64) {
    sqlx::query_as(
        "SELECT spent_micros, spent_tool_calls FROM spend_counters
         WHERE subject_kind = 'membership' AND subject_id = $1
           AND period = 'daily' AND period_start = $2",
    )
    .bind(who.membership_id)
    .bind(at.date())
    .fetch_one(pool)
    .await
    .expect("counter")
}

async fn settle_row(pool: &PgPool, id: &RequestId) -> (i64, i64, String, Vec<String>, String) {
    sqlx::query_as(
        "SELECT amount_micros, tool_calls, outcome, flags, provider FROM ledger_entries
         WHERE request_id = $1 AND kind = 'settle'",
    )
    .bind(id.as_str())
    .fetch_one(pool)
    .await
    .expect("settle row")
}

#[sqlx::test]
async fn tool_call_outcomes_settle_counters_and_ledger_per_adr_0009(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = Arc::new(identity(&pool, ALICE_KEY).await);
    let now = UtcDateTime::now();
    let price = Micros::new(10_000);
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 32, fresh_outage());

    let cases = [
        (Some(price), ToolCallOutcome::Complete),
        (Some(price), ToolCallOutcome::IsError),
        (None, ToolCallOutcome::Complete),
        (Some(price), ToolCallOutcome::InputRequired),
        (Some(price), ToolCallOutcome::ProtocolError),
        (Some(price), ToolCallOutcome::LostAnswer),
    ];
    let mut ids = Vec::new();
    for (p, outcome) in cases {
        let id = RequestId::generate();
        let ticket = admit_tool(&gate, &who, &id, "search", "web", p, now).await;
        sink.record(tool_record(&who, &id, ticket, outcome));
        ids.push(id);
    }

    // Act
    writer.finish(Duration::from_secs(5)).await;

    // Assert: each row matches ADR 0009 section 4.
    assert_eq!(
        settle_row(&pool, &ids[0]).await,
        (10_000, 1, "completed".into(), vec![], "search".into())
    );
    assert_eq!(
        settle_row(&pool, &ids[1]).await,
        (10_000, 1, "completed".into(), vec![], "search".into())
    );
    assert_eq!(
        settle_row(&pool, &ids[2]).await,
        (
            0,
            1,
            "completed".into(),
            vec!["unpriced".into()],
            "search".into()
        )
    );
    assert_eq!(
        settle_row(&pool, &ids[3]).await,
        (
            0,
            0,
            "input_required".into(),
            vec!["input_required".into()],
            "search".into()
        )
    );
    assert_eq!(
        settle_row(&pool, &ids[4]).await,
        (
            0,
            0,
            "upstream_error".into(),
            vec!["upstream_error".into()],
            "search".into()
        )
    );
    assert_eq!(
        settle_row(&pool, &ids[5]).await,
        (
            10_000,
            1,
            "incomplete".into(),
            vec!["usage_uncertain".into()],
            "search".into()
        )
    );
    // Counters: 4 counted calls (complete, isError, unpriced, lost_answer) and
    // 3 priced calls ($0.03); input_required and protocol_error refunded their holds.
    assert_eq!(counter_of(&pool, &who, now).await, (30_000, 4));
}

#[sqlx::test]
async fn the_reaper_expires_a_stale_tool_call_hold_preserving_its_count(pool: PgPool) {
    // Arrange: a strict tool call hold that is never settled, aged past TTL.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let id = RequestId::generate();
    let price = Micros::new(25_000);
    admit_tool(&gate, &who, &id, "search", "web", Some(price), now).await;

    let ttl = Duration::from_millis(50);
    tokio::time::sleep(ttl * 2).await;

    let mut reaper = HoldReaper::with_timing(
        &PgStore::from_pool(pool.clone()),
        ReaperTiming {
            ttl,
            every: Duration::from_secs(60),
            lookback: Duration::from_secs(600),
            window: Duration::from_secs(60),
            statement_timeout: Duration::from_secs(5),
        },
    );

    // Act
    let reaped = reaper.pass().await.expect("reaper pass");

    // Assert: settled at its held estimate (1 call + $0.025), counters unchanged.
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].request_id, id.as_str());
    assert_eq!(reaped[0].amount_micros, 25_000);
    assert_eq!(reaped[0].tool_calls, 1);
    assert_eq!(
        settle_row(&pool, &id).await,
        (
            25_000,
            1,
            "hold_expired".into(),
            vec!["hold_expired".into()],
            "search".into()
        )
    );
    assert_eq!(counter_of(&pool, &who, now).await, (25_000, 1));
}

#[sqlx::test]
async fn budget_claims_write_and_sum_claim_tool_calls(pool: PgPool) {
    // Arrange: a live gateway claiming a 100-call tool_calls budget.
    let gw = Uuid::new_v4();
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id, live_for_ms) VALUES ($1, 60000)")
        .bind(gw)
        .execute(&pool)
        .await
        .expect("heartbeat");
    let claims = BudgetClaims::new(&PgStore::from_pool(pool.clone()), gw);
    let key = BudgetKey {
        scope: BudgetScope::Developer,
        subject: Uuid::new_v4(),
        period: Period::Daily,
        start: UtcDateTime::now().date(),
    };
    let limit = Limit {
        scope: BudgetScope::Developer,
        period: Period::Daily,
        micros: None,
        tokens: None,
        tool_calls: Some(100),
    };

    // Act: 100 / (2 * 2) = 25 (1 live gateway + 1 = 2).
    let claim = claims
        .claim(key, &limit, Held::default())
        .await
        .expect("claim");
    let total = claims.live_total(key).await.expect("live_total");

    // Assert
    assert!(claim.open);
    assert_eq!(claim.tool_calls, Some(25));
    assert_eq!(claim.micros, None);
    assert_eq!(claim.tokens, None);
    assert_eq!(total.tool_calls, Some(25));
}

#[sqlx::test]
async fn an_invalid_tool_name_is_sanitised_for_loose_settlement_and_never_drops_the_row(
    pool: PgPool,
) {
    // Arrange: loose policy so admission does not touch Postgres; the record
    // carries a raw MCP tool name with a space ("search tools") that would
    // violate ledger_entries_models_format (23514) if not sanitised.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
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
    let who = Arc::new(identity(&pool, ALICE_KEY).await);
    let now = UtcDateTime::now();
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 32, fresh_outage());
    let id = RequestId::generate();
    let ticket = admit_tool(
        &gate,
        &who,
        &id,
        "search",
        "web",
        Some(Micros::new(10_000)),
        now,
    )
    .await;
    let mut rec = tool_record(&who, &id, ticket, ToolCallOutcome::Complete);
    rec.model = Some("search tools".into());

    // Act
    sink.record(rec);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: the row is written with the sanitised label and the counter moves.
    let (requested_model, tool_calls): (Option<String>, i64) = sqlx::query_as(
        "SELECT requested_model, tool_calls FROM ledger_entries
         WHERE request_id = $1 AND kind = 'settle'",
    )
    .bind(id.as_str())
    .fetch_one(&pool)
    .await
    .expect("settlement must not be dropped");
    assert_eq!(requested_model.as_deref(), Some("invalid"));
    assert_eq!(tool_calls, 1);
    assert_eq!(counter_of(&pool, &who, now).await, (10_000, 1));
}
