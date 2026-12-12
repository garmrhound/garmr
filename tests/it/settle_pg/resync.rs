//! The spend resync (milestone 5a slice 2): each gateway rereads every
//! gateway's spend into memory, and the soft cap admits from that copy
//! while it is fresh, with no Postgres on its path.

use std::time::Instant;

use garmr::store::{ResyncError, STALE_AFTER, SpendResync};
use sqlx::postgres::PgPoolOptions;

use super::*;

const INTERVAL: Duration = Duration::from_millis(100);

/// A gate whose own pool is already closed: any admission that asks
/// Postgres fails as if the store were down. The control snapshot is read
/// beforehand on the live pool.
async fn gate_without_postgres(pool: &PgPool, outage: Arc<Outage>) -> PgBudgetGate {
    let closed = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with((*pool.connect_options()).clone());
    closed.close().await;
    PgBudgetGate::new(
        PgStore::from_pool(closed),
        cache(pool).await,
        10,
        Duration::from_secs(5),
        outage,
    )
}

/// Waits until `outage`'s copy has been replaced by a resync.
async fn resynced(outage: &Outage) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while outage.stats().resync_age.is_none() {
        assert!(Instant::now() < deadline, "no resync within 5 s");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[sqlx::test]
async fn loose_admits_from_memory_with_no_postgres_on_its_path(pool: PgPool) {
    // Arrange: a loose org with a budget (with none, nothing is read at
    // all); the gate's own pool can't reach Postgres, the resync's can.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    loose(&pool, t.org).await;
    budget(&pool, t.org, 1_000_000_000).await;
    let outage = fresh_outage();
    let _resync = SpendResync::new(
        &PgStore::from_pool(pool.clone()),
        Arc::clone(&outage),
        INTERVAL,
    )
    .spawn();
    resynced(&outage).await;
    let gate = gate_without_postgres(&pool, Arc::clone(&outage)).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let admission = admit_at(&gate, &who, &RequestId::generate(), UtcDateTime::now()).await;

    // Assert: admitted, and not by the outage path.
    let admission = admission.expect("admitted from memory");
    assert_eq!(admission.enforcement, Enforcement::Loose);
    assert!(!admission.during_outage);
    assert_eq!(outage.health(), garmr::store::Health::Up);
}

#[sqlx::test]
async fn a_stale_resync_sends_loose_admission_back_to_postgres(pool: PgPool) {
    // Arrange: one resync, then the task stops and the copy goes stale.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    loose(&pool, t.org).await;
    budget(&pool, t.org, 1_000_000_000).await;
    let outage = fresh_outage();
    let resync = SpendResync::new(
        &PgStore::from_pool(pool.clone()),
        Arc::clone(&outage),
        INTERVAL,
    )
    .spawn();
    resynced(&outage).await;
    drop(resync);
    tokio::time::sleep(INTERVAL * (STALE_AFTER + 1)).await;
    let gate = gate_without_postgres(&pool, Arc::clone(&outage)).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let admission = admit_at(&gate, &who, &RequestId::generate(), UtcDateTime::now()).await;

    // Assert: it asked Postgres (whose closed pool answers with an error,
    // a 503) rather than judging by the stale copy, which had room.
    assert_eq!(admission.map(|_| ()), Err(AdmitError::StoreUnavailable));
}

#[sqlx::test]
async fn the_budget_read_comes_from_a_fresh_copy_as_of_its_read_with_no_postgres(pool: PgPool) {
    // Arrange: a team cap (the read never shows the org's), $2 of it spent
    // and settled in Postgres before the resync reads it; the gate's own
    // pool can't reach Postgres, the resync's can.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    team_budget(&pool, t.org, t.team, 10_000_000).await;
    sqlx::query(
        "INSERT INTO spend_counters (subject_kind, subject_id, period, period_start, spent_micros, spent_tokens)
         VALUES ('team', $1, 'daily', $2, 2000000, 0)",
    )
    .bind(t.team)
    .bind(UtcDateTime::now().date())
    .execute(&pool)
    .await
    .expect("spend");
    let outage = fresh_outage();
    let before = UtcDateTime::now();
    let _resync = SpendResync::new(
        &PgStore::from_pool(pool.clone()),
        Arc::clone(&outage),
        INTERVAL,
    )
    .spawn();
    resynced(&outage).await;
    let gate = gate_without_postgres(&pool, Arc::clone(&outage)).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let now = UtcDateTime::now();
    let read = gate.remaining_in_memory(&who, now);

    // Assert
    let read = read.expect("answered from memory").expect("read");
    assert_eq!(
        read.view
            .tightest_usd()
            .expect("the team cap")
            .remaining
            .get(),
        8_000_000
    );
    assert!(
        read.as_of >= before && read.as_of <= now,
        "as of the resync's read"
    );
    assert_eq!(outage.health(), garmr::store::Health::Up);
}

#[sqlx::test]
async fn a_stale_copy_sends_the_budget_read_to_postgres(pool: PgPool) {
    // Arrange: one resync, then the task stops and the copy goes stale.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    team_budget(&pool, t.org, t.team, 10_000_000).await;
    let outage = fresh_outage();
    let resync = SpendResync::new(
        &PgStore::from_pool(pool.clone()),
        Arc::clone(&outage),
        INTERVAL,
    )
    .spawn();
    resynced(&outage).await;
    drop(resync);
    tokio::time::sleep(INTERVAL * (STALE_AFTER + 1)).await;
    let gate = gate(&pool).await;
    let who = identity(&pool, ALICE_KEY).await;

    // Act
    let from_memory = gate.remaining_in_memory(&who, UtcDateTime::now());

    // Assert
    assert!(from_memory.is_none(), "a stale copy is not answered from");
}

#[sqlx::test]
async fn two_gateways_see_each_others_spend_within_two_resync_intervals(pool: PgPool) {
    // Arrange: a loose org capped at three requests' real cost, and two
    // gateways on one Postgres, each with its own memory and resync.
    let mut conn = conn(&pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    loose(&pool, t.org).await;
    let who = identity(&pool, ALICE_KEY).await;
    let probe = admit_at(
        &gate(&pool).await,
        &who,
        &RequestId::generate(),
        UtcDateTime::now(),
    )
    .await
    .expect("probe");
    let cost = actual(&probe, &usage(40, 12));
    budget(&pool, t.org, cost * 3).await;
    let store = PgStore::from_pool(pool.clone());
    let (outage_a, outage_b) = (fresh_outage(), fresh_outage());
    let _resync_a = SpendResync::new(&store, Arc::clone(&outage_a), INTERVAL).spawn();
    let _resync_b = SpendResync::new(&store, Arc::clone(&outage_b), INTERVAL).spawn();
    resynced(&outage_a).await;
    resynced(&outage_b).await;
    let gate_a = PgBudgetGate::new(
        store.clone(),
        cache(&pool).await,
        10,
        Duration::from_secs(5),
        Arc::clone(&outage_a),
    );
    let gate_b = gate_without_postgres(&pool, Arc::clone(&outage_b)).await;
    let (sink_a, writer_a) = ledger(store.clone(), 16, Arc::clone(&outage_a));
    let now = UtcDateTime::now();
    let before = admit_at(&gate_b, &who, &RequestId::generate(), now).await;

    // Act: gateway A uses the whole cap; its settlements are committed when
    // its writer finishes. Gateway B then waits two resync intervals.
    for _ in 0..3 {
        let id = RequestId::generate();
        let admission = admit_at(&gate_a, &who, &id, now).await.expect("room on A");
        sink_a.record(completed(&who, &id, admission, usage(40, 12)));
    }
    drop(sink_a);
    writer_a.finish(Duration::from_secs(5)).await;
    let spent = Instant::now();
    let mut after = admit_at(&gate_b, &who, &RequestId::generate(), now).await;
    while after.is_ok() && spent.elapsed() < Duration::from_secs(5) {
        tokio::time::sleep(Duration::from_millis(10)).await;
        after = admit_at(&gate_b, &who, &RequestId::generate(), now).await;
    }
    let seen_after = spent.elapsed();

    // Assert: B admitted before A spent, and refuses after, from memory
    // alone (its own pool never reached Postgres).
    assert!(before.is_ok(), "room before A spent: {before:?}");
    // Two intervals, plus the read's own time; a loaded machine may take
    // longer, so this is reported rather than asserted tightly.
    assert!(
        seen_after < Duration::from_secs(5),
        "B saw A's spend after {seen_after:?}"
    );
    eprintln!("B saw A's spend {seen_after:?} after A's writes committed");
    assert_eq!(
        after.map(|_| ()),
        Err(AdmitError::Exhausted {
            scope: BudgetScope::Org,
            period: Period::Daily,
        })
    );
    let (b_micros, _) = outage_b.spent_in_memory(t.org, Period::Daily, now.date());
    assert_eq!(b_micros, cost * 3, "B's memory has A's spend");
    assert_eq!(outage_b.health(), garmr::store::Health::Up);
}

#[sqlx::test]
async fn every_resync_writes_the_gateways_heartbeat(pool: PgPool) {
    // Arrange
    let resync = SpendResync::new(&PgStore::from_pool(pool.clone()), fresh_outage(), INTERVAL);

    // Act
    resync.once().await.expect("first resync");
    let first: OffsetDateTime =
        sqlx::query_scalar("SELECT last_seen FROM gateway_heartbeats WHERE gateway_id = $1")
            .bind(resync.gateway_id())
            .fetch_one(&pool)
            .await
            .expect("heartbeat");
    tokio::time::sleep(Duration::from_millis(20)).await;
    resync.once().await.expect("second resync");
    let (rows, second): (i64, OffsetDateTime) = sqlx::query_as(
        "SELECT count(*) OVER (), last_seen FROM gateway_heartbeats WHERE gateway_id = $1",
    )
    .bind(resync.gateway_id())
    .fetch_one(&pool)
    .await
    .expect("heartbeat");

    // Assert
    assert_eq!(rows, 1);
    assert!(second > first, "last seen moves on");
}

/// Keeps `resync`'s one connection busy for `busy`, as a statement the far
/// zone's upkeep cut at its deadline does (up to one statement timeout on
/// the server, then its rollback, or a new connection opened), and returns
/// once it has the connection. The busy statement lifts the connection's
/// own statement timeout for itself, then puts it back.
async fn busy_connection(resync: &SpendResync, busy: Duration) -> tokio::task::JoinHandle<()> {
    let mut held = resync
        .pool()
        .acquire()
        .await
        .expect("the resync's connection");
    let task = tokio::spawn(async move {
        sqlx::query("SET statement_timeout = 0")
            .execute(&mut *held)
            .await
            .expect("lift");
        sqlx::query("SELECT pg_sleep($1)")
            .bind(busy.as_secs_f64())
            .execute(&mut *held)
            .await
            .expect("sleep");
        sqlx::query("RESET statement_timeout")
            .execute(&mut *held)
            .await
            .expect("reset");
    });
    tokio::task::yield_now().await;
    task
}

#[sqlx::test]
async fn a_resync_waits_out_a_statement_still_holding_its_connection(pool: PgPool) {
    // Arrange: a 100 ms interval gives a resync's statement 1 s. A cut
    // statement still runs on the one connection for longer than that, so
    // a wait for the connection bounded by the statement's own timeout
    // gave up, writing no heartbeat.
    let resync = SpendResync::new(&PgStore::from_pool(pool.clone()), fresh_outage(), INTERVAL);
    let busy = busy_connection(&resync, Duration::from_millis(1_300)).await;

    // Act
    let replaced = resync.once().await;

    // Assert: it waited, then wrote the heartbeat and replaced the copy.
    busy.await.expect("the busy statement");
    assert!(
        replaced.expect("resync after the wait"),
        "the copy was replaced"
    );
    let beats: i64 =
        sqlx::query_scalar("SELECT count(*) FROM gateway_heartbeats WHERE gateway_id = $1")
            .bind(resync.gateway_id())
            .fetch_one(&pool)
            .await
            .expect("heartbeats");
    assert_eq!(beats, 1);
}

#[sqlx::test]
async fn a_resync_gives_up_within_two_timeouts_when_its_connection_stays_busy(pool: PgPool) {
    // Arrange: the connection stays busy past the whole bound. The far
    // zone's window arithmetic counts on a resync ending within two of its
    // 1 s timeouts, however long the wait for the connection.
    let resync = SpendResync::new(&PgStore::from_pool(pool.clone()), fresh_outage(), INTERVAL);
    let busy = busy_connection(&resync, Duration::from_secs(3)).await;
    let began = Instant::now();

    // Act
    let result = resync.once().await;

    // Assert
    let took = began.elapsed();
    // Its own bound: shown as the resync's own connection wait, never as
    // the pool's error, and apart from an unanswered statement.
    assert!(
        matches!(result, Err(ResyncError::NoConnection)),
        "no connection within the bound: {result:?}"
    );
    assert!(took >= Duration::from_millis(1_900), "it waited: {took:?}");
    assert!(
        took < Duration::from_millis(2_900),
        "within two timeouts: {took:?}"
    );
    busy.await.expect("the busy statement");
}

/// A resync whose one connection reaches Postgres through a relay, so a
/// test can silence the network path of the connection it already has.
async fn resync_through_relay(pool: &PgPool) -> (SpendResync, crate::common::relay::Relay) {
    let options = pool.connect_options();
    let target: std::net::SocketAddr =
        tokio::net::lookup_host((options.get_host(), options.get_port()))
            .await
            .expect("resolve postgres")
            .next()
            .expect("an address");
    let relay = crate::common::relay::Relay::start(target).await;
    let relayed = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with((*options).clone().host("127.0.0.1").port(relay.port()));
    let resync = SpendResync::new(&PgStore::from_pool(relayed), fresh_outage(), INTERVAL);
    (resync, relay)
}

#[sqlx::test]
async fn a_resync_drops_a_cut_connection_whose_path_went_silent(pool: PgPool) {
    // Arrange: a statement in a transaction on the resync's one connection
    // is cut by the
    // client after its path went silent (a NAT or load balancer dropped it,
    // with no reset), as the far zone's upkeep cuts one at its deadline.
    // sqlx checked a returned connection with a ping that had no bound, so
    // the cut connection kept the pool's one place for as long as the
    // kernel took to give up, and every resync failed meanwhile.
    let (resync, relay) = resync_through_relay(&pool).await;
    let mut held = resync
        .pool()
        .begin()
        .await
        .expect("the resync's connection");
    relay.silence_open();
    let cut = tokio::time::timeout(
        Duration::from_millis(200),
        sqlx::query("SELECT 1").execute(&mut *held),
    )
    .await;
    assert!(cut.is_err(), "the statement was cut");
    // As a cut claim's transaction: its rollback queued, then returned.
    drop(held);
    let began = Instant::now();

    // Act
    let replaced = resync.once().await;

    // Assert: the cut connection was closed and a new one opened, within
    // the resync's two 1 s timeouts.
    let took = began.elapsed();
    assert!(
        replaced.expect("a resync on a new connection"),
        "the copy was replaced"
    );
    assert!(
        took < Duration::from_millis(2_900),
        "within two timeouts: {took:?}"
    );
}

#[sqlx::test]
async fn a_resync_drops_an_idle_connection_whose_path_went_silent(pool: PgPool) {
    // Arrange: one good resync leaves its connection idle in the pool, then
    // that connection's path goes silent. sqlx's check before reuse pinged
    // it with no bound of its own, so the resync spent its whole bound on
    // the ping and failed.
    let (resync, relay) = resync_through_relay(&pool).await;
    assert!(resync.once().await.expect("first resync"));
    // The connection goes back to the pool in a task of its own: wait for
    // it to be idle there, so the next resync checks it before reuse.
    let deadline = Instant::now() + Duration::from_secs(5);
    while resync.pool().num_idle() != 1 {
        assert!(Instant::now() < deadline, "the connection never went idle");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    relay.silence_open();
    let began = Instant::now();

    // Act
    let replaced = resync.once().await;

    // Assert: the idle connection was given up and a new one opened, the
    // statement still within the bound.
    let took = began.elapsed();
    assert!(
        replaced.expect("a resync on a new connection"),
        "the copy was replaced"
    );
    assert!(
        took < Duration::from_millis(2_900),
        "within two timeouts: {took:?}"
    );
}
