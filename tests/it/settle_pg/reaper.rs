//! The hold reaper: a strict hold left without a settle is settled at its
//! estimate once it outlives its lifetime, exactly once, and never moves a
//! counter; a settled or young hold is left alone.

use std::time::Duration;

use garmr::{
    budget::settle::DURING_OUTAGE_FLAG,
    metrics::{Exposition, Metrics, ReaperFailure},
    store::{HOLD_EXPIRED, HoldReaper, INDEX_LOCK, REAPER_INDEX, ReaperTiming},
};

use super::*;

/// A lifetime the test can outwait: holds older than 50 ms are expired.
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

/// A statement limit the slowed inserts below always pass.
const TIGHT_STATEMENT_TIMEOUT: Duration = Duration::from_millis(200);

/// `short_lived`, with a statement limit a slowed insert passes.
fn tight() -> ReaperTiming {
    ReaperTiming {
        statement_timeout: TIGHT_STATEMENT_TIMEOUT,
        ..short_lived()
    }
}

/// Makes the reaper's first `times` settle inserts sleep past
/// [`TIGHT_STATEMENT_TIMEOUT`], so Postgres cancels them with 57014. The
/// count is a sequence, which a cancelled transaction doesn't roll back.
async fn slow_reaper_inserts(pool: &PgPool, times: i64) {
    for statement in [
        "CREATE SEQUENCE test_reaper_slow".to_owned(),
        format!(
            "CREATE FUNCTION test_reaper_slow() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 IF nextval('test_reaper_slow') <= {times} THEN PERFORM pg_sleep(0.5); END IF;
                 RETURN NEW;
             END $$"
        ),
        "CREATE TRIGGER test_reaper_slow BEFORE INSERT ON ledger_entries
         FOR EACH ROW WHEN (NEW.outcome = 'hold_expired') EXECUTE FUNCTION test_reaper_slow()"
            .to_owned(),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(pool)
            .await
            .expect("slow trigger");
    }
}

/// How many reaper inserts reached the slowing trigger.
async fn slowed_attempts(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM test_reaper_slow",
    )
    .fetch_one(pool)
    .await
    .expect("sequence")
}

fn scrape(metrics: &Metrics) -> String {
    let mut out = Exposition::new();
    metrics.write(&mut out);
    out.finish()
}

#[sqlx::test]
async fn a_read_cancelled_by_its_statement_limit_is_retried_on_a_smaller_window(pool: PgPool) {
    // Arrange: an expired hold, and an insert Postgres cancels once (57014).
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (id, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(SHORT_TTL * 2).await;
    slow_reaper_inserts(&pool, 1).await;
    let metrics = Arc::new(Metrics::new(false));
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), tight())
        .with_metrics(Arc::clone(&metrics));

    // Act
    let reaped = reaper.pass().await.expect("the retry succeeds");

    // Assert: the timed-out insert was tried again and settled once; a
    // timeout the halving cured is not a failure.
    assert!(slowed_attempts(&pool).await >= 2, "cancelled, then retried");
    assert_eq!(reaped.len(), 1);
    assert_eq!(settles_of(&pool, &id).await.len(), 1);
    let text = scrape(&metrics);
    assert!(text.contains("garmr_holds_expired_total 1\n"), "{text}");
    assert!(text.contains("garmr_reaper_pass_failures_total{reason=\"timeout\"} 0\n"));
}

#[sqlx::test]
async fn a_read_that_times_out_at_the_smallest_window_fails_and_is_read_again(pool: PgPool) {
    // Arrange: every reaping insert is cancelled until the trigger goes.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (id, held) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(SHORT_TTL * 2).await;
    slow_reaper_inserts(&pool, i64::MAX).await;
    let metrics = Arc::new(Metrics::new(false));
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), tight())
        .with_metrics(Arc::clone(&metrics));

    // Act: one pass that can't get past the hold, then one that can.
    let failed = reaper.pass().await.expect_err("cancelled at a second");
    let smallest = reaper.window();
    let lagging = scrape(&metrics);
    sqlx::query("DROP TRIGGER test_reaper_slow ON ledger_entries")
        .execute(&pool)
        .await
        .expect("drop trigger");
    let reaped = reaper.pass().await.expect("second pass");

    // Assert: halved down to a second, then a timeout failure, counted; the
    // watermark stayed before the hold, so the next pass settles it.
    assert_eq!(failed.failure, ReaperFailure::Timeout);
    assert_eq!(smallest, Duration::from_secs(1));
    assert_eq!(settles_of(&pool, &id).await.len(), 1);
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].amount_micros, held);
    assert!(
        lagging.contains("garmr_reaper_pass_failures_total{reason=\"timeout\"} 1\n"),
        "{lagging}"
    );
    assert!(scrape(&metrics).contains("garmr_holds_expired_total 1\n"));
}

