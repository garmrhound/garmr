//! The settlement guarantee under failure, at settlement: a settlement
//! whose write fails at any one of its await points, alone or in a batch,
//! still ends written exactly once, and the counters move exactly once.
//!
//! Each test fails one point of one writer (`Failpoints`, a test-only
//! feature), so no other test in this process sees it. A failure alone is
//! retried; in a batch it marks the store down, buffers the batch and
//! replays it one by one once the probe answers. A `COMMIT` whose answer
//! was lost is the hard case: the write is already in, so the retry or
//! replay must find it and move nothing a second time.

use std::time::Duration;

use garmr::store::{Failpoint, Failpoints, WriterTiming, ledger_with_failpoints};

use super::*;

/// The writer gives up on a write after 500 ms and probes a down store
/// every 50 ms, so a batch that marked the store down is replayed soon.
const TIMING: WriterTiming = WriterTiming {
    write_timeout: Duration::from_millis(500),
    probe_every: Duration::from_millis(50),
};

/// How long a settlement may take to land, retries and replay included.
const LANDS_WITHIN: Duration = Duration::from_secs(10);

/// Waits until `expected` settle entries exist, or [`LANDS_WITHIN`]
/// passes. The writer is finished only after this, so a retry is never
/// cut short by the shutdown's one-attempt rule.
async fn until_settled(pool: &PgPool, expected: i64) {
    let deadline = tokio::time::Instant::now() + LANDS_WITHIN;
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    while count(pool, settles).await < expected {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{expected} settlements never landed"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// One strict request admitted at `now`, settled through a writer that
/// fails `point` once: it ends written once, at its real cost.
async fn settle_failing_once(pool: &PgPool, point: Failpoint) {
    settle_failing(pool, Failpoints::once(&[point])).await;
}

/// One strict request admitted at `now`, settled through a writer that
/// fails `failpoints`' plan: it ends written once, at its real cost.
async fn settle_failing(pool: &PgPool, failpoints: Failpoints) {
    // Arrange
    let mut conn = conn(pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(pool).await;
    let who = identity(pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();
    let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    let (sink, writer) = ledger_with_failpoints(
        PgStore::from_pool(pool.clone()),
        16,
        fresh_outage(),
        TIMING,
        failpoints.clone(),
    );

    // Act
    sink.record(completed(&who, &id, admission, used));
    until_settled(pool, 1).await;
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: one settle at the real cost, the counter moved to it once.
    assert!(failpoints.all_fired(), "{failpoints:?} never reached");
    let settles: Vec<(i64, String)> = sqlx::query_as(
        "SELECT amount_micros, outcome FROM ledger_entries
         WHERE request_id = $1 AND kind = 'settle'",
    )
    .bind(id.as_str())
    .fetch_all(pool)
    .await
    .expect("settles");
    assert_eq!(
        settles,
        vec![(cost, "completed".to_owned())],
        "{failpoints:?}"
    );
    assert_eq!(
        spent_on(pool, &who, now).await.map(|(micros, _)| micros),
        Some(cost),
        "{failpoints:?}: the counter moved other than once"
    );
}

#[sqlx::test]
async fn a_settlement_failing_at_begin_is_retried_and_written_once(pool: PgPool) {
    settle_failing_once(&pool, Failpoint::SettleBegin).await;
}

#[sqlx::test]
async fn a_settlement_failing_at_its_insert_is_retried_and_written_once(pool: PgPool) {
    settle_failing_once(&pool, Failpoint::SettleInsert).await;
}

#[sqlx::test]
async fn a_settlement_failing_to_lock_its_counters_is_retried_and_written_once(pool: PgPool) {
    settle_failing_once(&pool, Failpoint::SettleLock).await;
}

#[sqlx::test]
async fn a_settlement_failing_to_move_its_counters_is_retried_and_written_once(pool: PgPool) {
    settle_failing_once(&pool, Failpoint::SettleCount).await;
}

#[sqlx::test]
async fn a_settlement_whose_commit_never_left_is_retried_and_written_once(pool: PgPool) {
    settle_failing_once(&pool, Failpoint::SettleCommitUnsent).await;
}

#[sqlx::test]
async fn a_settlement_whose_commit_answer_was_lost_counts_once(pool: PgPool) {
    // The commit applied: the retry finds the settle written and moves
    // nothing.
    settle_failing_once(&pool, Failpoint::SettleCommitAnswerLost).await;
}

#[sqlx::test]
async fn a_settlement_whose_answer_was_lost_then_whose_retry_failed_counts_once(pool: PgPool) {
    // Two failures in a row of one settlement: the commit applies and its
    // answer is lost, then the retry dies before its insert can find it.
    settle_failing(
        &pool,
        Failpoints::in_order(&[Failpoint::SettleCommitAnswerLost, Failpoint::SettleInsert]),
    )
    .await;
}

#[sqlx::test]
async fn a_settlement_failing_three_times_in_a_row_counts_once(pool: PgPool) {
    // The first commit never leaves (rolled back), the retry's applies and
    // its answer is lost, and the next retry dies at `BEGIN`; the one after
    // finds the settle written and moves nothing.
    settle_failing(
        &pool,
        Failpoints::in_order(&[
            Failpoint::SettleCommitUnsent,
            Failpoint::SettleCommitAnswerLost,
            Failpoint::SettleBegin,
        ]),
    )
    .await;
}

#[sqlx::test]
async fn a_loose_settlement_failing_at_its_reserve_is_retried_and_written_once(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let org = tenant(&mut conn, "acme", ALICE_KEY).await.org;
    loose(&pool, org).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();
    let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
    assert_eq!(admission.enforcement, Enforcement::Loose);
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    let failpoints = Failpoints::once(&[Failpoint::SettleLooseReserve]);
    let (sink, writer) = ledger_with_failpoints(
        PgStore::from_pool(pool.clone()),
        16,
        fresh_outage(),
        TIMING,
        failpoints.clone(),
    );

    // Act
    sink.record(completed(&who, &id, admission, used));
    until_settled(&pool, 1).await;
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: one zero reserve, one settle, the counter at the cost.
    assert!(failpoints.all_fired());
    let reserves = "SELECT count(*) FROM ledger_entries WHERE kind = 'reserve'";
    assert_eq!(count(&pool, reserves).await, 1);
    assert_eq!(
        spent_on(&pool, &who, now).await.map(|(micros, _)| micros),
        Some(cost)
    );
}

/// Waits until the writer has taken every queued settlement: they were all
/// queued before it ran (`#[sqlx::test]`'s runtime has one thread and
/// `record` never yields), so it took them as one batch, which now waits on
/// the held counters. No timer: a slow machine waits longer, never fails.
/// If the writer ever took fewer, the batch's point would go unreached and
/// `all_fired` fails loudly, never falsely green.
async fn until_taken(outage: &Outage) {
    let deadline = tokio::time::Instant::now() + LANDS_WITHIN;
    while outage.stats().settle_queued > 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the writer never took the queued settlements"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Settlements queued together, so the writer batches them.
const QUEUED: usize = 12;

/// [`QUEUED`] strict requests settled through a writer that fails `point`
/// of a batch once: every one ends written once, and the counters hold the
/// sum of their real costs.
async fn batch_failing_once(pool: &PgPool, point: Failpoint) {
    // Arrange
    let mut conn = conn(pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(pool).await;
    let who = identity(pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let mut tickets = Vec::new();
    for _ in 0..QUEUED {
        let id = RequestId::generate();
        let ticket = admit_at(&gate, &who, &id, now).await.expect("admitted");
        tickets.push((id, ticket));
    }
    let cost = actual(&tickets[0].1, &usage(40, 12));
    let failpoints = Failpoints::once(&[point]);
    let outage = fresh_outage();
    let (sink, writer) = ledger_with_failpoints(
        PgStore::from_pool(pool.clone()),
        64,
        Arc::clone(&outage),
        TIMING,
        failpoints.clone(),
    );
    let held = hold_counters(pool, &who).await;

    // Act: all queue, the writer takes them as one batch, which waits on
    // the held counters until they are released.
    for (id, ticket) in tickets {
        sink.record(completed(&who, &id, ticket, usage(40, 12)));
    }
    until_taken(&outage).await;
    held.commit().await.expect("release");
    until_settled(pool, QUEUED as i64).await;
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    assert!(failpoints.all_fired(), "{point:?} never reached");
    let settles = "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(pool, settles).await, QUEUED as i64, "{point:?}");
    let distinct = "SELECT count(DISTINCT request_id) FROM ledger_entries WHERE kind = 'settle'";
    assert_eq!(count(pool, distinct).await, QUEUED as i64, "{point:?}");
    assert_eq!(
        spent_on(pool, &who, now).await.map(|(micros, _)| micros),
        Some(cost * QUEUED as i64),
        "{point:?}: a counter moved other than once per settlement"
    );
}

#[sqlx::test]
async fn a_batch_failing_at_begin_is_replayed_and_written_once(pool: PgPool) {
    batch_failing_once(&pool, Failpoint::BatchBegin).await;
}

#[sqlx::test]
async fn a_batch_failing_at_its_inserts_is_replayed_and_written_once(pool: PgPool) {
    batch_failing_once(&pool, Failpoint::BatchInsert).await;
}

#[sqlx::test]
async fn a_batch_failing_to_move_its_counters_is_replayed_and_written_once(pool: PgPool) {
    batch_failing_once(&pool, Failpoint::BatchCount).await;
}

#[sqlx::test]
async fn a_batch_whose_commit_never_left_is_replayed_and_written_once(pool: PgPool) {
    batch_failing_once(&pool, Failpoint::BatchCommitUnsent).await;
}

#[sqlx::test]
async fn a_batch_whose_commit_answer_was_lost_counts_once(pool: PgPool) {
    // The batch committed: the replay finds each settle written and moves
    // nothing.
    batch_failing_once(&pool, Failpoint::BatchCommitAnswerLost).await;
}
