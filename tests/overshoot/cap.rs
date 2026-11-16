//! A $1.00 developer cap (inside a $2.00 team cap) and 200 requests at
//! once, for each kind of upstream answer, under both strategies.
//!
//! Strict holds each request's estimate before sending, so what it admits
//! never adds up past the cap; only usage above the estimate can overshoot,
//! and the PRD allows 5%. Loose lets everything in flight through, so its
//! overshoot is recorded, not bounded.
//!
//! The sender retries a retryable `503` as an SDK does: a burst of 200 can
//! outrun the pool or a counter's lock wait, which is capacity, not budget.
//! The checks are on the final answers, and every busy one must be
//! retryable.

use axum::http::StatusCode;
use garmr::{
    config::Config,
    policy::{BudgetExhausted, Enforcement},
};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use wiremock::MockServer;

use crate::{
    harness::{
        self, Answer, Client, Gateway, Run, assert_settled, mismatched_counters, one_at_a_time,
        scalar, send_one,
    },
    tenants::{self, Capped, DOLLAR},
};

const CAP: i64 = DOLLAR;
const TEAM_CAP: i64 = 2 * DOLLAR;
const REQUESTS: usize = 200;
/// The PRD's bound on strict overshoot: 5% past the cap.
const STRICT_BOUND_PERCENT: i64 = 105;

struct Outcome {
    run: Run,
    /// What the admitted requests held when admitted.
    held: i64,
    /// The developer's daily counter once everything settled.
    spent: i64,
    tenant: Capped,
    /// Kept for follow-up requests: the fake Anthropic and its config.
    _upstream: MockServer,
    config: Config,
}

impl Outcome {
    fn accepted(&self) -> usize {
        self.run.count(StatusCode::OK)
    }

    fn report(&self, label: &str) {
        let ratio = self.spent as f64 / CAP as f64;
        eprintln!(
            "[overshoot] {label}: admitted {}/{REQUESTS} ({} busy answers retried), \
             held {:.4} USD, spent {:.4} USD = {ratio:.3}x the cap",
            self.accepted(),
            self.run.busy().count(),
            self.held as f64 / DOLLAR as f64,
            self.spent as f64 / DOLLAR as f64,
        );
    }
}

async fn run_capped(
    options: PgPoolOptions,
    connect: PgConnectOptions,
    answer: Answer,
    enforcement: Enforcement,
    exhausted: BudgetExhausted,
) -> (PgPool, Outcome) {
    // Arrange
    let upstream = harness::anthropic(answer).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let tenant = tenants::capped(&pool, CAP, TEAM_CAP).await;
    tenants::policy(&pool, tenant.org, enforcement, exhausted).await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act
    let run = gateway
        .send(
            std::slice::from_ref(&tenant.key),
            REQUESTS,
            REQUESTS,
            Client::LikeAnSdk,
        )
        .await;
    gateway.finish().await;

    let held = scalar(
        &pool,
        "SELECT COALESCE(sum(amount_micros), 0)::bigint FROM ledger_entries WHERE kind = 'reserve'",
    )
    .await;
    let spent = membership_spent(&pool, &tenant).await;
    let outcome = Outcome {
        run,
        held,
        spent,
        tenant,
        _upstream: upstream,
        config,
    };
    (pool, outcome)
}

async fn membership_spent(pool: &PgPool, tenant: &Capped) -> i64 {
    sqlx::query_scalar(
        "SELECT spent_micros FROM spend_counters
         WHERE subject_kind = 'membership' AND subject_id = $1 AND period = 'daily'",
    )
    .bind(tenant.membership)
    .fetch_one(pool)
    .await
    .expect("counter")
}

/// The checks every blocking run shares: 200 final answers, each a 200 or
/// a 403 SDKs won't retry, every busy answer before them retryable, one
/// settle per admitted request, and a ledger that adds up to the counters.
async fn assert_accounted(pool: &PgPool, outcome: &Outcome) {
    let accepted = outcome.accepted();
    let rejected = outcome.run.count(StatusCode::FORBIDDEN);
    assert_eq!(accepted + rejected, REQUESTS, "only 200s and 403s");
    outcome.run.assert_busy_is_retryable();
    for refused in outcome
        .run
        .replies
        .iter()
        .filter(|r| r.status != StatusCode::OK)
    {
        assert_eq!(refused.error_type.as_deref(), Some("permission_error"));
        assert_eq!(refused.should_retry.as_deref(), Some("false"));
    }
    assert_settled(pool, &outcome.run).await;
    assert_eq!(mismatched_counters(pool).await, 0, "ledger equals counters");
}

