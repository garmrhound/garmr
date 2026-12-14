//! Settlement: `LedgerSink` and its writer move each request's counters from
//! its estimate to what it really used, in strict and loose mode.
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

use crate::control::fixtures;

mod alias_fallback;
mod claims;
mod decision_expiry;
mod decisions;
mod detail;
mod drain;
mod failpoints;
mod far_zone;
mod free_model;
mod near_zone;
mod reaper;
mod resync;
mod settle_failpoints;
mod three_gateways;
#[cfg(feature = "mcp")]
mod tool_calls;
mod two_zone;
mod unpriced;

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use fixtures::{ALICE_KEY, catalog, conn, ctx, tenant};
use garmr::{
    AppState,
    admin::{self, BudgetLimit, BudgetTarget, NewBudget, NewPolicy},
    budget::{
        Admission, AdmitError, AdmitFacts, AdmitRequest, BudgetGate, BudgetScope, RequestFacts,
    },
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    control::ControlCache,
    identity::{Identity, hash_key},
    money::Micros,
    period::Period,
    policy::Enforcement,
    pricing::Priced,
    provider::Upstream,
    record::{BodyEnd, UsageRecord, UsageSink},
    request_id::RequestId,
    shutdown,
    store::{Outage, PgBudgetGate, PgStore, ledger},
    usage::{StreamOutcome, Usage},
};
use http_body_util::BodyExt;
use sqlx::PgPool;
use time::{Duration as TimeDuration, OffsetDateTime, UtcDateTime};
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const MODEL: &str = "claude-haiku-5-5";
const BODY: &str = r#"{"model":"claude-haiku-5-5","max_tokens":1000,"messages":[]}"#;

/// Outage state for a test that never loses Postgres.
fn fresh_outage() -> Arc<Outage> {
    Arc::new(Outage::new(64))
}

async fn cache(pool: &PgPool) -> Arc<ControlCache> {
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    Arc::new(ControlCache::new(snapshot))
}

async fn gate(pool: &PgPool) -> PgBudgetGate {
    let store = PgStore::from_pool(pool.clone());
    PgBudgetGate::new(
        store,
        cache(pool).await,
        10,
        Duration::from_secs(5),
        fresh_outage(),
    )
}

async fn identity(pool: &PgPool, key: &str) -> Arc<Identity> {
    cache(pool)
        .await
        .snapshot()
        .lookup(&hash_key(key), OffsetDateTime::now_utc())
        .expect("key is usable")
}

async fn admit_at(
    gate: &PgBudgetGate,
    who: &Identity,
    id: &RequestId,
    at: UtcDateTime,
) -> Result<Admission, AdmitError> {
    let facts = RequestFacts::parse(BODY.as_bytes()).expect("facts");
    gate.admit(AdmitRequest {
        forwarded: false,
        alternates: &[],
        request_id: id,
        identity: who,
        provider: garmr::provider::ANTHROPIC,
        facts: &AdmitFacts::from(facts.clone()),
        body_len: BODY.len(),
        started_at: at,
    })
    .await
}

/// The record a completed 200 with `usage` produces.
fn completed(
    who: &Arc<Identity>,
    id: &RequestId,
    admission: Admission,
    usage: Usage,
) -> UsageRecord {
    UsageRecord {
        request_id: id.as_str().to_owned(),
        identity: Arc::clone(who),
        provider: Some("anthropic".into()),
        model: Some(MODEL.into()),
        alias: None,
        response_model: Some(MODEL.into()),
        status: Some(StatusCode::OK),
        upstream_status: Some(StatusCode::OK),
        stream: false,
        usage: Some(usage),
        outcome: Some(StreamOutcome::Completed),
        body_end: Some(BodyEnd::Complete),
        usage_uncertain: false,
        latency: Duration::from_millis(5),
        admission: Some(admission),
        upstream_request_id: Some("req_011CUpstream".into()),
        decisions: Vec::new(),
        #[cfg(feature = "mcp")]
        tool_call_outcome: None,
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::ANTHROPIC_ZERO
    }
}

/// What `usage` really costs on the test model.
fn actual(admission: &Admission, usage: &Usage) -> i64 {
    match admission
        .prices
        .as_ref()
        .expect("book")
        .price(Some(MODEL), usage, admission.started_at)
    {
        Priced::Cost { amount, .. } => amount.get(),
        Priced::Unpriced(why) => panic!("unpriced: {why:?}"),
    }
}