#[sqlx::test]
async fn a_failed_read_checks_the_index_again_so_a_dropped_one_is_rebuilt(pool: PgPool) {
    // Arrange: a first pass builds the index; then it is dropped, and the
    // next reaping insert fails outright (not a timeout).
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let metrics = Arc::new(Metrics::new(false));
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived())
        .with_metrics(Arc::clone(&metrics));
    reaper.pass().await.expect("first pass");
    assert_eq!(reaper_index(&pool).await, Some(("brin".to_owned(), true)));
    sqlx::query(sqlx::AssertSqlSafe(format!("DROP INDEX {REAPER_INDEX}")))
        .execute(&pool)
        .await
        .expect("drop index");
    let (id, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(SHORT_TTL * 2).await;
    for statement in [
        "CREATE FUNCTION test_reaper_refuse() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'refused by the test'; END $$",
        "CREATE TRIGGER test_reaper_refuse BEFORE INSERT ON ledger_entries
         FOR EACH ROW WHEN (NEW.outcome = 'hold_expired') EXECUTE FUNCTION test_reaper_refuse()",
    ] {
        sqlx::query(statement)
            .execute(&pool)
            .await
            .expect("trigger");
    }

    // Act
    let failed = reaper.pass().await.expect_err("refused");
    sqlx::query("DROP TRIGGER test_reaper_refuse ON ledger_entries")
        .execute(&pool)
        .await
        .expect("drop trigger");
    let reaped = reaper.pass().await.expect("after");

    // Assert: a read failure, counted; the next pass rebuilt the index
    // before reading, and settled the hold.
    assert_eq!(failed.failure, ReaperFailure::Read);
    assert!(scrape(&metrics).contains("garmr_reaper_pass_failures_total{reason=\"read\"} 1\n"));
    assert_eq!(reaper_index(&pool).await, Some(("brin".to_owned(), true)));
    assert_eq!(reaped.len(), 1);
    assert_eq!(settles_of(&pool, &id).await.len(), 1);
}

#[sqlx::test]
async fn a_hold_reserved_during_an_outage_keeps_that_flag_when_reaped(pool: PgPool) {
    // Arrange: a strict reserve flagged during_outage, as a replayed outage
    // admission writes it (copied from a real reserve, under a new ID).
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (source, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    let id = RequestId::generate();
    sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
             override_version, provider, enforcement, flags)
         SELECT $2, 'reserve', started_at, org_id, team_id, membership_id, key_id,
                amount_micros, tokens, requested_model, catalog_version, override_version,
                provider, enforcement, ARRAY[$3::text]
         FROM ledger_entries WHERE request_id = $1 AND kind = 'reserve'",
    )
    .bind(source.as_str())
    .bind(id.as_str())
    .bind(DURING_OUTAGE_FLAG)
    .execute(&pool)
    .await
    .expect("outage reserve");
    tokio::time::sleep(SHORT_TTL * 2).await;
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());

    // Act
    let reaped = reaper.pass().await.expect("pass");

    // Assert: both holds reaped; the outage one keeps its flag, then gains
    // hold_expired.
    assert_eq!(reaped.len(), 2);
    let settles = settles_of(&pool, &id).await;
    assert_eq!(settles.len(), 1);
    assert_eq!(settles[0].2, HOLD_EXPIRED);
    assert_eq!(
        settles[0].3,
        vec![DURING_OUTAGE_FLAG.to_owned(), HOLD_EXPIRED.to_owned()]
    );
}

#[sqlx::test]
async fn a_pass_that_reads_to_the_cut_off_counts_its_holds_and_resets_its_lag(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let metrics = Arc::new(Metrics::new(false));
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived())
        .with_metrics(Arc::clone(&metrics));
    orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(SHORT_TTL * 2).await;

    // Act
    let before = scrape(&metrics);
    reaper.pass().await.expect("pass");
    let after = scrape(&metrics);

    // Assert
    let behind = |text: &str| -> f64 {
        text.lines()
            .find_map(|line| line.strip_prefix("garmr_reaper_behind_seconds "))
            .expect("the gauge")
            .parse()
            .expect("a number")
    };
    assert!(before.contains("garmr_holds_expired_total 0\n"));
    assert!(after.contains("garmr_holds_expired_total 2\n"), "{after}");
    assert!(behind(&after) < behind(&before), "{before}\n{after}");
}

#[tokio::test]
async fn a_pass_that_cannot_reach_the_database_is_counted_as_an_index_failure() {
    // Arrange: nothing listens on port 1; the first call is the index check
    // (this waits out the reaper's 5 s connection wait, so it lives here,
    // not among the unit tests).
    let pool = PgPool::connect_lazy("postgres://garmr@127.0.0.1:1/none").expect("lazy pool");
    let metrics = Arc::new(Metrics::new(false));
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool), ReaperTiming::default())
        .with_metrics(Arc::clone(&metrics));

    // Act
    let error = reaper.pass().await.expect_err("no database");

    // Assert: the stage is named and counted, and the lag stays written.
    assert_eq!(error.failure, ReaperFailure::Index);
    assert!(error.reaped.is_empty());
    let text = scrape(&metrics);
    assert!(
        text.contains("garmr_reaper_pass_failures_total{reason=\"index\"} 1\n"),
        "{text}"
    );
    assert!(text.contains("garmr_reaper_behind_seconds "), "{text}");
}

