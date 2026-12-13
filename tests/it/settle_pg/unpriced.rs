//! A forwarded model nothing prices (`unlisted_models = "forward"`) on a
//! hosted provider: held at the catalog's dearest reachable rates and its
//! tokens, so strict dollar and token budgets both gate it, then settled
//! at its real tokens and $0 (releasing the dollar hold), flagged
//! `unpriced` in the ledger for back-pricing (milestone 13), unless the
//! response names a model the catalog prices. A hold that is never
//! settled is reaped at its dollar estimate, flagged `hold_expired` and not
//! `unpriced` (docs/usage-accounting.md).

use std::{sync::Arc, time::Duration};

use garmr::{
    admin::{self, BudgetLimit, BudgetTarget, NewBudget, NewPolicy},
    budget::{Admission, AdmitError, AdmitFacts, AdmitRequest, BudgetGate, BudgetScope},
    control::ControlCache,
    identity::Identity,
    money::Micros,
    period::Period,
    policy::UnknownModel,
    pricing::{Catalog, Catalogs},
    provider::openai::ChatFacts,
    record::{UsageRecord, UsageSink},
    request_id::RequestId,
    store::{HOLD_EXPIRED, HoldReaper, PgBudgetGate, PgStore, ReaperTiming, ledger},
    usage::{OpenAiServiceTier, OpenAiUsage, Usage, UsageDetail},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use time::UtcDateTime;
use uuid::Uuid;

use super::{ALICE_KEY, completed, conn, count, ctx, fresh_outage, identity, spent_on, tenant};

const OPENAI: &str = "openai";
const FORWARDED: &str = "gpt-5.4-nano";
const BODY: &str = r#"{"model":"gpt-5.4-nano","max_completion_tokens":16,"messages":[]}"#;

/// A gate pricing Anthropic and OpenAI from their built-in catalogs.
async fn openai_gate(pool: &PgPool) -> PgBudgetGate {
    let openai = Arc::new(Catalog::built_in_named(OPENAI).expect("catalog"));
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(Catalogs::new([super::catalog(), openai]))
        .await
        .expect("snapshot");
    PgBudgetGate::new(
        PgStore::from_pool(pool.clone()),
        Arc::new(ControlCache::new(snapshot)),
        10,
        Duration::from_secs(5),
        fresh_outage(),
    )
}

async fn admit(
    gate: &PgBudgetGate,
    who: &Identity,
    id: &RequestId,
) -> Result<Admission, AdmitError> {
    let facts = ChatFacts::parse(BODY.as_bytes()).expect("facts");
    gate.admit(AdmitRequest {
        forwarded: true,
        alternates: &[],
        request_id: id,
        identity: who,
        provider: OPENAI,
        facts: &AdmitFacts::from(facts),
        body_len: BODY.len(),
        started_at: UtcDateTime::now(),
    })
    .await
}

/// The tokens a forwarded request holds: bytes ÷ 3 in, the cap out.
fn held_tokens() -> u64 {
    (BODY.len() as u64).div_ceil(3) + 16
}

async fn org_budget(pool: &PgPool, org: Uuid, micros: Option<i64>, tokens: Option<u64>) {
    let mut conn = conn(pool).await;
    let limit = BudgetLimit::new(micros.map(Micros::new), tokens).expect("limit");
    let new = NewBudget {
        org_id: org,
        target: BudgetTarget::Org,
        period: Period::Daily,
        limit,
        effective_from: super::already_in_force(),
    };
    admin::create_budget(&mut conn, &ctx(), new)
        .await
        .expect("budget");
}

/// One settle row, as stored.
#[derive(Debug, sqlx::FromRow)]
struct Row {
    amount_micros: i64,
    tokens: i64,
    flags: Vec<String>,
    outcome: Option<String>,
    provider: String,
    requested_model: Option<String>,
    response_model: Option<String>,
    detail: Option<String>,
}

async fn row(pool: &PgPool, id: &RequestId, kind: &str) -> Row {
    sqlx::query_as(
        "SELECT amount_micros, tokens, flags, outcome, provider, requested_model,
                response_model, usage_detail::text AS detail
         FROM ledger_entries WHERE request_id = $1 AND kind = $2",
    )
    .bind(id.as_str())
    .bind(kind)
    .fetch_one(pool)
    .await
    .expect("ledger row")
}

#[sqlx::test]
async fn a_forwarded_unpriced_model_holds_tokens_and_settles_its_real_tokens_at_nothing(
    pool: PgPool,
) {
    // Arrange: an org with a dollar budget, which the hold moves only
    // until settlement.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    org_budget(&pool, t.org, Some(1_000_000), None).await;
    let gate = openai_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let started = UtcDateTime::now();

    // Act: admit, then settle 30 in and 5 out from the response.
    let ticket = admit(&gate, &who, &id).await.expect("admitted");
    let reserve = row(&pool, &id, "reserve").await;
    let held = spent_on(&pool, &who, started).await;
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 8, fresh_outage());
    let usage = Usage {
        input_tokens: 30,
        output_tokens: 5,
        detail: UsageDetail::OpenAi(OpenAiUsage {
            service_tier: Some(OpenAiServiceTier::Default),
            ..OpenAiUsage::ZERO
        }),
        ..Usage::OPENAI_ZERO
    };
    sink.record(UsageRecord {
        provider: Some(OPENAI.into()),
        model: Some(FORWARDED.into()),
        alias: None,
        response_model: Some("gpt-5.4-nano-2026-03-17".into()),
        ..completed(&who, &id, ticket.clone(), usage)
    });
    writer.finish(Duration::from_secs(5)).await;

    // Assert: the ticket and its hold.
    assert!(ticket.unpriced);
    assert!(ticket.held > Micros::ZERO, "the dearest-rate reservation");
    assert_eq!(ticket.estimated_cost, Micros::ZERO);
    assert_eq!(ticket.held_tokens, held_tokens());
    assert_eq!(reserve.amount_micros, ticket.held.get());
    assert_eq!(reserve.tokens, held_tokens() as i64);
    assert_eq!(held, Some((ticket.held.get(), held_tokens() as i64)));
    // The settle row: real tokens, $0, flagged, the models in their columns.
    let settle = row(&pool, &id, "settle").await;
    assert_eq!(settle.amount_micros, 0);
    assert_eq!(settle.tokens, 35);
    assert_eq!(settle.outcome.as_deref(), Some("completed"));
    assert_eq!(settle.flags, ["unpriced"]);
    assert_eq!(settle.provider, OPENAI);
    assert_eq!(settle.requested_model.as_deref(), Some(FORWARDED));
    assert_eq!(
        settle.response_model.as_deref(),
        Some("gpt-5.4-nano-2026-03-17")
    );
    let detail: Value = serde_json::from_str(settle.detail.as_deref().expect("detail")).unwrap();
    assert_eq!(
        detail,
        json!({
            "reasoning_tokens": 0,
            "audio_input_tokens": 0,
            "audio_output_tokens": 0,
            "service_tier": "default",
            "unpriced": true,
        })
    );
    // Token counters moved by the real tokens; the dollar hold released.
    assert_eq!(spent_on(&pool, &who, started).await, Some((0, 35)));
}

