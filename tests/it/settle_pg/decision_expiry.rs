//! The decision store's expiry pass (milestone 5a slice 5): rows past
//! `decision_retention_days` are deleted in bounded batches, nothing newer.

use garmr::{
    metrics::Metrics,
    store::{DecisionExpiry, EXPIRY_BATCHES},
};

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
async fn a_pass_deletes_in_bounded_batches_and_leaves_the_rest_for_the_next(pool: PgPool) {
    // Arrange: more expired rows than one pass may delete at a batch of 2.
    let batches = i64::try_from(EXPIRY_BATCHES).unwrap();
    rows(&pool, batches * 2 + 3, 30).await;
    let expiry =
        DecisionExpiry::new(&PgStore::from_pool(pool.clone()), fresh_outage(), 7).with_batch(2);

    // Act
    let first = expiry.once().await.expect("first pass");
    let second = expiry.once().await.expect("second pass");

    // Assert
    assert_eq!(first, u64::try_from(batches * 2).unwrap());
    assert_eq!(second, 3);
    assert_eq!(left(&pool).await, 0);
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
