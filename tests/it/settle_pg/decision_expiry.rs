//! The decision store's expiry pass (milestone 5a slice 5): rows past
//! `decision_retention_days` are deleted in bounded batches, nothing newer.

use garmr::{metrics::Metrics, store::DecisionExpiry};

use super::*;

/// `count` rows recorded `days_ago` days ago, with fresh IDs.
async fn rows(pool: &PgPool, count: i64, days_ago: i32) {
    sqlx::query(
        "INSERT INTO request_decisions (request_id, recorded_at, decisions)
         SELECT 'req_garmr_' || replace(gen_random_uuid()::text, '-', ''),
                now() - make_interval(days => $2), '[]'
         FROM generate_series(1, $1)",
    )
    .bind(count)
    .bind(days_ago)
    .execute(pool)
    .await
    .expect("rows");
}

async fn left(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM request_decisions")
        .fetch_one(pool)
        .await
        .expect("count")
}

#[sqlx::test]
async fn rows_past_their_retention_are_deleted_and_newer_ones_kept(pool: PgPool) {
    // Arrange: 7 days' retention; rows from 8 days ago and from 6.
    rows(&pool, 5, 8).await;
    rows(&pool, 3, 6).await;
    let metrics = Arc::new(Metrics::new(false));
    let expiry = DecisionExpiry::new(&PgStore::from_pool(pool.clone()), fresh_outage(), 7)
        .with_metrics(Arc::clone(&metrics));

    // Act
    let deleted = expiry.once().await.expect("pass");

    // Assert
    assert_eq!(deleted, 5);
    assert_eq!(left(&pool).await, 3);
    let text = garmr::metrics::render(&metrics, &garmr::metrics::Gauges::default());
    assert!(
        text.contains("garmr_decision_records_expired_total 5\n"),
        "{text}"
    );
}

#[sqlx::test]
async fn a_pass_deletes_batch_after_batch_until_none_is_full(pool: PgPool) {
    // Arrange: many batches' worth at a batch of 2.
    rows(&pool, 23, 30).await;
    let expiry =
        DecisionExpiry::new(&PgStore::from_pool(pool.clone()), fresh_outage(), 7).with_batch(2);

    // Act
    let deleted = expiry.once().await.expect("pass");

    // Assert
    assert_eq!(deleted, 23);
    assert_eq!(left(&pool).await, 0);
}

#[sqlx::test]
async fn a_pass_skips_rows_another_replica_is_deleting_and_never_waits_for_them(pool: PgPool) {
    // Arrange: another replica's pass holds 3 expired rows locked.
    rows(&pool, 3, 30).await;
    let mut other = pool.begin().await.expect("other replica");
    sqlx::query("SELECT ctid FROM request_decisions FOR UPDATE")
        .execute(&mut *other)
        .await
        .expect("locked");
    rows(&pool, 4, 30).await;
    let expiry = DecisionExpiry::new(&PgStore::from_pool(pool.clone()), fresh_outage(), 7);

    // Act
    let deleted = tokio::time::timeout(Duration::from_secs(5), expiry.once())
        .await
        .expect("never waits on the other's locks")
        .expect("pass");

    // Assert: this pass took the rows nobody held; the others are left.
    assert_eq!(deleted, 4);
    other.rollback().await.expect("rollback");
    assert_eq!(left(&pool).await, 3);
}

#[sqlx::test]
async fn a_retention_of_zero_deletes_every_row_left(pool: PgPool) {
    // Arrange
    rows(&pool, 4, 0).await;

    // Act
    let deleted = DecisionExpiry::new(&PgStore::from_pool(pool.clone()), fresh_outage(), 0)
        .once()
        .await
        .expect("pass");

    // Assert
    assert_eq!(deleted, 4);
    assert_eq!(left(&pool).await, 0);
}