async fn strict_block(
    options: PgPoolOptions,
    connect: PgConnectOptions,
    answer: Answer,
    label: &str,
) -> Outcome {
    let _load = one_at_a_time().await;
    let (pool, outcome) = run_capped(
        options,
        connect,
        answer,
        Enforcement::Strict,
        BudgetExhausted::Block,
    )
    .await;
    outcome.report(label);

    // Assert
    assert_accounted(&pool, &outcome).await;
    assert!(outcome.accepted() > 0, "the cap admits some");
    assert!(
        outcome.run.count(StatusCode::FORBIDDEN) > 0,
        "the cap binds"
    );
    assert!(outcome.held <= CAP, "admitted holds stay within the cap");
    assert!(
        outcome.spent * 100 <= CAP * STRICT_BOUND_PERCENT,
        "strict overshoot within 5%"
    );
    outcome
}

#[sqlx::test]
async fn strict_spends_exactly_its_holds_when_usage_matches_the_estimate(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    let outcome = strict_block(
        options,
        connect,
        Answer::Usage { percent: 100 },
        "strict, usage = estimate",
    )
    .await;
    assert_eq!(
        outcome.spent, outcome.held,
        "the estimate's rates are the real ones"
    );
    assert!(outcome.spent <= CAP);
}

#[sqlx::test]
async fn strict_stays_within_5_percent_when_input_runs_20_percent_over(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    let outcome = strict_block(
        options,
        connect,
        Answer::Usage { percent: 120 },
        "strict, input 120%",
    )
    .await;
    assert!(outcome.spent > outcome.held, "the under-estimate shows");
}

#[sqlx::test]
async fn strict_counts_the_hold_when_usage_is_missing(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    let outcome = strict_block(options, connect, Answer::NoUsage, "strict, no usage").await;
    assert_eq!(outcome.spent, outcome.held);
}

#[sqlx::test]
async fn strict_counts_the_hold_when_a_stream_is_cut_short(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    let outcome = strict_block(options, connect, Answer::Truncated, "strict, truncated").await;
    assert_eq!(outcome.spent, outcome.held);
}

async fn loose_block(
    options: PgPoolOptions,
    connect: PgConnectOptions,
    answer: Answer,
    label: &str,
) {
    let _load = one_at_a_time().await;
    let (pool, outcome) = run_capped(
        options,
        connect,
        answer,
        Enforcement::Loose,
        BudgetExhausted::Block,
    )
    .await;
    outcome.report(label);
    assert_accounted(&pool, &outcome).await;
    assert!(outcome.spent >= CAP, "200 requests at once spend the cap");

    // Act: a request once `spent ≥ limit` is visible.
    let gateway = Gateway::start(&pool, &outcome.config).await;
    let late = send_one(&gateway.app, &outcome.tenant.key).await;
    gateway.finish().await;

    // Assert
    assert_eq!(
        late.status,
        StatusCode::FORBIDDEN,
        "nothing is admitted past a used-up budget"
    );
}

#[sqlx::test]
async fn loose_refuses_once_spent_when_usage_matches_the_estimate(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    loose_block(
        options,
        connect,
        Answer::Usage { percent: 100 },
        "loose, usage = estimate",
    )
    .await;
}

#[sqlx::test]
async fn loose_refuses_once_spent_when_input_runs_20_percent_over(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    loose_block(
        options,
        connect,
        Answer::Usage { percent: 120 },
        "loose, input 120%",
    )
    .await;
}

#[sqlx::test]
async fn loose_refuses_once_spent_when_usage_is_missing(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    loose_block(options, connect, Answer::NoUsage, "loose, no usage").await;
}

#[sqlx::test]
async fn loose_refuses_once_spent_when_a_stream_is_cut_short(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    loose_block(options, connect, Answer::Truncated, "loose, truncated").await;
}

async fn alert(
    options: PgPoolOptions,
    connect: PgConnectOptions,
    enforcement: Enforcement,
    label: &str,
) {
    let _load = one_at_a_time().await;
    let answer = Answer::Usage { percent: 100 };
    let (pool, outcome) = run_capped(
        options,
        connect,
        answer,
        enforcement,
        BudgetExhausted::Alert,
    )
    .await;
    outcome.report(label);

    // Assert: everything through, and the ledger still adds up.
    assert_eq!(outcome.accepted(), REQUESTS, "alert refuses nothing");
    outcome.run.assert_busy_is_retryable();
    assert_settled(&pool, &outcome.run).await;
    assert_eq!(mismatched_counters(&pool).await, 0);
    assert!(outcome.spent > CAP);

    // Act: one more, now that the overrun is visible.
    let gateway = Gateway::start(&pool, &outcome.config).await;
    let late = send_one(&gateway.app, &outcome.tenant.key).await;
    gateway.finish().await;

    // Assert
    assert_eq!(late.status, StatusCode::OK);
    let flagged = scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE 'over_limit' = ANY(flags)",
    )
    .await;
    assert!(flagged >= 1, "the overrun is flagged");
}

#[sqlx::test]
async fn strict_alert_lets_everything_through_and_flags_the_overrun(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    alert(options, connect, Enforcement::Strict, "strict alert").await;
}

#[sqlx::test]
async fn loose_alert_lets_everything_through_and_flags_the_overrun(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    alert(options, connect, Enforcement::Loose, "loose alert").await;
}
