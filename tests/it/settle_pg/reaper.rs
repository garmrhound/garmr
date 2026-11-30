//! The hold reaper: a strict hold left without a settle is settled at its
//! estimate once it outlives its lifetime, exactly once, and never moves a
//! counter; a settled or young hold is left alone.

use std::time::Duration;

use garmr::store::{HOLD_EXPIRED, HoldReaper, INDEX_LOCK, REAPER_INDEX, ReaperTiming};

use super::*;

/// A lifetime the test can outwait: holds older than 50 ms are expired.
const SHORT_TTL: Duration = Duration::from_millis(50);

fn short_lived() -> ReaperTiming {
    ReaperTiming {
        ttl: SHORT_TTL,
        every: Duration::from_millis(10),
        lookback: Duration::from_secs(3600),
        window: Duration::from_secs(600),
    }
}

/// A strict hold for `who`, never settled: what a crash between the
/// reservation and its settlement leaves.
async fn orphaned_hold(gate: &PgBudgetGate, who: &Identity, now: UtcDateTime) -> (RequestId, i64) {
    let id = RequestId::generate();
    let admission = admit_at(gate, who, &id, now).await.expect("admitted");
    (id, admission.held.get())
}

/// The settle entries for `id`: (amount, tokens, outcome, flags).
async fn settles_of(pool: &PgPool, id: &RequestId) -> Vec<(i64, i64, String, Vec<String>)> {
    sqlx::query_as(
        "SELECT amount_micros, tokens, outcome, flags FROM ledger_entries
         WHERE request_id = $1 AND kind = 'settle'",
    )
    .bind(id.as_str())
    .fetch_all(pool)
    .await
    .expect("settles")
}

/// (amount, tokens) of `id`'s reserve.
async fn reserve_of(pool: &PgPool, id: &RequestId) -> (i64, i64) {
    sqlx::query_as(
        "SELECT amount_micros, tokens FROM ledger_entries
         WHERE request_id = $1 AND kind = 'reserve'",
    )
    .bind(id.as_str())
    .fetch_one(pool)
    .await
    .expect("reserve")
}

#[sqlx::test]
async fn an_expired_hold_is_settled_at_its_estimate_and_moves_no_counter(pool: PgPool) {
    // Arrange: a strict hold nobody settles, older than the lifetime.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let (id, held) = orphaned_hold(&gate, &who, now).await;
    let before = spent_on(&pool, &who, now).await.expect("counter");
    tokio::time::sleep(SHORT_TTL * 2).await;
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());

    // Act
    let reaped = reaper.pass().await.expect("pass");

    // Assert: one settle, at the reserve's amount and tokens, flagged; the
    // counters still say what they said (the estimate).
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].request_id, id.as_str());
    assert_eq!(reaped[0].amount_micros, held);
    let (amount, tokens) = reserve_of(&pool, &id).await;
    assert_eq!(
        settles_of(&pool, &id).await,
        vec![(
            amount,
            tokens,
            HOLD_EXPIRED.to_owned(),
            vec![HOLD_EXPIRED.to_owned()]
        )]
    );
    assert_eq!(spent_on(&pool, &who, now).await, Some(before));
    assert_eq!(
        before.0, held,
        "the counter held the estimate before and after"
    );
}

