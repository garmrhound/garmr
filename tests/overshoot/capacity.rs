//! Capacity sweep: where the current design's limits are. Not run by
//! default; it prints tables for the plan:
//!
//! `cargo test --release --test overshoot capacity -- --ignored --nocapture --test-threads 1`
//!
//! Budgets are far from their caps throughout, so every refusal or 503 is
//! a capacity limit, not a budget. Each step settles fully before the next.

use std::time::Duration;

use axum::http::StatusCode;
use garmr::{
    config::Config,
    policy::{BudgetExhausted, Enforcement},
};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};

use crate::{
    harness::{self, Answer, Client, Gateway, one_at_a_time, percentile},
    latency_proxy::{self, Delay},
    tenants::{self, DOLLAR},
};

const ORG_CAP: i64 = 1_000_000 * DOLLAR;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

/// Sends one step's requests through a fresh gateway and prints a row.
async fn step(
    pool: &PgPool,
    config: &Config,
    keys: &[String],
    total: usize,
    concurrency: usize,
    label: &str,
) {
    let gateway = Gateway::start(pool, config).await;
    gateway.open_far_zone(keys).await;
    let before = gateway.far_zone_admissions();
    let run = gateway.send(keys, total, concurrency, Client::Once).await;
    let admits = gateway.admits.all();
    let from_memory = if config.database().expect("durable").two_zone_strict {
        (gateway.far_zone_admissions() - before).to_string()
    } else {
        "-".to_string()
    };
    let drain = gateway.finish().await.took;
    let rate = total as f64 / run.took.as_secs_f64();
    let settled = total as f64 / (run.took + drain).as_secs_f64();
    eprintln!(
        "| {label} | {concurrency} | {total} | {rate:.0} | {settled:.0} | {:.2} | {:.2} | {} | {} | {} | {} | {from_memory} |",
        ms(percentile(&admits, 50)),
        ms(percentile(&admits, 99)),
        run.count(StatusCode::OK),
        run.count(StatusCode::FORBIDDEN),
        run.count(StatusCode::SERVICE_UNAVAILABLE),
        run.deepest_queue,
    );
}

fn header(title: &str) {
    eprintln!(
        "\n{title}\n| run | at once | requests | admitted/s | settled/s | admit p50 ms | \
         admit p99 ms | 200 | 403 | 503 | deepest queue | from memory |\n\
         |---|---|---|---|---|---|---|---|---|---|---|---|"
    );
}

/// The fake Anthropic, the config and a pool, through the delay proxy if
/// `GARMR_TEST_PG_DELAY_US` is set. Prints the round trip it measured.
async fn setup(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) -> (wiremock::MockServer, Config, PgPool) {
    setup_with(options, connect, "").await
}

/// As [`setup`], with `database` added to the config's `[database]`.
async fn setup_with(
    options: PgPoolOptions,
    connect: PgConnectOptions,
    database: &str,
) -> (wiremock::MockServer, Config, PgPool) {
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config_with(&upstream.uri(), database);
    let delay = Delay::from_env();
    let connect = latency_proxy::through_proxy(connect, delay);
    let pool = harness::pool(options, connect, &config).await;
    let round_trip = latency_proxy::measured_round_trip(&pool).await;
    eprintln!(
        "\n[capacity] Postgres delay {delay:?}; measured round trip {:.2} ms",
        ms(round_trip)
    );
    (upstream, config, pool)
}

async fn concurrency_sweep(
    options: PgPoolOptions,
    connect: PgConnectOptions,
    enforcement: Enforcement,
) {
    let _load = one_at_a_time().await;
    let (_upstream, config, pool) = setup(options, connect).await;
    let (org, keys) = tenants::fleet(&pool, "fleet", 5, 10, ORG_CAP).await;
    tenants::policy(&pool, org, enforcement, BudgetExhausted::Block).await;
    header(&format!("{enforcement:?}: one org, 50 keys"));
    for (concurrency, total) in CONCURRENCY_STEPS {
        let label = format!("{enforcement:?}");
        step(&pool, &config, &keys, total, concurrency, &label).await;
    }
}

