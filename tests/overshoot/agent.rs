//! One agent in a long tool loop: requests one after another until its
//! budget runs out. No one is watching, so the refusal must be final.

use axum::http::StatusCode;
use garmr::policy::{BudgetExhausted, Enforcement};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

use crate::{
    harness::{self, Answer, Gateway, one_at_a_time, send_one},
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
        let reply = send_one(&gateway.app, &tenant.key).await;
        let refused = reply.status != StatusCode::OK;
        turns.push(reply);
        if refused {
            break;
        }
    }
    let mut retries = Vec::new();
    for _ in 0..RETRIES {
        retries.push(send_one(&gateway.app, &tenant.key).await);
    }
    gateway.finish().await;

    // Assert
    let refusal = turns.last().expect("a turn");
    assert!(
        turns.len() > 1 && turns.len() < TURNS,
        "ran, then hit the cap"
    );
    assert_eq!(refusal.status, StatusCode::FORBIDDEN);
    assert_eq!(refusal.error_type.as_deref(), Some("permission_error"));
    assert_eq!(refusal.should_retry.as_deref(), Some("false"));
    assert!(
        retries.iter().all(|r| r.status == StatusCode::FORBIDDEN),
        "nothing is admitted after the refusal"
    );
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
    let mut statuses = Vec::new();
    for _ in 0..TURNS {
        statuses.push(send_one(&gateway.app, &tenant.key).await.status);
    }
    gateway.finish().await;

    // Assert
    assert!(
        statuses.iter().all(|s| *s == StatusCode::OK),
        "{statuses:?}"
    );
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