/// (micros, tokens) on `who`'s membership counter for the day `at` is in.
async fn spent_on(pool: &PgPool, who: &Identity, at: UtcDateTime) -> Option<(i64, i64)> {
    sqlx::query_as(
        "SELECT spent_micros, spent_tokens FROM spend_counters
         WHERE subject_kind = 'membership' AND subject_id = $1 AND period = 'daily'
           AND period_start = $2",
    )
    .bind(who.membership_id)
    .bind(at.date())
    .fetch_optional(pool)
    .await
    .expect("counter")
}

async fn count(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("count")
}

/// How long before the test the policies and budgets it writes start.
///
/// Left to default, a version starts at Postgres's `clock_timestamp()`, but
/// the tests admit at the host's clock. The compose Postgres runs in a VM
/// whose clock drifts from the host's; once it leads by more than the few
/// tens of milliseconds between writing a version and admitting, the version
/// starts after the instant the test admits at and is not yet in force (the
/// loose tests then see `Strict`). An explicit start from the host's clock,
/// well in the past, takes the database clock out of the tests.
const IN_FORCE_FOR: TimeDuration = TimeDuration::hours(1);

/// The start for a test's policy or budget: [`IN_FORCE_FOR`] ago, by the
/// host's clock, the one the test admits at.
fn already_in_force() -> Option<OffsetDateTime> {
    Some(OffsetDateTime::now_utc() - IN_FORCE_FOR)
}

async fn budget(pool: &PgPool, org: Uuid, micros: i64) {
    let mut conn = conn(pool).await;
    let limit = BudgetLimit::new(Some(Micros::new(micros)), None).expect("limit");
    let new = NewBudget {
        org_id: org,
        target: BudgetTarget::Org,
        period: Period::Daily,
        limit,
        effective_from: already_in_force(),
    };
    admin::create_budget(&mut conn, &ctx(), new)
        .await
        .expect("budget");
}

/// A daily dollar cap on `team`, the budgets the `x-garmr-budget-*`
/// headers show (never the org's).
async fn team_budget(pool: &PgPool, org: Uuid, team: Uuid, micros: i64) {
    let mut conn = conn(pool).await;
    let limit = BudgetLimit::new(Some(Micros::new(micros)), None).expect("limit");
    let new = NewBudget {
        org_id: org,
        target: BudgetTarget::Team(team),
        period: Period::Daily,
        limit,
        effective_from: already_in_force(),
    };
    admin::create_budget(&mut conn, &ctx(), new)
        .await
        .expect("team budget");
}

/// What the response headers would show left of the tightest dollar budget.
fn headers_left(admission: &Admission) -> i64 {
    admission
        .view
        .tightest_usd()
        .expect("a dollar budget is shown")
        .remaining
        .get()
}

async fn loose(pool: &PgPool, org: Uuid) {
    let mut conn = conn(pool).await;
    let new = NewPolicy {
        org_id: org,
        team_id: None,
        on_store_unavailable: None,
        on_budget_exhausted: None,
        on_unknown_model: None,
        enforcement: Some(Enforcement::Loose),
        effective_from: already_in_force(),
    };
    admin::set_policy(&mut conn, &ctx(), new)
        .await
        .expect("policy");
}

#[sqlx::test]
async fn a_strict_hold_settles_down_to_the_real_cost(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();
    let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    assert!(admission.held.get() > cost, "the estimate is the bigger");
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());

    // Act
    sink.record(completed(&who, &id, admission, used));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    assert_eq!(spent_on(&pool, &who, now).await, Some((cost, 52)));
    let settle: (i64, String, Option<String>, String) = sqlx::query_as(
        "SELECT amount_micros, outcome, upstream_request_id, enforcement
         FROM ledger_entries WHERE kind = 'settle'",
    )
    .fetch_one(&pool)
    .await
    .expect("settle");
    assert_eq!(
        settle,
        (
            cost,
            "completed".into(),
            Some("req_011CUpstream".into()),
            "strict".into()
        )
    );
}

/// Shutdown's worst case for a healthy store: the drain took all of its
/// time, so the flush has only what is left of the deadline.
#[sqlx::test]
async fn a_healthy_writer_loses_nothing_in_the_flush_left_after_a_full_drain(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let mut records = Vec::new();
    for _ in 0..50 {
        let id = RequestId::generate();
        let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
        records.push(completed(&who, &id, admission, usage(40, 12)));
    }
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 64, fresh_outage());

    // Act
    for record in records {
        sink.record(record);
    }
    drop(sink);
    writer
        .finish(shutdown::DEADLINE - shutdown::DRAIN_LIMIT)
        .await;

    // Assert
    let settled: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ledger_entries WHERE kind = 'settle'")
            .fetch_one(&pool)
            .await
            .expect("count");
    assert_eq!(settled, 50);
}

