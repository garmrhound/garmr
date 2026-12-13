//! An agent fleet: one org, 5 teams of 10 agents, each with its own key,
//! sending 5,000 requests 64 at a time. Every request shares the org's
//! counter rows, so this is the load that finds the per-org limits: how
//! fast admissions and settlements go, and whether the settlement queue
//! keeps up.
//!
//! Prints the measurements (`--nocapture`). They are recorded in the plan,
//! from a release build: `cargo test --release --test overshoot fleet --
//! --nocapture`. Only correctness is asserted.
//!
//! The agents retry a retryable `503` as SDKs do, so every request is
//! eventually admitted; how many were busy first depends on the machine.
//! On a small one the gate or the writer can find the pool too slow,
//! probe, and mark the store down: then requests are admitted from memory,
//! flagged `during_outage`, and their writes replayed. That is the designed
//! outage path, so the checks allow it once per run, but still require
//! every admitted request to settle and the ledger to equal the counters.
//! (On CI's 2-CPU runners the loose fleet is marked down once, near its
//! start: the writer's first connection and then its probe miss their
//! limits, starved of CPU. A follow-up in the 4b plan.) Unloaded, and in a
//! burst on one key, a healthy Postgres is never marked down.

use std::time::Duration;

use axum::http::StatusCode;
use garmr::policy::{BudgetExhausted, Enforcement};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::{
    harness::{
        self, Answer, Client, Gateway, Reply, assert_settled, mismatched_counters, one_at_a_time,
        percentile, scalar,
    },
    tenants::{self, DOLLAR},
};

const TEAMS: usize = 5;
const PER_TEAM: usize = 10;
const REQUESTS: usize = 5_000;
const CONCURRENCY: usize = 64;
/// Far above the run's spend (5,000 × about $0.06).
const ORG_CAP: i64 = 10_000 * DOLLAR;
/// The most times a fleet run may mark a healthy store down: once, as a
/// starved runner's probe can. More is the store flapping.
const MAX_STORE_DOWNS: u64 = 1;

fn per_second(count: usize, took: Duration) -> f64 {
    count as f64 / took.as_secs_f64()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

async fn fleet(options: PgPoolOptions, connect: PgConnectOptions, enforcement: Enforcement) {
    // Arrange
    let _load = one_at_a_time().await;
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let (org, keys) = tenants::fleet(&pool, "fleet", TEAMS, PER_TEAM, ORG_CAP).await;
    tenants::policy(&pool, org, enforcement, BudgetExhausted::Block).await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act
    let run = gateway
        .send(&keys, REQUESTS, CONCURRENCY, Client::LikeAnSdk)
        .await;
    let admits = gateway.admits.all();
    let finished = gateway.finish().await;
    let drain = finished.took;

    let settled_in = run.took + drain;
    let latencies = run.latencies();
    eprintln!(
        "[fleet] {enforcement:?}: {REQUESTS} requests, {CONCURRENCY} at a time, \
         {} keys in one org\n\
         [fleet]   admissions {:.0}/s; settlements {:.0}/s (drain after the last \
         reply {:.0} ms); deepest settlement queue {}\n\
         [fleet]   admit p50 {:.2} ms, p99 {:.2} ms; whole request p50 {:.2} ms, p99 {:.2} ms",
        keys.len(),
        per_second(REQUESTS, run.took),
        per_second(REQUESTS, settled_in),
        ms(drain),
        run.deepest_queue,
        ms(percentile(&admits, 50)),
        ms(percentile(&admits, 99)),
        ms(percentile(&latencies, 50)),
        ms(percentile(&latencies, 99)),
    );

    // Assert: every request admitted, once retried; every busy answer
    // retryable; every admitted one settled and accounted for.
    let admitted = run.count(StatusCode::OK);
    let busy = run.busy().count();
    eprintln!(
        "[fleet]   {admitted} admitted, {busy} busy answers retried; store marked down {} times",
        finished.store_downs
    );
    assert_eq!(
        admitted,
        REQUESTS,
        "every request admitted, once retried; the first answers that weren't: {:#?}",
        run.not_ok(5)
    );
    run.assert_busy_is_retryable();
    assert!(
        finished.store_downs <= MAX_STORE_DOWNS,
        "a healthy store marked down {} times",
        finished.store_downs
    );
    assert_eq!(finished.settlements_lost, 0, "no settlement given up");
    assert_settled(&pool, &run).await;
    let flagged = scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE cardinality(flags) > 0",
    )
    .await;
    let not_outage = scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE NOT flags <@ ARRAY['during_outage']",
    )
    .await;
    assert_eq!(not_outage, 0, "nothing over a limit or otherwise flagged");
    if finished.store_downs == 0 {
        assert_eq!(flagged, 0, "nothing admitted during an outage without one");
    } else {
        eprintln!("[fleet]   {flagged} ledger entries admitted from memory during the outage");
    }
    assert!(
        run.deepest_queue < config.database().expect("durable").settle_queue_entries,
        "the settlement queue never filled"
    );
    assert_eq!(
        mismatched_counters(&pool).await,
        0,
        "ledger equals counters"
    );
}

#[sqlx::test]
async fn a_strict_fleet_is_admitted_settled_and_accounted_for(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    fleet(options, connect, Enforcement::Strict).await;
}