#[sqlx::test]
async fn a_reaped_hold_is_never_reaped_again(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (id, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(SHORT_TTL * 2).await;
    let store = PgStore::from_pool(pool.clone());
    let mut reaper = HoldReaper::with_timing(&store, short_lived());
    assert_eq!(reaper.pass().await.expect("first pass").len(), 1);

    // Act: the same reaper again, and a new one that reads the whole
    // lookback again (what a restarted gateway, or a second one, does).
    let again = reaper.pass().await.expect("second pass");
    let fresh = HoldReaper::with_timing(&store, short_lived())
        .pass()
        .await
        .expect("fresh reaper");

    // Assert
    assert!(again.is_empty());
    assert!(fresh.is_empty());
    assert_eq!(settles_of(&pool, &id).await.len(), 1);
}

#[sqlx::test]
async fn two_reapers_at_once_write_one_settle(pool: PgPool) {
    // Arrange: two gateways' reapers, ten orphaned holds.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    for _ in 0..10 {
        orphaned_hold(&gate, &who, now).await;
    }
    tokio::time::sleep(SHORT_TTL * 2).await;
    let store = PgStore::from_pool(pool.clone());
    let mut first = HoldReaper::with_timing(&store, short_lived());
    let mut second = HoldReaper::with_timing(&store, short_lived());

    // Act
    let (a, b) = tokio::join!(first.pass(), second.pass());

    // Assert: between them, each hold reaped once.
    let total = a.expect("first").len() + b.expect("second").len();
    assert_eq!(total, 10);
    let settles = count(
        &pool,
        "SELECT count(*) FROM ledger_entries WHERE kind = 'settle' AND outcome = 'hold_expired'",
    )
    .await;
    assert_eq!(settles, 10);
    let open = count(
        &pool,
        "SELECT count(*) FROM ledger_entries r WHERE kind = 'reserve' AND NOT EXISTS
             (SELECT 1 FROM ledger_entries s WHERE s.request_id = r.request_id
                                               AND s.kind = 'settle')",
    )
    .await;
    assert_eq!(open, 0, "no hold left without a settle");
}

#[sqlx::test]
async fn a_settled_hold_is_left_alone(pool: PgPool) {
    // Arrange: a hold settled the normal way, then expired.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let id = RequestId::generate();
    let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
    let cost = actual(&admission, &usage(40, 12));
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 8, fresh_outage());
    sink.record(completed(&who, &id, admission, usage(40, 12)));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;
    tokio::time::sleep(SHORT_TTL * 2).await;
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());

    // Act
    let reaped = reaper.pass().await.expect("pass");

    // Assert: nothing reaped; the real settle stands.
    assert!(reaped.is_empty());
    let settles = settles_of(&pool, &id).await;
    assert_eq!(settles.len(), 1);
    assert_eq!(settles[0].0, cost);
    assert_ne!(settles[0].2, HOLD_EXPIRED);
}

#[sqlx::test]
async fn a_hold_younger_than_its_lifetime_waits_then_is_reaped(pool: PgPool) {
    // Arrange: a lifetime of a minute, so the new hold is young.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (id, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    let store = PgStore::from_pool(pool.clone());
    let young = ReaperTiming {
        ttl: Duration::from_secs(60),
        ..short_lived()
    };

    // Act: one reaper that thinks it young, then one that thinks it old.
    let early = HoldReaper::with_timing(&store, young)
        .pass()
        .await
        .expect("early pass");
    tokio::time::sleep(SHORT_TTL * 2).await;
    let late = HoldReaper::with_timing(&store, short_lived())
        .pass()
        .await
        .expect("late pass");

    // Assert
    assert!(early.is_empty(), "a young hold is not reaped");
    assert_eq!(late.len(), 1);
    assert_eq!(settles_of(&pool, &id).await.len(), 1);
}

#[sqlx::test]
async fn a_watermark_carries_over_so_a_hold_is_read_once_it_expires(pool: PgPool) {
    // Arrange: one reaper, a pass before the hold exists.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());
    assert!(reaper.pass().await.expect("empty pass").is_empty());
    let (id, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;

    // Act: the same reaper, once the hold has expired.
    tokio::time::sleep(SHORT_TTL * 2).await;
    let reaped = reaper.pass().await.expect("pass");

    // Assert: the hold, inserted after the first pass's cut-off, is read.
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].request_id, id.as_str());
}

