//! The settlement guarantee under failure, at admission: a strict
//! reservation that fails at any one of its await points leaves either no
//! hold at all, or one hold that ends settled exactly once, by its request
//! or, if nobody is left to settle it, by the reaper.
//!
//! Each test fails one point of one gate instance (`Failpoints`, a
//! test-only feature), so no other test in this process sees it. Under
//! `on_store_unavailable = "block"` a failure refuses; under `allow` the
//! request is admitted from memory, its hold buffered, and the writer
//! replays the hold and then the settlement once the store answers again.
//! The settle side's own await points are in `settle_failpoints`.

use std::time::Duration;

use garmr::{
    period::Period,
    policy::StoreUnavailable,
    store::{
        Failpoint, Failpoints, HOLD_EXPIRED, Health, HoldReaper, ReaperTiming, SpendResync,
        WriterTiming, ended_transactions, ledger_with_failpoints,
    },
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
    /// The same counter in memory, which admission judges by during an
    /// outage.
    in_memory: i64,
}

/// The member's daily counter in `outage`'s memory, in micro-dollars.
fn in_memory(outage: &Outage, who: &Identity, at: UtcDateTime) -> i64 {
    outage
        .spent_in_memory(who.membership_id, Period::Daily, at.date())
        .0
}

/// Admits one request under `block` through a gate that fails `points`,
/// each once.
async fn admit_failing(pool: &PgPool, points: &[Failpoint]) -> Left {
    admit_failing_under(pool, StoreUnavailable::Block, fresh_outage(), points).await
}

