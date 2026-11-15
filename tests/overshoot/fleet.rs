//! An agent fleet: one org, 5 teams of 10 agents, each with its own key,
//! sending 5,000 requests 64 at a time. Every request shares the org's
//! counter rows, so this is the load that finds the per-org limits: how
//! fast admissions and settlements go, and whether the settlement queue
//! keeps up.
//!
//! Prints the measurements (`--nocapture`). They are recorded in the plan,
//! from a release build: `cargo test --release --test overshoot fleet --
//! --nocapture`. Only correctness is asserted.

use std::time::Duration;

use axum::http::StatusCode;
use garmr::policy::{BudgetExhausted, Enforcement};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::{
    harness::{self, Answer, Gateway, mismatched_counters, percentile, scalar},
    tenants::{self, DOLLAR},
};

const TEAMS: usize = 5;
const PER_TEAM: usize = 10;
const REQUESTS: usize = 5_000;
const CONCURRENCY: usize = 64;
/// Far above the run's spend (5,000 × about $0.06).
const ORG_CAP: i64 = 10_000 * DOLLAR;

fn per_second(count: usize, took: Duration) -> f64 {
    count as f64 / took.as_secs_f64()
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

async fn fleet(options: PgPoolOptions, connect: PgConnectOptions, enforcement: Enforcement) {
    // Arrange
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let (org, keys) = tenants::fleet(&pool, "fleet", TEAMS, PER_TEAM, ORG_CAP).await;
    tenants::policy(&pool, org, enforcement, BudgetExhausted::Block).await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act
    let run = gateway.send(&keys, REQUESTS, CONCURRENCY).await;
    let admits = gateway.admits.all();
    let drain = gateway.finish().await;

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

    // Assert: every request admitted or turned away with a retryable 503
    // (a capacity limit: how many depends on the machine, and the capacity
    // run measures it), and every admitted one settled and accounted for.
    let admitted = run.count(StatusCode::OK);
    let busy = run.count(StatusCode::SERVICE_UNAVAILABLE);
    eprintln!("[fleet]   {admitted} admitted, {busy} turned away busy");
    assert_eq!(admitted + busy, REQUESTS, "only 200s and retryable 503s");
    assert!(admitted * 10 >= REQUESTS * 9, "at least 90% admitted");
    let admitted = i64::try_from(admitted).expect("small");
    let reserves = scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE kind = 'reserve'",
    )
    .await;
    let settles = scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'",
    )
    .await;
    assert_eq!(
        (reserves, settles),
        (admitted, admitted),
        "every admitted request settled; no settlement lost"
    );
    let flagged = scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE cardinality(flags) > 0",
    )
    .await;
    assert_eq!(
        flagged, 0,
        "nothing over a limit or admitted during an outage"
    );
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

async fn unloaded(options: PgPoolOptions, connect: PgConnectOptions, enforcement: Enforcement) {
    // Arrange
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let (org, keys) = tenants::fleet(&pool, "solo", 1, 1, ORG_CAP).await;
    tenants::policy(&pool, org, enforcement, BudgetExhausted::Block).await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act
    let run = gateway.send(&keys, SEQUENTIAL, 1).await;
    let admits = gateway.admits.all();
    gateway.finish().await;

    // Assert
    assert_eq!(run.count(StatusCode::OK), SEQUENTIAL);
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

#[sqlx::test]
async fn a_strict_burst_on_one_key_waits_for_a_connection_rather_than_failing(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    // Arrange: plenty of budget, so only capacity could refuse.
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let (_, keys) = tenants::fleet(&pool, "burst", 1, 1, ORG_CAP).await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act
    let run = gateway.send(&keys, BURST, BURST).await;
    gateway.finish().await;

    // Assert: queued for connections rather than cut off at the 250 ms
    // reservation timeout (before the fix, about a third got 503s). A few
    // may still wait past the 2 s connection limit on a loaded machine;
    // the release-build capacity run measures how many.
    let admitted = run.count(StatusCode::OK);
    let busy = run.count(StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(admitted + busy, BURST, "only 200s and retryable 503s");
    assert!(
        admitted * 100 >= BURST * 95,
        "{admitted} of {BURST} admitted"
    );
}