#[sqlx::test]
async fn a_loose_fleet_is_admitted_settled_and_accounted_for(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    fleet(options, connect, Enforcement::Loose).await;
}

/// Requests for the unloaded latency run, one at a time.
const SEQUENTIAL: usize = 500;
/// First answers of the unloaded run that may be a retryable busy `503`
/// (`budget_unavailable`, `x-should-retry: true`): one in 500. A strict
/// request takes the org's nine counter locks, which the writer's
/// settlement of the request before it may still hold, so the
/// reservation's production bound (`database.reserve_timeout_ms`, 250 ms)
/// covers that transaction too. On CI's 2-CPU runner, shared with Postgres
/// in Docker and a debug build, a stall past it has happened (run
/// 49069421990, on a branch with #90's diagnostics: one such answer after
/// 251.8 ms in the strict run). That answer is the documented one for a
/// slow store, and the one an SDK retries; anything else, a second one, or
/// the store marked down, is still a finding.
const MAX_UNLOADED_BUSY: usize = 1;

async fn unloaded(options: PgPoolOptions, connect: PgConnectOptions, enforcement: Enforcement) {
    // Arrange
    let _load = one_at_a_time().await;
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let (org, keys) = tenants::fleet(&pool, "solo", 1, 1, ORG_CAP).await;
    tenants::policy(&pool, org, enforcement, BudgetExhausted::Block).await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act: first answers only; unloaded, a 503 is a finding beyond one
    // retryable busy answer (`MAX_UNLOADED_BUSY`).
    let run = gateway.send(&keys, SEQUENTIAL, 1, Client::Once).await;
    let admits = gateway.admits.all();
    let finished = gateway.finish().await;

    // Assert
    let busy: Vec<_> = run.replies.iter().filter(|r| is_busy(r)).collect();
    assert_eq!(
        run.count(StatusCode::OK) + busy.len(),
        SEQUENTIAL,
        "every first answer a 200 or a retryable busy 503; the first that weren't 200: {:#?}",
        run.not_ok(5)
    );
    assert!(
        busy.len() <= MAX_UNLOADED_BUSY,
        "at most {MAX_UNLOADED_BUSY} busy first answer unloaded: {busy:#?}"
    );
    if !busy.is_empty() {
        eprintln!("[latency] {enforcement:?}, one at a time: busy first answers {busy:#?}");
    }
    assert_eq!(finished.store_downs, 0, "a healthy store never marked down");
    let latencies = run.latencies();
    eprintln!(
        "[latency] {enforcement:?}, one at a time: admit p50 {:.2} ms, p99 {:.2} ms; \
         whole request p50 {:.2} ms, p99 {:.2} ms",
        ms(percentile(&admits, 50)),
        ms(percentile(&admits, 99)),
        ms(percentile(&latencies, 50)),
        ms(percentile(&latencies, 99)),
    );
}

/// The answer a reservation past its bound gets: a `503` `api_error`,
/// `budget_unavailable`, that the gateway says to retry.
fn is_busy(reply: &Reply) -> bool {
    reply.retryable()
        && reply.error_type.as_deref() == Some("api_error")
        && reply.reason.as_deref() == Some("budget_unavailable")
}

#[sqlx::test]
async fn strict_admission_latency_one_request_at_a_time(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    unloaded(options, connect, Enforcement::Strict).await;
}

#[sqlx::test]
async fn loose_admission_latency_one_request_at_a_time(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    unloaded(options, connect, Enforcement::Loose).await;
}

/// Requests sent at once on one key.
const BURST: usize = 200;
/// The most of a burst whose first answer may be a retryable `503`. Before
/// admission queued for connections, about a third were.
const MAX_BUSY_FIRST_TIME_PERCENT: usize = 10;

#[sqlx::test]
async fn a_strict_burst_on_one_key_waits_for_a_connection_rather_than_failing(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    // Arrange: plenty of budget, so only capacity could refuse.
    let _load = one_at_a_time().await;
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let (_, keys) = tenants::fleet(&pool, "burst", 1, 1, ORG_CAP).await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act
    let run = gateway.send(&keys, BURST, BURST, Client::LikeAnSdk).await;
    let finished = gateway.finish().await;

    // Assert: queued for connections rather than cut off at the 250 ms
    // reservation timeout (before the fix, about a third got 503s). A few
    // may still wait past the 2 s connection limit or a lock wait on a
    // loaded machine, and are retried; the release-build capacity run
    // measures how many.
    let admitted = run.count(StatusCode::OK);
    let busy_first_time = run.busy_first_time();
    let busy = run.busy().count();
    eprintln!(
        "[burst] {admitted} of {BURST} admitted; {busy_first_time} busy the first time, \
         {busy} busy answers retried; store marked down {} times",
        finished.store_downs
    );
    assert!(
        busy_first_time * 100 <= BURST * MAX_BUSY_FIRST_TIME_PERCENT,
        "{busy_first_time} of {BURST} busy the first time: cut off rather than queued"
    );
    assert_eq!(
        admitted,
        BURST,
        "every request admitted, once retried; the first answers that weren't: {:#?}",
        run.not_ok(5)
    );
    run.assert_busy_is_retryable();
    assert_eq!(finished.store_downs, 0, "a healthy store never marked down");
    assert_settled(&pool, &run).await;
    assert_eq!(
        mismatched_counters(&pool).await,
        0,
        "ledger equals counters"
    );
}