#[sqlx::test]
async fn a_replayed_settlement_changes_nothing(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();
    let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    let record = completed(&who, &id, admission, used);
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());

    // Act
    sink.record(record.clone());
    sink.record(record);
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    assert_eq!(spent_on(&pool, &who, now).await, Some((cost, 52)));
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(&pool, settles).await, 1);
}

#[sqlx::test]
async fn a_request_settles_into_the_period_it_started_in(pool: PgPool) {
    // Arrange: started yesterday, settled today.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let yesterday = UtcDateTime::now() - TimeDuration::days(1);
    let admission = admit_at(&gate, &who, &id, yesterday)
        .await
        .expect("admitted");
    let used = usage(40, 12);
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());

    // Act
    sink.record(completed(&who, &id, admission, used));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: priced as of its start (which may predate the catalog's
    // prices, and then counts at the estimate), and counted to that day.
    let (micros, _) = spent_on(&pool, &who, yesterday).await.expect("yesterday");
    assert!(micros > 0);
    assert_eq!(spent_on(&pool, &who, UtcDateTime::now()).await, None);
}

#[sqlx::test]
async fn an_unknown_response_model_or_a_cut_short_stream_keeps_the_estimate(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());
    let mut held = 0;

    // Act
    for unknown_model in [true, false] {
        let id = RequestId::generate();
        let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
        held += admission.held.get();
        let record = completed(&who, &id, admission, usage(40, 12));
        let record = if unknown_model {
            UsageRecord {
                response_model: Some("claude-from-the-future".into()),
                ..record
            }
        } else {
            UsageRecord {
                outcome: Some(StreamOutcome::Truncated),
                body_end: Some(BodyEnd::ClientGone),
                ..record
            }
        };
        sink.record(record);
    }
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, held, "both counted at their estimates");
}

#[sqlx::test]
async fn a_full_queue_overcounts_but_never_undercounts(pool: PgPool) {
    // Arrange: room for one settlement; five arrive before the writer runs.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let mut records = Vec::new();
    let (mut held, mut cost) = (0, 0);
    for _ in 0..5 {
        let id = RequestId::generate();
        let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
        held = admission.held.get();
        cost = actual(&admission, &usage(40, 12));
        records.push(completed(&who, &id, admission, usage(40, 12)));
    }
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 1, fresh_outage());

    // Act: no await between sends, so the writer can't drain in between.
    for record in records {
        sink.record(record);
    }
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: one settled to its cost; four stay held at their estimate.
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, cost + 4 * held);
    assert!(micros >= 5 * cost, "never below what was really used");
}

#[sqlx::test]
async fn loose_spend_accumulates_and_then_refuses(pool: PgPool) {
    // Arrange: a loose org with a daily cap of three requests' real cost.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    loose(&pool, t.org).await;
    let gate_probe = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let probe = admit_at(
        &gate_probe,
        &who,
        &RequestId::generate(),
        UtcDateTime::now(),
    )
    .await
    .expect("probe");
    let cost = actual(&probe, &usage(40, 12));
    budget(&pool, t.org, cost * 3).await;
    let gate = gate(&pool).await;
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());
    let now = UtcDateTime::now();

    // Act: three requests fit; each settles before the next.
    for _ in 0..3 {
        let id = RequestId::generate();
        let admission = admit_at(&gate, &who, &id, now).await.expect("room left");
        assert_eq!(admission.enforcement, Enforcement::Loose);
        sink.record(completed(&who, &id, admission, usage(40, 12)));
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;
    let fourth = admit_at(&gate, &who, &RequestId::generate(), now).await;

    // Assert
    let (micros, tokens) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!((micros, tokens), (cost * 3, 52 * 3));
    assert_eq!(
        fourth.map(|_| ()),
        Err(AdmitError::Exhausted {
            scope: BudgetScope::Org,
            period: Period::Daily,
        })
    );
    let rows = "SELECT count(*) FROM ledger_entries WHERE enforcement = 'loose'";
    assert_eq!(
        count(&pool, rows).await,
        6,
        "a zero reserve and a settle each"
    );
}

