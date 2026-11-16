//! When settlements back up, new requests are turned away with a retryable
//! 503 rather than admitted with nowhere to queue their settlement (which
//! would lose a loose request's spend).

use std::time::Duration;

use axum::http::StatusCode;
use garmr::policy::{BudgetExhausted, Enforcement};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use uuid::Uuid;

use crate::{
    harness::{self, Answer, Gateway, one_at_a_time, scalar, send_one},
    tenants::{self, DOLLAR},
};

/// The smallest settlement queue the config allows.
const QUEUE: usize = 64;
/// More requests than the queue holds.
const REQUESTS: usize = 2 * QUEUE;

/// Locks an org's counters in a transaction of its own, so the writer
/// stalls on them. Loose admissions only read the counters, so they don't.
async fn stall_writer(pool: &PgPool, org: Uuid) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.expect("begin");
    sqlx::query("SELECT 1 FROM spend_counters WHERE subject_id = $1 FOR NO KEY UPDATE")
        .bind(org)
        .execute(&mut *tx)
        .await
        .expect("lock");
    tx
}

#[sqlx::test]
async fn a_backed_up_settlement_queue_turns_requests_away_instead_of_losing_spend(
    options: PgPoolOptions,
    connect: PgConnectOptions,
) {
    // Arrange: a loose org whose counters exist (one request settled).
    let _load = one_at_a_time().await;
    let upstream = harness::anthropic(Answer::Usage { percent: 100 }).await;
    let config = harness::config_with(&upstream.uri(), &format!("settle_queue_entries = {QUEUE}"));
    let pool = harness::pool(options, connect, &config).await;
    let (org, keys) = tenants::fleet(&pool, "backlog", 1, 1, 1_000 * DOLLAR).await;
    tenants::policy(&pool, org, Enforcement::Loose, BudgetExhausted::Block).await;
    let gateway = Gateway::start(&pool, &config).await;
    assert_eq!(
        send_one(&gateway.app, &keys[0]).await.status,
        StatusCode::OK
    );
    while scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'",
    )
    .await
        == 0
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let stalled = stall_writer(&pool, org).await;

    // Act: far more requests than the queue holds, while the writer waits.
    let mut statuses = Vec::new();
    for _ in 0..REQUESTS {
        statuses.push(send_one(&gateway.app, &keys[0]).await);
    }
    stalled.commit().await.expect("release");
    let admitted = statuses
        .iter()
        .filter(|r| r.status == StatusCode::OK)
        .count();
    let all_settled = i64::try_from(admitted + 1).expect("small");
    while scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'",
    )
    .await
        < all_settled
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let after_drain = send_one(&gateway.app, &keys[0]).await;
    gateway.finish().await;

    // Assert: some turned away as busy (retryable), the rest settled.
    let busy: Vec<_> = statuses
        .iter()
        .filter(|r| r.status == StatusCode::SERVICE_UNAVAILABLE)
        .collect();
    assert_eq!(admitted + busy.len(), REQUESTS, "only 200s and 503s");
    assert!(!busy.is_empty(), "a full queue turns requests away");
    assert!(
        busy.iter()
            .all(|r| r.error_type.as_deref() == Some("api_error"))
    );
    let settles = scalar(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'",
    )
    .await;
    assert_eq!(
        settles,
        all_settled + 1,
        "every admitted request settled (and the one after the drain); none lost"
    );
    assert_eq!(harness::mismatched_counters(&pool).await, 0);
    assert_eq!(
        after_drain.status,
        StatusCode::OK,
        "once the writer catches up, requests are admitted again"
    );
}