#[sqlx::test]
async fn on_unknown_model_block_refuses_a_forwarded_unpriced_model_holding_nothing(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    let block = NewPolicy {
        org_id: t.org,
        team_id: None,
        on_store_unavailable: None,
        on_budget_exhausted: None,
        on_unknown_model: Some(UnknownModel::Block),
        enforcement: None,
        effective_from: super::already_in_force(),
    };
    admin::set_policy(&mut conn, &ctx(), block)
        .await
        .expect("policy");
    let gate = openai_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let refused = admit(&gate, &who, &RequestId::generate()).await;

    // Assert
    assert_eq!(refused.err(), Some(AdmitError::ModelNotPriced));
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 0);
    assert_eq!(spent_on(&pool, &who, UtcDateTime::now()).await, None);
}

#[sqlx::test]
async fn strict_refuses_a_forwarded_model_whose_tokens_do_not_fit(pool: PgPool) {
    // Arrange: a token budget one short of the hold.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    org_budget(&pool, t.org, None, Some(held_tokens() - 1)).await;
    let gate = openai_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let refused = admit(&gate, &who, &RequestId::generate()).await;

    // Assert
    assert_eq!(
        refused.err(),
        Some(AdmitError::Exhausted {
            scope: BudgetScope::Org,
            period: Period::Daily,
        })
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 0);
}