#[sqlx::test]
async fn a_request_through_the_gateway_reserves_then_settles(pool: PgPool) {
    // Arrange: the real router, gate and sink, against a fake Anthropic.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("request-id", "req_011CUpstream")
                .set_body_json(serde_json::json!({
                    "type": "message",
                    "model": MODEL,
                    "usage": {"input_tokens": 40, "output_tokens": 12},
                })),
        )
        .mount(&upstream)
        .await;
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n[upstream]\nbase_url = \"{}\"\n",
        upstream.uri()
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".into()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .expect("config");
    let cache = cache(&pool).await;
    let store = PgStore::from_pool(pool.clone());
    let gate = PgBudgetGate::new(
        store.clone(),
        Arc::clone(&cache),
        10,
        Duration::from_secs(5),
        fresh_outage(),
    );
    let (sink, writer) = ledger(store, 16, fresh_outage());
    let upstream = Upstream::new(config.upstream.as_ref().unwrap()).expect("upstream");
    let state = AppState::new(cache, upstream, Arc::new(gate))
        .expect("state")
        .with_usage_sink(Arc::new(garmr::record::outbox::Outbox::gateway(
            None,
            Arc::new(sink),
        )));
    let app = build_app(state);
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header("content-type", "application/json")
        .body(Body::from(BODY))
        .unwrap();

    // Act
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let cost = response.headers()["x-garmr-cost-usd"].clone();
    let basis = response.headers()["x-garmr-cost-basis"].clone();
    response.into_body().collect().await.expect("body");
    drop(app);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    assert_eq!(status, StatusCode::OK);
    let settled: i64 =
        sqlx::query_scalar("SELECT amount_micros FROM ledger_entries WHERE kind = 'settle'")
            .fetch_one(&pool)
            .await
            .expect("settle entry");
    assert!(settled > 0);
    assert_eq!(
        cost.to_str().expect("ascii"),
        format!("{}.{:06}", settled / 1_000_000, settled % 1_000_000),
        "the header is the ledger's settled cost"
    );
    assert_eq!(basis, "settled");
    let kinds: Vec<String> = sqlx::query_scalar("SELECT kind FROM ledger_entries ORDER BY kind")
        .fetch_all(&pool)
        .await
        .expect("entries");
    assert_eq!(kinds, ["reserve", "settle"]);
    let who = identity(&pool, ALICE_KEY).await;
    let (_, tokens) = spent_on(&pool, &who, UtcDateTime::now())
        .await
        .expect("counter");
    assert_eq!(tokens, 52, "settled to what Anthropic reported");
}

#[sqlx::test]
async fn shutdown_writes_what_was_queued_even_while_a_sink_lives_on(pool: PgPool) {
    // Arrange: a sink still alive at shutdown, as a connection task the
    // drain cut short would hold.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let first = RequestId::generate();
    let late = RequestId::generate();
    let first_ticket = admit_at(&gate, &who, &first, now).await.expect("first");
    let late_ticket = admit_at(&gate, &who, &late, now).await.expect("late");
    let late_hold = late_ticket.held.get();
    let cost = actual(&first_ticket, &usage(40, 12));
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());
    sink.record(completed(&who, &first, first_ticket, usage(40, 12)));

    // Act
    let started = std::time::Instant::now();
    writer.finish(Duration::from_secs(5)).await;
    let took = started.elapsed();
    sink.record(completed(&who, &late, late_ticket, usage(40, 12)));
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Assert: finished promptly, wrote the queued one, refused the late one
    // (whose strict hold stays at its estimate).
    assert!(took < Duration::from_secs(2), "finish took {took:?}");
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, cost + late_hold);
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(&pool, settles).await, 1);
}

/// Holds `who`'s nine counter rows locked in a transaction of its own, so
/// the writer's next write waits and later settlements pile up behind it.
/// The rows must exist (a strict admission or an earlier settle made them).
async fn hold_counters(
    pool: &PgPool,
    who: &Identity,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM spend_counters WHERE subject_id IN ($1, $2, $3) FOR NO KEY UPDATE")
        .bind(who.org_id)
        .bind(who.team_id)
        .bind(who.membership_id)
        .execute(&mut *tx)
        .await
        .expect("lock");
    tx
}

/// How long the counters stay held: the writer's first write waits on
/// them (well inside its 2 s lock timeout) while the rest queue up.
const HOLD_FOR: Duration = Duration::from_millis(300);

const BATCHED: usize = 20;

#[sqlx::test]
async fn settlements_queued_together_move_the_counters_by_their_sum(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let mut tickets = Vec::new();
    for _ in 0..BATCHED {
        let id = RequestId::generate();
        let ticket = admit_at(&gate, &who, &id, now).await.expect("admitted");
        tickets.push((id, ticket));
    }
    let cost = actual(&tickets[0].1, &usage(40, 12));
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 64, fresh_outage());
    let held = hold_counters(&pool, &who).await;

    // Act
    for (id, ticket) in tickets {
        sink.record(completed(&who, &id, ticket, usage(40, 12)));
    }
    tokio::time::sleep(HOLD_FOR).await;
    held.commit().await.expect("release");
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(&pool, settles).await, BATCHED as i64);
    let (micros, tokens) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(
        micros,
        cost * BATCHED as i64,
        "every hold settled to the real cost"
    );
    assert_eq!(tokens, 52 * BATCHED as i64);
    // `at` is each transaction's start time, so settles written together
    // share it: far fewer distinct values than settlements means batches.
    let transactions = count(
        &pool,
        "SELECT count(DISTINCT at) FROM ledger_entries WHERE kind = 'settle'",
    )
    .await;
    assert!(
        transactions < BATCHED as i64 / 2,
        "{transactions} transactions"
    );
}