#[sqlx::test]
async fn a_settlement_after_its_hold_was_reaped_changes_nothing(pool: PgPool) {
    // Arrange: a request that outlives its hold's lifetime.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let now = UtcDateTime::now();
    let id = RequestId::generate();
    let admission = admit_at(&gate, &who, &id, now).await.expect("admitted");
    let held = admission.held.get();
    tokio::time::sleep(SHORT_TTL * 2).await;
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());
    assert_eq!(reaper.pass().await.expect("pass").len(), 1);

    // Act: its settlement finally arrives.
    let (sink, writer) = ledger(PgStore::from_pool(pool.clone()), 8, fresh_outage());
    sink.record(completed(&who, &id, admission, usage(40, 12)));
    drop(sink);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: a replay to the ledger; the request stays at its estimate.
    let settles = settles_of(&pool, &id).await;
    assert_eq!(settles.len(), 1);
    assert_eq!(settles[0].2, HOLD_EXPIRED);
    assert_eq!(spent_on(&pool, &who, now).await.map(|(m, _)| m), Some(held));
}

#[sqlx::test]
async fn the_spawned_reaper_settles_an_expired_hold(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (id, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;

    // Act: the background task, as `main` starts it.
    let handle = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived()).spawn();
    let mut settled = 0;
    for _ in 0..200 {
        settled = settles_of(&pool, &id).await.len();
        if settled > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    drop(handle);

    // Assert
    assert_eq!(settled, 1);
}

/// (method, valid) of the reaper's index, if it exists.
async fn reaper_index(pool: &PgPool) -> Option<(String, bool)> {
    sqlx::query_as(
        "SELECT am.amname::text, i.indisvalid FROM pg_index i
         JOIN pg_class c ON c.oid = i.indexrelid
         JOIN pg_am am ON am.oid = c.relam
         WHERE c.relname = $1",
    )
    .bind(REAPER_INDEX)
    .fetch_optional(pool)
    .await
    .expect("index")
}

#[sqlx::test]
async fn the_first_pass_builds_a_valid_brin_index_on_insert_time(pool: PgPool) {
    // Arrange: migrations build no index on `at`.
    assert_eq!(reaper_index(&pool).await, None);
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());

    // Act
    reaper.pass().await.expect("pass");

    // Assert
    assert_eq!(reaper_index(&pool).await, Some(("brin".to_owned(), true)));
}

#[sqlx::test]
async fn an_index_an_interrupted_build_left_invalid_is_rebuilt(pool: PgPool) {
    // Arrange: an index Postgres marks invalid, as a cancelled concurrent
    // build leaves it (needs a superuser, as the compose Postgres's is).
    sqlx::query("CREATE INDEX ledger_entries_at_brin ON ledger_entries USING brin (at)")
        .execute(&pool)
        .await
        .expect("index");
    sqlx::query(
        "UPDATE pg_index SET indisvalid = false
         WHERE indexrelid = 'ledger_entries_at_brin'::regclass",
    )
    .execute(&pool)
    .await
    .expect("mark invalid");
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (id, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(SHORT_TTL * 2).await;
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());

    // Act
    let reaped = reaper.pass().await.expect("pass");

    // Assert: dropped, built again valid, and the pass went on to reap.
    assert_eq!(reaper_index(&pool).await, Some(("brin".to_owned(), true)));
    assert_eq!(reaped.len(), 1);
    assert_eq!(settles_of(&pool, &id).await.len(), 1);
}

#[sqlx::test]
async fn while_another_instance_builds_the_index_a_pass_waits_for_it(pool: PgPool) {
    // Arrange: another instance holds the build lock.
    let mut other = pool.acquire().await.expect("connection");
    sqlx::query("SELECT pg_advisory_lock($1)")
        .bind(INDEX_LOCK)
        .execute(&mut *other)
        .await
        .expect("lock");
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (id, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(SHORT_TTL * 2).await;
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());

    // Act: one pass while the lock is held, one after it is released.
    let waiting = reaper.pass().await.expect("pass while locked");
    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(INDEX_LOCK)
        .execute(&mut *other)
        .await
        .expect("unlock");
    let after = reaper.pass().await.expect("pass after");

    // Assert: nothing built or read while the other held it; then both.
    assert!(waiting.is_empty());
    assert_eq!(reaper_index(&pool).await, Some(("brin".to_owned(), true)));
    assert_eq!(after.len(), 1);
    assert_eq!(settles_of(&pool, &id).await.len(), 1);
}