#[sqlx::test]
async fn a_pass_that_reaps_some_holds_then_fails_counts_and_keeps_what_it_reaped(pool: PgPool) {
    // Arrange: two holds in different one-second windows, and a trigger that
    // refuses the reaper's settle for the second one only.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (first, first_held) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (second, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    tokio::time::sleep(SHORT_TTL * 2).await;
    for statement in [
        "CREATE FUNCTION test_reaper_refuse_one() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'refused by the test'; END $$"
            .to_owned(),
        format!(
            "CREATE TRIGGER test_reaper_refuse_one BEFORE INSERT ON ledger_entries
             FOR EACH ROW WHEN (NEW.outcome = 'hold_expired' AND NEW.request_id = '{}')
             EXECUTE FUNCTION test_reaper_refuse_one()",
            second.as_str()
        ),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&pool)
            .await
            .expect("trigger");
    }
    let timing = ReaperTiming {
        window: Duration::from_secs(1),
        lookback: Duration::from_secs(10),
        ..short_lived()
    };
    let metrics = Arc::new(Metrics::new(false));
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), timing)
        .with_metrics(Arc::clone(&metrics));

    // Act: a pass that settles the first hold, then fails on the second;
    // then, with the trigger gone, the next pass.
    let failed = reaper.pass().await.expect_err("refused on the second hold");
    let partway = scrape(&metrics);
    sqlx::query("DROP TRIGGER test_reaper_refuse_one ON ledger_entries")
        .execute(&pool)
        .await
        .expect("drop trigger");
    let reaped = reaper.pass().await.expect("second pass");

    // Assert: the failure carries the hold settled before it, and the counter
    // counts it; the next pass settles only the second, once each.
    assert_eq!(failed.failure, ReaperFailure::Read);
    assert_eq!(failed.reaped.len(), 1);
    assert_eq!(failed.reaped[0].request_id, first.as_str());
    assert_eq!(failed.reaped[0].amount_micros, first_held);
    assert!(
        partway.contains("garmr_holds_expired_total 1\n"),
        "{partway}"
    );
    assert!(
        partway.contains("garmr_reaper_pass_failures_total{reason=\"read\"} 1\n"),
        "{partway}"
    );
    assert_eq!(reaped.len(), 1);
    assert_eq!(reaped[0].request_id, second.as_str());
    assert!(scrape(&metrics).contains("garmr_holds_expired_total 2\n"));
    assert_eq!(settles_of(&pool, &first).await.len(), 1);
    assert_eq!(settles_of(&pool, &second).await.len(), 1);
}

/// A mixed fleet: an `mcp` gateway's strict tool-call hold (a reserve with
/// `tool_calls = 1`) reaped by a gateway of either build is settled at its
/// call count, as at its amount and tokens. Migration 0010 gives every
/// build the column, so a default build's reaper must copy it too, or the
/// ledger says 0 calls while the counter keeps the held call.
#[sqlx::test]
async fn an_expired_tool_call_hold_keeps_its_call_count_in_either_build(pool: PgPool) {
    // Arrange: a reserve for a tool call, as an `mcp` gateway writes it,
    // copied from a real orphaned hold under a request ID of its own.
    let mut conn = conn(&pool).await;
    tenant(&mut conn, "acme", ALICE_KEY).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;
    let (model_call, _) = orphaned_hold(&gate, &who, UtcDateTime::now()).await;
    let tool_call = RequestId::generate();
    sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, tool_calls, requested_model,
             catalog_version, override_version, provider, enforcement, flags)
         SELECT $2, 'reserve', started_at, org_id, team_id, membership_id, key_id,
                amount_micros, tokens, 1, requested_model, catalog_version,
                override_version, provider, enforcement, flags
         FROM ledger_entries WHERE request_id = $1 AND kind = 'reserve'",
    )
    .bind(model_call.as_str())
    .bind(tool_call.as_str())
    .execute(&pool)
    .await
    .expect("a tool call's reserve");
    tokio::time::sleep(SHORT_TTL * 2).await;
    let mut reaper = HoldReaper::with_timing(&PgStore::from_pool(pool.clone()), short_lived());

    // Act
    let reaped = reaper.pass().await.expect("pass");

    // Assert: both settled; the tool call's settle keeps its one call.
    assert_eq!(reaped.len(), 2);
    let calls: Vec<(String, i64)> = sqlx::query_as(
        "SELECT request_id, tool_calls FROM ledger_entries
         WHERE kind = 'settle' ORDER BY request_id = $1 DESC",
    )
    .bind(tool_call.as_str())
    .fetch_all(&pool)
    .await
    .expect("settles");
    assert_eq!(
        calls,
        vec![
            (tool_call.as_str().to_owned(), 1),
            (model_call.as_str().to_owned(), 0)
        ]
    );
}