#[sqlx::test]
async fn one_bad_settlement_among_queued_ones_does_not_stop_the_others(pool: PgPool) {
    // Arrange: one settlement whose reserve was never written (an orphan,
    // which the ledger refuses), queued among good ones.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let mut tickets = Vec::new();
    for _ in 0..BATCHED {
        let id = RequestId::generate();
        let ticket = admit_at(&gate, &who, &id, now).await.expect("admitted");
        tickets.push((id, ticket));
    }
    let orphan_ticket = tickets[0].1.clone();
    let cost = actual(&tickets[0].1, &usage(40, 12));
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 64, fresh_outage());
    let held = hold_counters(&pool, &who).await;

    // Act
    for (i, (id, ticket)) in tickets.into_iter().enumerate() {
        if i == BATCHED / 2 {
            let orphan = RequestId::generate();
            sink.record(completed(
                &who,
                &orphan,
                orphan_ticket.clone(),
                usage(40, 12),
            ));
        }
        sink.record(completed(&who, &id, ticket, usage(40, 12)));
    }
    tokio::time::sleep(HOLD_FOR).await;
    held.commit().await.expect("release");
    writer.finish(Duration::from_secs(5)).await;

    // Assert: the good ones settled, the orphan was refused.
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(&pool, settles).await, BATCHED as i64);
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, cost * BATCHED as i64);
}

#[sqlx::test]
async fn loose_settlements_queued_together_write_their_reserves_and_counts(pool: PgPool) {
    // Arrange: one loose settlement first, so the counters exist to hold.
    let mut conn = conn(&pool).await;
    let tenant = tenant(&mut conn, "acme", ALICE_KEY).await;
    budget(&pool, tenant.org, 100 * 1_000_000).await;
    loose(&pool, tenant.org).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let mut tickets = Vec::new();
    for _ in 0..=BATCHED {
        let id = RequestId::generate();
        let ticket = admit_at(&gate, &who, &id, now).await.expect("admitted");
        assert_eq!(ticket.enforcement, Enforcement::Loose);
        tickets.push((id, ticket));
    }
    let cost = actual(&tickets[0].1, &usage(40, 12));
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 64, fresh_outage());
    let (first_id, first) = tickets.remove(0);
    sink.record(completed(&who, &first_id, first, usage(40, 12)));
    while spent_on(&pool, &who, now).await.is_none() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let held = hold_counters(&pool, &who).await;

    // Act
    for (id, ticket) in tickets {
        sink.record(completed(&who, &id, ticket, usage(40, 12)));
    }
    tokio::time::sleep(HOLD_FOR).await;
    held.commit().await.expect("release");
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let total = BATCHED as i64 + 1;
    let reserves =
        "SELECT count(*) FROM ledger_entries WHERE kind = 'reserve' AND amount_micros = 0";
    assert_eq!(count(&pool, reserves).await, total);
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(&pool, settles).await, total);
    let (micros, tokens) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, cost * total);
    assert_eq!(tokens, 52 * total);
}

#[sqlx::test]
async fn a_settlement_queued_twice_counts_once(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let mut tickets = Vec::new();
    for _ in 0..BATCHED {
        let id = RequestId::generate();
        let ticket = admit_at(&gate, &who, &id, now).await.expect("admitted");
        tickets.push((id, ticket));
    }
    let cost = actual(&tickets[0].1, &usage(40, 12));
    let (repeat_id, repeat_ticket) = (tickets[3].0.clone(), tickets[3].1.clone());
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 64, fresh_outage());
    let held = hold_counters(&pool, &who).await;

    // Act
    for (id, ticket) in tickets {
        sink.record(completed(&who, &id, ticket, usage(40, 12)));
    }
    sink.record(completed(&who, &repeat_id, repeat_ticket, usage(40, 12)));
    tokio::time::sleep(HOLD_FOR).await;
    held.commit().await.expect("release");
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(&pool, settles).await, BATCHED as i64);
    let (micros, _) = spent_on(&pool, &who, now).await.expect("counter");
    assert_eq!(micros, cost * BATCHED as i64, "the repeat moved nothing");
}