#[sqlx::test]
async fn strict_refuses_a_forwarded_model_whose_dearest_rate_hold_does_not_fit(pool: PgPool) {
    // Arrange: one micro-dollar, and tokens to spare.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    org_budget(&pool, t.org, Some(1), Some(held_tokens())).await;
    let gate = openai_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let refused = admit(&gate, &who, &RequestId::generate()).await;

    // Assert: a dollar budget gates it at admission.
    assert_eq!(
        refused.err(),
        Some(AdmitError::Exhausted {
            scope: BudgetScope::Org,
            period: Period::Daily,
        })
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM ledger_entries").await, 0);
}

#[sqlx::test]
async fn a_forwarded_request_whose_response_names_a_listed_model_settles_priced(pool: PgPool) {
    // Arrange: the server answered as a model the catalog lists (an alias).
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    org_budget(&pool, t.org, Some(1_000_000), None).await;
    let gate = openai_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let started = UtcDateTime::now();
    let ticket = admit(&gate, &who, &id).await.expect("admitted");
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 8, fresh_outage());
    let usage = Usage {
        input_tokens: 1_000,
        output_tokens: 1_000,
        detail: UsageDetail::OpenAi(OpenAiUsage {
            service_tier: Some(OpenAiServiceTier::Default),
            ..OpenAiUsage::ZERO
        }),
        ..Usage::OPENAI_ZERO
    };

    // Act
    sink.record(UsageRecord {
        provider: Some(OPENAI.into()),
        model: Some(FORWARDED.into()),
        alias: None,
        response_model: Some("gpt-6-luna".into()),
        ..completed(&who, &id, ticket.clone(), usage)
    });
    writer.finish(Duration::from_secs(5)).await;

    // Assert: Luna's price ($0.10 in, $0.50 out per million), not $0.
    let settle = row(&pool, &id, "settle").await;
    assert_eq!(settle.amount_micros, 100 + 500);
    assert!(settle.flags.is_empty(), "{:?}", settle.flags);
    assert_eq!(settle.outcome.as_deref(), Some("completed"));
    assert_eq!(spent_on(&pool, &who, started).await, Some((600, 2_000)));
}

#[sqlx::test]
async fn a_reaped_unpriced_hold_stays_at_its_dollar_estimate_flagged_hold_expired_not_unpriced(
    pool: PgPool,
) {
    // Arrange: a forwarded unpriced request admitted through the real gate
    // under a strict dollar budget, then never settled (a crash between the
    // reservation and its settlement), and left past a short lifetime.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    org_budget(&pool, t.org, Some(1_000_000), None).await;
    let gate = openai_gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let started = UtcDateTime::now();
    let ticket = admit(&gate, &who, &id).await.expect("admitted");
    let reserve = row(&pool, &id, "reserve").await;
    let before = spent_on(&pool, &who, started).await;
    let ttl = Duration::from_millis(50);
    tokio::time::sleep(ttl * 2).await;
    let timing = ReaperTiming {
        ttl,
        every: Duration::from_millis(10),
        lookback: Duration::from_secs(3600),
        window: Duration::from_secs(600),
        statement_timeout: Duration::from_secs(5),
    };
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), timing);

    // Act
    let reaped = reaper.pass().await.expect("pass");

    // Assert: the reserve held the dearest-rate dollar estimate and the
    // tokens, with no `unpriced` flag (settlement alone adds it).
    assert!(ticket.unpriced);
    assert!(ticket.held > Micros::ZERO, "the dearest-rate reservation");
    assert_eq!(reserve.amount_micros, ticket.held.get());
    assert_eq!(reserve.tokens, held_tokens() as i64);
    assert!(
        !reserve.flags.iter().any(|f| f == "unpriced"),
        "{:?}",
        reserve.flags
    );
    // The reaper settled it at the reserve's dollar estimate, not the $0 an
    // answered unpriced request settles at (docs/usage-accounting.md), with
    // the reserve's tokens and flags plus hold_expired, and not unpriced.
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].request_id, id.as_str());
    assert_eq!(reaped[0].amount_micros, ticket.held.get());
    let settle = row(&pool, &id, "settle").await;
    assert_eq!(settle.amount_micros, reserve.amount_micros);
    assert_ne!(settle.amount_micros, 0);
    assert_eq!(settle.tokens, reserve.tokens);
    assert_eq!(settle.outcome.as_deref(), Some(HOLD_EXPIRED));
    let mut expected = reserve.flags.clone();
    expected.push(HOLD_EXPIRED.to_owned());
    assert_eq!(settle.flags, expected);
    assert!(!settle.flags.iter().any(|f| f == "unpriced"));
    assert_eq!(settle.provider, OPENAI);
    assert_eq!(settle.requested_model.as_deref(), Some(FORWARDED));
    // No counter moved: the hold stays counted at its estimate.
    assert_eq!(before, Some((ticket.held.get(), held_tokens() as i64)));
    assert_eq!(spent_on(&pool, &who, started).await, before);
}