/// Admits one request under `on_outage` through a gate that fails
/// `points`, each once, sharing `outage` with whoever settles it.
async fn admit_failing_under(
    pool: &PgPool,
    on_outage: StoreUnavailable,
    outage: Arc<Outage>,
    points: &[Failpoint],
) -> Left {
    let mut conn = conn(pool).await;
    let org = tenant(&mut conn, "acme", ALICE_KEY).await.org;
    let policy = NewPolicy {
        org_id: org,
        team_id: None,
        on_store_unavailable: Some(on_outage),
        on_budget_exhausted: None,
        on_unknown_model: None,
        enforcement: None,
        effective_from: already_in_force(),
    };
    admin::set_policy(&mut conn, &ctx(), policy)
        .await
        .expect("policy");
    let failpoints = Failpoints::once(points);
    let memory = Arc::clone(&outage);
    let gate = PgBudgetGate::new(
        PgStore::from_pool(pool.clone()),
        cache(pool).await,
        10,
        Duration::from_secs(5),
        outage,
    )
    .with_failpoints(failpoints.clone());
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
    let in_memory = in_memory(&memory, &who, now);
    Left {
        admitted,
        who,
        id,
        now,
        reserves,
        counted,
        in_memory,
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
    assert_eq!(left.in_memory, 0, "{point:?}: memory holds something");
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
async fn a_failure_reading_the_live_claims_holds_nothing(pool: PgPool) {
    assert_nothing_held(pool, Failpoint::AdmitClaims).await;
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
    assert_eq!(
        left.in_memory,
        admission.held.get(),
        "memory counts it once"
    );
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
    assert_eq!(
        left.in_memory, left.counted,
        "memory keeps counting what Postgres may hold, once"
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

/// The writer probes a down store every 50 ms, so a replay starts soon.
const REPLAY_TIMING: WriterTiming = WriterTiming {
    write_timeout: Duration::from_millis(500),
    probe_every: Duration::from_millis(50),
};

/// Under `allow`: a request whose reservation fails at `points` is
/// admitted (from memory if `from_memory`), and once the store answers its
/// hold and settlement are replayed: one reserve, one settle at the real
/// cost, and the counter moved to that cost exactly once.
async fn admitted_and_settled_once(pool: PgPool, points: &[Failpoint], from_memory: bool) {
    admitted_and_replayed_once(pool, points, from_memory, Failpoints::default()).await;
}

/// As [`admitted_and_settled_once`], through a writer that fails
/// `replay`'s points.
async fn admitted_and_replayed_once(
    pool: PgPool,
    points: &[Failpoint],
    from_memory: bool,
    replay: Failpoints,
) {
    // Arrange
    let outage = fresh_outage();
    let left =
        admit_failing_under(&pool, StoreUnavailable::Allow, Arc::clone(&outage), points).await;
    let admission = left.admitted.expect("admitted under allow");
    assert_eq!(admission.during_outage, from_memory, "{points:?}");
    assert_eq!(
        left.in_memory,
        admission.held.get(),
        "{points:?}: memory holds the estimate other than once"
    );
    let used = usage(40, 12);
    let cost = actual(&admission, &used);
    let (sink, writer) = ledger_with_failpoints(
        PgStore::from_pool(pool.clone()),
        16,
        Arc::clone(&outage),
        REPLAY_TIMING,
        replay.clone(),
    );

    // Act
    sink.record(completed(&left.who, &left.id, admission, used));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while settles(&pool, &left.id).await.is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "{points:?}: never settled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    let reserves: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM ledger_entries WHERE request_id = $1 AND kind = 'reserve'",
    )
    .bind(left.id.as_str())
    .fetch_one(&pool)
    .await
    .expect("reserves");
    assert_eq!(reserves, 1, "{points:?}");
    let settled = settles(&pool, &left.id).await;
    assert_eq!(settled.len(), 1, "{points:?}");
    assert_eq!(settled[0].0, cost, "{points:?}");
    assert_eq!(
        spent_on(&pool, &left.who, left.now).await.map(|(m, _)| m),
        Some(cost),
        "{points:?}: the counter moved other than once"
    );
    assert_eq!(
        in_memory(&outage, &left.who, left.now),
        cost,
        "{points:?}: memory moved other than once"
    );
    assert!(replay.all_fired(), "{replay:?} never reached");

    // A resync then reads Postgres into memory: a hold whose commit nobody
    // could confirm, replayed and settled since, is not added on top.
    let resync = SpendResync::new(
        &PgStore::from_pool(pool.clone()),
        Arc::clone(&outage),
        Duration::from_secs(1),
    );
    assert!(
        resync.once().await.expect("the resync reads"),
        "{points:?}: the store is up again"
    );
    assert_eq!(
        in_memory(&outage, &left.who, left.now),
        cost,
        "{points:?}: memory differs from Postgres after a resync"
    );
}

#[sqlx::test]
async fn under_allow_a_failure_waiting_for_a_connection_is_replayed_once(pool: PgPool) {
    admitted_and_settled_once(pool, &[Failpoint::AdmitConnect], true).await;
}

#[sqlx::test]
async fn under_allow_a_failure_at_begin_is_replayed_once(pool: PgPool) {
    admitted_and_settled_once(pool, &[Failpoint::AdmitBegin], true).await;
}

#[sqlx::test]
async fn under_allow_a_failure_locking_the_counters_is_replayed_once(pool: PgPool) {
    admitted_and_settled_once(pool, &[Failpoint::AdmitLock], true).await;
}

#[sqlx::test]
async fn under_allow_a_failure_reading_the_live_claims_is_replayed_once(pool: PgPool) {
    admitted_and_settled_once(pool, &[Failpoint::AdmitClaims], true).await;
}

#[sqlx::test]
async fn under_allow_a_failure_writing_the_reserve_is_replayed_once(pool: PgPool) {
    admitted_and_settled_once(pool, &[Failpoint::AdmitReserve], true).await;
}

#[sqlx::test]
async fn under_allow_a_commit_that_never_left_is_replayed_once(pool: PgPool) {
    // Rolled back, as the lookup finds: the replayed hold is the only one.
    admitted_and_settled_once(pool, &[Failpoint::AdmitCommitUnsent], true).await;
}

#[sqlx::test]
async fn under_allow_a_commit_whose_answer_was_lost_is_admitted_normally(pool: PgPool) {
    // The lookup sees the commit: no outage, nothing replayed.
    admitted_and_settled_once(pool, &[Failpoint::AdmitCommitAnswerLost], false).await;
}

#[sqlx::test]
async fn under_allow_a_committed_hold_nobody_can_confirm_is_replayed_without_doubling(
    pool: PgPool,
) {
    // The hold is in Postgres and in memory; the replayed hold adds
    // nothing, and the settlement moves the counter once.
    admitted_and_settled_once(
        pool,
        &[Failpoint::AdmitCommitAnswerLost, Failpoint::AdmitLookup],
        true,
    )
    .await;
}

/// A request admitted from memory whose buffered hold fails at `point` as
/// it is replayed: replayed again, it ends with one reserve, one settle,
/// and the counters, in Postgres and in memory, moved once.
async fn replayed_hold_failing_once(pool: PgPool, point: Failpoint) {
    admitted_and_replayed_once(
        pool,
        &[Failpoint::AdmitConnect],
        true,
        Failpoints::once(&[point]),
    )
    .await;
}

#[sqlx::test]
async fn a_replayed_hold_failing_at_begin_is_replayed_again_once(pool: PgPool) {
    replayed_hold_failing_once(pool, Failpoint::ReplayHoldBegin).await;
}

#[sqlx::test]
async fn a_replayed_hold_failing_to_lock_its_counters_is_replayed_again_once(pool: PgPool) {
    replayed_hold_failing_once(pool, Failpoint::ReplayHoldLock).await;
}

#[sqlx::test]
async fn a_replayed_hold_failing_to_reserve_is_replayed_again_once(pool: PgPool) {
    replayed_hold_failing_once(pool, Failpoint::ReplayHoldReserve).await;
}

#[sqlx::test]
async fn a_replayed_hold_whose_commit_never_left_is_replayed_again_once(pool: PgPool) {
    replayed_hold_failing_once(pool, Failpoint::ReplayHoldCommitUnsent).await;
}

#[sqlx::test]
async fn a_replayed_hold_whose_commit_answer_was_lost_counts_once(pool: PgPool) {
    // The hold is in: the next replay finds its reserve and adds nothing.
    replayed_hold_failing_once(pool, Failpoint::ReplayHoldCommitAnswerLost).await;
}

#[sqlx::test]
async fn a_replayed_hold_whose_answer_was_lost_then_whose_retry_failed_counts_once(pool: PgPool) {
    // Two failures in a row of one write: the commit applies and its answer
    // is lost, then the retry dies before its reserve.
    admitted_and_replayed_once(
        pool,
        &[Failpoint::AdmitConnect],
        true,
        Failpoints::in_order(&[
            Failpoint::ReplayHoldCommitAnswerLost,
            Failpoint::ReplayHoldReserve,
        ]),
    )
    .await;
}

/// Admits one request whose reservation fails at `points` (ending with an
/// unanswered lookup, so its hold stays counted in memory), then runs two
/// resyncs: returns what Postgres and memory count after them.
async fn resynced_after_unanswered(pool: &PgPool, points: &[Failpoint]) -> (Left, i64) {
    let outage = fresh_outage();
    let left =
        admit_failing_under(pool, StoreUnavailable::Block, Arc::clone(&outage), points).await;
    // The failed admission marked the store down: a writer's probe brings
    // it back up, as in production, before any resync may read.
    let (sink, writer) = ledger_with_failpoints(
        PgStore::from_pool(pool.clone()),
        16,
        Arc::clone(&outage),
        REPLAY_TIMING,
        Failpoints::default(),
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while outage.health() != Health::Up {
        assert!(tokio::time::Instant::now() < deadline, "never back up");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let resync = SpendResync::new(
        &PgStore::from_pool(pool.clone()),
        Arc::clone(&outage),
        Duration::from_millis(100),
    );
    // The first read adds the hold on top and asks about its transaction;
    // the second, begun after the answer, sees Postgres alone.
    for _ in 0..2 {
        assert!(resync.once().await.expect("resync"), "the copy is replaced");
    }
    let after = in_memory(&outage, &left.who, left.now);
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;
    (left, after)
}

#[sqlx::test]
async fn a_resync_stops_adding_an_unanswered_hold_once_its_commit_is_known(pool: PgPool) {
    // Arrange and act: the hold committed, but its answer and the lookup
    // were lost, so memory kept adding it on top of every read.
    let (left, after) = resynced_after_unanswered(
        &pool,
        &[Failpoint::AdmitCommitAnswerLost, Failpoint::AdmitLookup],
    )
    .await;

    // Assert: memory equals Postgres, not Postgres plus the hold again.
    assert!(left.counted > 0, "Postgres holds the estimate");
    assert_eq!(after, left.counted);
}

#[sqlx::test]
async fn a_resync_forgets_an_unanswered_hold_whose_transaction_rolled_back(pool: PgPool) {
    // Arrange and act: the `COMMIT` never left, so Postgres rolled the
    // reservation back, and the lookup was lost too.
    let (left, after) = resynced_after_unanswered(
        &pool,
        &[Failpoint::AdmitCommitUnsent, Failpoint::AdmitLookup],
    )
    .await;

    // Assert: memory counted it until the resync asked, then nothing.
    assert_eq!(left.counted, 0, "Postgres holds nothing");
    assert!(left.in_memory > 0, "memory counted the hold meanwhile");
    assert_eq!(after, 0);
}

/// Starts a transaction on its own connection, assigns it an ID and
/// returns both: the transaction stays open while the connection is held.
async fn open_transaction(pool: &PgPool) -> (sqlx::pool::PoolConnection<sqlx::Postgres>, String) {
    let mut conn = pool.acquire().await.expect("connection");
    sqlx::query("BEGIN")
        .execute(&mut *conn)
        .await
        .expect("begin");
    let id: String = sqlx::query_scalar("SELECT pg_current_xact_id()::text")
        .fetch_one(&mut *conn)
        .await
        .expect("transaction id");
    (conn, id)
}

#[sqlx::test]
async fn a_transaction_still_in_progress_is_never_reported_ended(pool: PgPool) {
    // Arrange: a transaction holds its ID open on a second connection.
    // On a quiet server it is at the snapshot's xmax (nothing newer has
    // completed), where the check once read "no status" as ended; on a
    // busy one it is below xmax and in progress. Neither may be returned.
    let (mut open, id) = open_transaction(&pool).await;
    let mut asker = pool.acquire().await.expect("connection");

    // Act
    let ended = ended_transactions(&mut asker, std::slice::from_ref(&id))
        .await
        .expect("check");

    // Assert
    assert!(ended.is_empty(), "{id} is in progress, reported {ended:?}");
    sqlx::query("ROLLBACK")
        .execute(&mut *open)
        .await
        .expect("rollback");
}

#[sqlx::test]
async fn an_id_this_server_never_assigned_is_kept_until_it_can_say(pool: PgPool) {
    // Arrange: an ID far past anything assigned (a failover to a standby
    // that was behind).
    let mut conn = pool.acquire().await.expect("connection");
    let next: i64 =
        sqlx::query_scalar("SELECT pg_snapshot_xmax(pg_current_snapshot())::text::bigint")
            .fetch_one(&mut *conn)
            .await
            .expect("xmax");
    let unassigned = (next + 1_000_000).to_string();

    // Act
    let ended = ended_transactions(&mut conn, std::slice::from_ref(&unassigned))
        .await
        .expect("check");

    // Assert: "can't say yet" keeps the hold (an over-count), never drops it.
    assert!(ended.is_empty(), "{ended:?}");
}

#[sqlx::test]
async fn committed_and_rolled_back_transactions_are_reported_ended(pool: PgPool) {
    // Arrange: one transaction committed, one rolled back.
    let (mut committed, committed_id) = open_transaction(&pool).await;
    sqlx::query("COMMIT")
        .execute(&mut *committed)
        .await
        .expect("commit");
    let (mut aborted, aborted_id) = open_transaction(&pool).await;
    sqlx::query("ROLLBACK")
        .execute(&mut *aborted)
        .await
        .expect("rollback");
    // A later completed transaction moves xmax past both on a quiet server.
    let (mut later, _) = open_transaction(&pool).await;
    sqlx::query("COMMIT")
        .execute(&mut *later)
        .await
        .expect("commit");
    let mut asker = pool.acquire().await.expect("connection");

    // Act
    let mut ended = ended_transactions(&mut asker, &[committed_id.clone(), aborted_id.clone()])
        .await
        .expect("check");
    ended.sort();

    // Assert
    let mut expected = vec![committed_id, aborted_id];
    expected.sort();
    assert_eq!(ended, expected);
}
