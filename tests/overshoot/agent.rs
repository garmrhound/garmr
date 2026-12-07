//! One agent in a long tool loop: requests one after another until its
//! budget runs out. No one is watching, so the refusal must be final.
//!
//! The agent retries as an SDK does (`Client::LikeAnSdk`): a retryable
//! `503` (`x-should-retry: true`) is not its answer. On a loaded 2-CPU
//! runner a turn's reservation can pass its 250 ms bound while the previous
//! turn's settlement holds the same counters, and the gateway answers
//! `store_busy` by design; taking that `503` as final made the first test
//! fail for reasons that say nothing about budgets (CI run 47566465031).

use axum::http::StatusCode;
use garmr::policy::{BudgetExhausted, Enforcement};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::{
    harness::{self, Answer, Client, Gateway, Reply, one_at_a_time, send_as},
    tenants::{self, DOLLAR},
};

const CAP: i64 = DOLLAR;
/// Far more turns than the cap pays for.
const TURNS: usize = 40;
/// Requests sent after the first refusal.
const RETRIES: usize = 3;

#[sqlx::test]
async fn a_spent_agent_is_refused_for_good_with_an_error_sdks_do_not_retry(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    // Arrange
    let _load = one_at_a_time().await;
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let tenant = tenants::capped(&pool, CAP, 2 * CAP).await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act: turns until the first refusal, then a few retries.
    let mut turns = Vec::new();
    for _ in 0..TURNS {
        let reply = send_as(&gateway.app, &tenant.key, Client::LikeAnSdk).await;
        let refused = reply.status != StatusCode::OK;
        turns.push(reply);
        if refused {
            break;
        }
    }
    let mut retries = Vec::new();
    for _ in 0..RETRIES {
        retries.push(send_as(&gateway.app, &tenant.key, Client::LikeAnSdk).await);
    }
    gateway.finish().await;

    // Assert
    let refusal = turns.last().expect("a turn");
    assert!(
        turns.len() > 1 && turns.len() < TURNS,
        "ran, then hit the cap"
    );
    assert_eq!(refusal.status, StatusCode::FORBIDDEN, "{refusal:?}");
    assert_eq!(refusal.reason.as_deref(), Some("budget_exhausted"));
    assert_eq!(refusal.error_type.as_deref(), Some("permission_error"));
    assert_eq!(refusal.should_retry.as_deref(), Some("false"));
    assert!(
        retries.iter().all(|r| r.status == StatusCode::FORBIDDEN),
        "nothing is admitted after the refusal: {retries:?}"
    );
    assert_only_store_503s_were_retried_and_rarely(turns.iter().chain(&retries));
    let settled: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(amount_micros), 0)::bigint FROM ledger_entries WHERE kind = 'settle'",
    )
    .fetch_one(&pool)
    .await
    .expect("sum");
    assert!(settled <= CAP);
}

#[sqlx::test]
async fn under_alert_an_agent_runs_on_past_its_cap_flagged(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    // Arrange
    let _load = one_at_a_time().await;
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config(&upstream.uri());
    let pool = harness::pool(options, connect, &config).await;
    let tenant = tenants::capped(&pool, CAP, 2 * CAP).await;
    tenants::policy(
        &pool,
        tenant.org,
        Enforcement::Strict,
        BudgetExhausted::Alert,
    )
    .await;
    let gateway = Gateway::start(&pool, &config).await;

    // Act
    let mut turns = Vec::new();
    for _ in 0..TURNS {
        turns.push(send_as(&gateway.app, &tenant.key, Client::LikeAnSdk).await);
    }
    gateway.finish().await;

    // Assert
    assert!(
        turns.iter().all(|t| t.status == StatusCode::OK),
        "{turns:?}"
    );
    assert_only_store_503s_were_retried_and_rarely(&turns);
    let flagged: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ledger_entries WHERE kind = 'reserve' AND 'over_limit' = ANY(flags)",
    )
    .fetch_one(&pool)
    .await
    .expect("count");
    assert!(flagged > 0, "the turns past the cap are flagged");
    assert!(
        flagged < i64::try_from(TURNS).expect("small"),
        "the early turns are not"
    );
}

/// Every answer the agent retried was a retryable `503` from the store
/// (`budget_unavailable`, which every store `503` carries, `store_busy` among
/// them), never a budget refusal: what an SDK retries, the test may too. And
/// it was rare: fewer than half the turns needed a retry, so a regression
/// that answered `503` on every turn fails here instead of hiding behind the
/// retries.
fn assert_only_store_503s_were_retried_and_rarely<'a>(
    replies: impl IntoIterator<Item = &'a Reply>,
) {
    let replies: Vec<&Reply> = replies.into_iter().collect();
    for busy in replies.iter().flat_map(|r| &r.busy) {
        assert!(busy.retryable(), "{busy:?}");
        assert_eq!(
            busy.reason.as_deref(),
            Some("budget_unavailable"),
            "{busy:?}"
        );
    }
    let retried = replies.iter().filter(|r| !r.busy.is_empty()).count();
    assert!(
        retried * 2 < replies.len(),
        "{retried} of {} turns needed a retry: {replies:?}",
        replies.len()
    );
}
