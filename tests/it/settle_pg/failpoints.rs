//! The settlement guarantee under failure, at admission: a strict
//! reservation that fails at any one of its await points leaves either no
//! hold at all, or one hold that ends settled exactly once, by its request
//! or, if nobody is left to settle it, by the reaper.
//!
//! Each test fails one point of one gate instance (`Failpoints`, a
//! test-only feature), so no other test in this process sees it. These run
//! under `on_store_unavailable = "block"`, so a failure refuses; under
//! `allow` the request is admitted from memory and its hold replayed (the
//! outage tests), which the next part of this work injects into as well.

use std::time::Duration;

use garmr::{
    policy::StoreUnavailable,
    store::{Failpoint, Failpoints, HOLD_EXPIRED, HoldReaper, ReaperTiming},
};

use super::*;

const SHORT_TTL: Duration = Duration::from_millis(50);

fn short_lived() -> ReaperTiming {
    ReaperTiming {
        ttl: SHORT_TTL,
        every: Duration::from_millis(10),
        lookback: Duration::from_secs(3600),
        window: Duration::from_secs(600),
        statement_timeout: Duration::from_secs(5),
    }
}

/// What one failed admission left behind.
struct Left {
    admitted: Option<Admission>,
    who: Arc<Identity>,
    id: RequestId,
    now: UtcDateTime,
    /// `reserve` entries for the request.
    reserves: i64,
    /// The member's daily counter, in micro-dollars (0 if never created).
    counted: i64,
}

/// Admits one request through a gate that fails `points`, each once.
async fn admit_failing(pool: &PgPool, points: &[Failpoint]) -> Left {
    let mut conn = conn(pool).await;
    let org = tenant(&mut conn, "acme", ALICE_KEY).await.org;
    let policy = NewPolicy {
        org_id: org,
        team_id: None,
        on_store_unavailable: Some(StoreUnavailable::Block),
        on_budget_exhausted: None,
        on_unknown_model: None,
        enforcement: None,
        effective_from: already_in_force(),
    };
    admin::set_policy(&mut conn, &ctx(), policy)
        .await
        .expect("policy");
    let failpoints = Failpoints::once(points);
    let gate = gate(pool).await.with_failpoints(failpoints.clone());
    let who = identity(pool, ALICE_KEY).await;
    let id = RequestId::generate();
    let now = UtcDateTime::now();

    let admitted = admit_at(&gate, &who, &id, now).await.ok();

    assert!(failpoints.all_fired(), "{points:?} never reached");
    let reserves: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ledger_entries WHERE request_id = $1 AND kind = 'reserve'",
    )
    .bind(id.as_str())
    .fetch_one(pool)
    .await
    .expect("reserves");
    let counted = spent_on(pool, &who, now)
        .await
        .map_or(0, |(micros, _)| micros);
    Left {
        admitted,
        who,
        id,
        now,
        reserves,
        counted,
    }
}

/// The settle entries of `id`: (amount, outcome).
async fn settles(pool: &PgPool, id: &RequestId) -> Vec<(i64, String)> {
    sqlx::query_as(
        "SELECT amount_micros, outcome FROM ledger_entries
         WHERE request_id = $1 AND kind = 'settle'",
    )
    .bind(id.as_str())
    .fetch_all(pool)
    .await
    .expect("settles")
}

/// A failure before the `COMMIT` is applied refuses the request and leaves
/// nothing held, in the ledger or on the counters.
async fn assert_nothing_held(pool: PgPool, point: Failpoint) {
    // Act
    let left = admit_failing(&pool, &[point]).await;

    // Assert
    assert!(left.admitted.is_none(), "{point:?}: admitted");
    assert_eq!(left.reserves, 0, "{point:?}: a reserve was written");
    assert_eq!(left.counted, 0, "{point:?}: the counter holds something");
}

#[sqlx::test]
async fn a_failure_waiting_for_a_connection_holds_nothing(pool: PgPool) {
    assert_nothing_held(pool, Failpoint::AdmitConnect).await;
}

#[sqlx::test]
async fn a_failure_at_begin_holds_nothing(pool: PgPool) {
    assert_nothing_held(pool, Failpoint::AdmitBegin).await;
}

#[sqlx::test]
async fn a_failure_locking_the_counters_holds_nothing(pool: PgPool) {
    assert_nothing_held(pool, Failpoint::AdmitLock).await;
}

#[sqlx::test]
async fn a_failure_writing_the_reserve_holds_nothing(pool: PgPool) {
    assert_nothing_held(pool, Failpoint::AdmitReserve).await;
}

#[sqlx::test]
async fn a_commit_that_never_left_holds_nothing(pool: PgPool) {
    // The lookup on another connection finds the transaction rolled back.
    assert_nothing_held(pool, Failpoint::AdmitCommitUnsent).await;
}

#[sqlx::test]
async fn a_commit_whose_answer_was_lost_is_admitted_and_settles_once(pool: PgPool) {
    // Arrange: the commit applied, its answer lost; the lookup finds it
    // committed, so the request goes ahead.
    let left = admit_failing(&pool, &[Failpoint::AdmitCommitAnswerLost]).await;
    let admission = left
        .admitted
        .expect("admitted once the lookup saw the commit");
    assert_eq!(left.reserves, 1);
    assert_eq!(left.counted, admission.held.get());
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 16, fresh_outage());

    // Act
    sink.record(completed(&left.who, &left.id, admission, used));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: one settle, at the real cost, and the counter moved to it.
    assert_eq!(
        settles(&pool, &left.id).await,
        vec![(cost, "completed".to_owned())]
    );
    assert_eq!(
        spent_on(&pool, &left.who, left.now).await.map(|(m, _)| m),
        Some(cost)
    );
}

#[sqlx::test]
async fn a_committed_hold_nobody_can_confirm_is_refused_then_reaped_once(pool: PgPool) {
    // Arrange: the commit applied, its answer lost, and the lookup fails
    // too: the request is refused, but Postgres holds its estimate, and no
    // request is left to settle it.
    let left = admit_failing(
        &pool,
        &[Failpoint::AdmitCommitAnswerLost, Failpoint::AdmitLookup],
    )
    .await;
    assert!(
        left.admitted.is_none(),
        "an unknown outcome is not admitted"
    );
    assert_eq!(left.reserves, 1);
    assert!(
        left.counted > 0,
        "the hold is counted (over-count, never under)"
    );
    tokio::time::sleep(SHORT_TTL * 2).await;
    let store = PgStore::from_pool(pool.clone());

    // Act: two passes, by two reapers.
    let first = HoldReaper::with_timing(&store, short_lived())
        .pass()
        .await
        .expect("first pass");
    let second = HoldReaper::with_timing(&store, short_lived())
        .pass()
        .await
        .expect("second pass");

    // Assert: settled once, at its estimate, and the counter keeps it.
    assert_eq!(first.len(), 1);
    assert!(second.is_empty());
    assert_eq!(
        settles(&pool, &left.id).await,
        vec![(left.counted, HOLD_EXPIRED.to_owned())]
    );
    assert_eq!(
        spent_on(&pool, &left.who, left.now).await.map(|(m, _)| m),
        Some(left.counted)
    );
}