/// (requests at once, requests) for each step of a concurrency sweep.
const CONCURRENCY_STEPS: [(usize, usize); 4] = [(1, 200), (4, 400), (16, 800), (64, 800)];

#[sqlx::test]
#[ignore = "capacity measurement; run by hand"]
async fn capacity_strict_two_zone_by_concurrency(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    // The hard cap with `two_zone_strict` off, then on, each step in turn
    // on a fresh gateway (the far zone opened first), one org far from its
    // cap: what the far zone does to one org's admissions per second.
    let _load = one_at_a_time().await;
    let (upstream, off, pool) = setup(options, connect).await;
    let on = harness::config_with(&upstream.uri(), "two_zone_strict = true");
    let (org, keys) = tenants::fleet(&pool, "fleet", 5, 10, ORG_CAP).await;
    tenants::policy(&pool, org, Enforcement::Strict, BudgetExhausted::Block).await;
    header("Strict, two_zone_strict off and on: one org, 50 keys");
    for (concurrency, total) in CONCURRENCY_STEPS {
        step(&pool, &off, &keys, total, concurrency, "off").await;
        step(&pool, &on, &keys, total, concurrency, "on").await;
    }
}

#[sqlx::test]
#[ignore = "capacity measurement; run by hand"]
async fn capacity_strict_by_concurrency(options: PgPoolOptions, connect: PgConnectOptions) {
    concurrency_sweep(options, connect, Enforcement::Strict).await;
}

#[sqlx::test]
#[ignore = "capacity measurement; run by hand"]
async fn capacity_loose_by_concurrency(options: PgPoolOptions, connect: PgConnectOptions) {
    concurrency_sweep(options, connect, Enforcement::Loose).await;
}

#[sqlx::test]
#[ignore = "capacity measurement; run by hand"]
async fn capacity_strict_by_number_of_orgs(options: PgPoolOptions, connect: PgConnectOptions) {
    let _load = one_at_a_time().await;
    let (_upstream, config, pool) = setup(options, connect).await;
    let mut by_org = Vec::new();
    for o in 0..8 {
        let (_, keys) = tenants::fleet(&pool, &format!("org{o}"), 1, 10, ORG_CAP).await;
        by_org.push(keys);
    }
    header("Strict: 16 at a time per org, keys interleaved across orgs");
    for orgs in [1, 2, 4, 8] {
        // Key i of each org in turn, so every org is busy at once.
        let keys: Vec<String> = (0..10)
            .flat_map(|i| by_org[..orgs].iter().map(move |keys| keys[i].clone()))
            .collect();
        let label = format!("{orgs} orgs");
        step(&pool, &config, &keys, 200 * orgs, 16 * orgs, &label).await;
    }
}

async fn burst(options: PgPoolOptions, connect: PgConnectOptions, enforcement: Enforcement) {
    let _load = one_at_a_time().await;
    let (_upstream, config, pool) = setup(options, connect).await;
    let (org, keys) = tenants::fleet(&pool, "burst", 1, 1, ORG_CAP).await;
    tenants::policy(&pool, org, enforcement, BudgetExhausted::Block).await;
    header(&format!("{enforcement:?}: one key, every request at once"));
    for size in [25, 50, 100, 200, 400] {
        let label = format!("burst {size}");
        step(&pool, &config, &keys, size, size, &label).await;
    }
}

#[sqlx::test]
#[ignore = "capacity measurement; run by hand"]
async fn capacity_strict_burst_on_one_key(options: PgPoolOptions, connect: PgConnectOptions) {
    burst(options, connect, Enforcement::Strict).await;
}

#[sqlx::test]
#[ignore = "capacity measurement; run by hand"]
async fn capacity_loose_burst_on_one_key(options: PgPoolOptions, connect: PgConnectOptions) {
    burst(options, connect, Enforcement::Loose).await;
}
