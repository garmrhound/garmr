//! `store::Refresher`: change notices, missed notices, reconnects, outages.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use garmr::{
    admin,
    control::ControlCache,
    store::{PgStore, RefreshTiming, Refresher},
};
use sqlx::{PgPool, postgres::PgPoolOptions};

use crate::control::{
    fixtures::{ALICE_KEY, accepts, catalog, conn, ctx, listener_pid, tenant, within},
    relay::Relay,
};

/// Long enough that only a change notice or a reconnect can explain a reload.
const NO_TIMER: Duration = Duration::from_secs(3600);
/// The first wait before retrying a failed reload or reconnecting: a tenth
/// of production's (1 s).
const QUICK_RETRY: Duration = Duration::from_millis(100);

/// A cache loaded from `store`, kept current by a refresher reloading
/// every `interval` and retrying after [`QUICK_RETRY`].
async fn started(store: PgStore, interval: Duration) -> (Arc<ControlCache>, Refresher) {
    let timing = RefreshTiming {
        interval,
        retry_first_wait: QUICK_RETRY,
        listener_idle: NO_TIMER,
    };
    started_with(store, timing).await
}

/// As [`started`], with every timing given.
async fn started_with(store: PgStore, timing: RefreshTiming) -> (Arc<ControlCache>, Refresher) {
    let snapshot = store.load_snapshot(&catalog()).await.expect("initial load");
    let cache = Arc::new(ControlCache::new(snapshot));
    let refresher = Refresher::spawn_with_timing(store, Arc::clone(&cache), catalog(), timing);
    (cache, refresher)
}

#[sqlx::test]
async fn a_revoked_key_is_rejected_within_a_second(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let alice = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cache, _refresher) = started(PgStore::from_pool(pool.clone()), NO_TIMER).await;
    listener_pid(&pool).await;
    assert!(accepts(&cache, ALICE_KEY).await);

    // Act
    admin::revoke_key(&mut conn, &ctx(), alice.key)
        .await
        .expect("revoke");

    // Assert
    let took = within(Duration::from_secs(1), || async {
        !accepts(&cache, ALICE_KEY).await
    })
    .await;
    assert!(took.is_some(), "still accepted a second after revocation");
}

#[sqlx::test]
async fn a_new_key_works_without_a_restart(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let (cache, _refresher) = started(PgStore::from_pool(pool.clone()), NO_TIMER).await;
    listener_pid(&pool).await;

    // Act
    tenant(&mut conn, "acme", ALICE_KEY).await;

    // Assert
    let took = within(Duration::from_secs(5), || accepts(&cache, ALICE_KEY)).await;
    assert!(took.is_some(), "the new key is never accepted");
}

#[sqlx::test]
async fn a_missed_notice_is_caught_by_the_timer(pool: PgPool) {
    // Arrange: keys changes send no notice.
    let mut conn = conn(&pool).await;
    let alice = tenant(&mut conn, "acme", ALICE_KEY).await;
    sqlx::query("ALTER TABLE keys DISABLE TRIGGER keys_notify")
        .execute(&mut *conn)
        .await
        .expect("disable notices");
    // The timer first fires well after the check below (about 1.3 s in).
    let (cache, _refresher) =
        started(PgStore::from_pool(pool.clone()), Duration::from_secs(4)).await;
    listener_pid(&pool).await;
    // Let the reloads that follow starting and subscribing finish, so they
    // can't see the revocation below.
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Act
    admin::revoke_key(&mut conn, &ctx(), alice.key)
        .await
        .expect("revoke");

    // Assert: not seen straight away (no notice), then seen by the timer.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        accepts(&cache, ALICE_KEY).await,
        "no notice, so no reload yet"
    );
    let took = within(Duration::from_secs(5), || async {
        !accepts(&cache, ALICE_KEY).await
    })
    .await;
    assert!(took.is_some(), "the timer never reloaded");
}

#[sqlx::test]
async fn the_refresher_reconnects_and_reloads_after_losing_its_connection(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let alice = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cache, _refresher) = started(PgStore::from_pool(pool.clone()), NO_TIMER).await;
    let pid = listener_pid(&pool).await;

    // Act: kill the listening connection, then change a key at once. The
    // change arrives either as a notice (if the listener is already back)
    // or through the reload that follows reconnecting; both must work.
    sqlx::query("SELECT pg_terminate_backend($1)")
        .bind(pid)
        .execute(&mut *conn)
        .await
        .expect("terminate listener");
    admin::revoke_key(&mut conn, &ctx(), alice.key)
        .await
        .expect("revoke");

    // Assert
    let took = within(Duration::from_secs(5), || async {
        !accepts(&cache, ALICE_KEY).await
    })
    .await;
    assert!(took.is_some(), "the change was never picked up");
    let new_pid = listener_pid(&pool).await;
    assert_ne!(new_pid, pid, "a new listening connection");
}

#[sqlx::test]
async fn keys_keep_working_while_the_database_is_down(pool: PgPool) {
    // Arrange: the refresher reaches Postgres only through a relay.
    let mut conn = conn(&pool).await;
    let alice = tenant(&mut conn, "acme", ALICE_KEY).await;
    let options = pool.connect_options();
    let target: SocketAddr = tokio::net::lookup_host((options.get_host(), options.get_port()))
        .await
        .expect("resolve postgres")
        .next()
        .expect("an address");
    let relay = Relay::start(target).await;
    let relayed = PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(Duration::from_millis(500))
        .connect_with((*options).clone().host("127.0.0.1").port(relay.port()))
        .await
        .expect("connect through the relay");
    let (cache, _refresher) =
        started(PgStore::from_pool(relayed), Duration::from_millis(300)).await;
    listener_pid(&pool).await;

    // Act: the database becomes unreachable, and a key is revoked meanwhile;
    // the timer and the retries try to reload, and fail, for over three
    // intervals.
    relay.unplug();
    admin::revoke_key(&mut conn, &ctx(), alice.key)
        .await
        .expect("revoke");
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Assert: the last snapshot keeps serving; once the database is back,
    // the revocation lands.
    assert!(
        accepts(&cache, ALICE_KEY).await,
        "the last snapshot keeps serving"
    );
    relay.plug();
    let took = within(Duration::from_secs(10), || async {
        !accepts(&cache, ALICE_KEY).await
    })
    .await;
    assert!(took.is_some(), "the revocation never landed after recovery");
}

#[sqlx::test]
async fn a_failed_reload_is_retried_without_waiting_for_the_timer(pool: PgPool) {
    // Arrange
    let mut conn = conn(&pool).await;
    let alice = tenant(&mut conn, "acme", ALICE_KEY).await;
    let (cache, _refresher) = started(PgStore::from_pool(pool.clone()), NO_TIMER).await;
    listener_pid(&pool).await;
    tokio::time::sleep(Duration::from_secs(1)).await;

    // Act: the reload that the revocation's notice triggers fails (a table
    // it reads is missing), then the table comes back without a notice.
    sqlx::query("ALTER TABLE teams RENAME TO teams_away")
        .execute(&mut *conn)
        .await
        .expect("hide teams");
    admin::revoke_key(&mut conn, &ctx(), alice.key)
        .await
        .expect("revoke");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let during = accepts(&cache, ALICE_KEY).await;
    sqlx::query("ALTER TABLE teams_away RENAME TO teams")
        .execute(&mut *conn)
        .await
        .expect("restore teams");

    // Assert
    assert!(during, "the failed reload kept the last snapshot");
    let took = within(Duration::from_secs(5), || async {
        !accepts(&cache, ALICE_KEY).await
    })
    .await;
    assert!(took.is_some(), "the failed reload was never retried");
}

/// The LISTEN session's backend, once it is a different one from `old`.
async fn new_listener_pid(pool: &PgPool, old: i32, wait: Duration) -> Option<i32> {
    let find = || async {
        sqlx::query_scalar::<_, i32>(
            "SELECT pid FROM pg_stat_activity
             WHERE datname = current_database() AND state = 'idle'
               AND query LIKE 'LISTEN %' AND pid <> $1
             ORDER BY backend_start DESC LIMIT 1",
        )
        .bind(old)
        .fetch_optional(pool)
        .await
        .expect("pg_stat_activity")
    };
    within(wait, || async { find().await.is_some() }).await?;
    find().await
}

#[sqlx::test]
async fn an_idle_listener_reconnects_reloads_and_still_hears_notices(pool: PgPool) {
    // Arrange: no reload timer, and a listener that reconnects after 2 s
    // without a notice (production: 5 min).
    let idle = Duration::from_secs(2);
    let mut conn = conn(&pool).await;
    let alice = tenant(&mut conn, "acme", ALICE_KEY).await;
    let timing = RefreshTiming {
        interval: NO_TIMER,
        retry_first_wait: QUICK_RETRY,
        listener_idle: idle,
    };
    let (cache, _refresher) = started_with(PgStore::from_pool(pool.clone()), timing).await;
    let first = listener_pid(&pool).await;
    // Let the reloads that follow starting and subscribing finish.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let before = cache.snapshot();

    // Act: send nothing, and wait for the idle reconnect.
    let second = new_listener_pid(&pool, first, idle * 3).await;

    // Assert: a new LISTEN session, the old one gone, and a reload with no
    // notice and no timer (the reconnect asks for one).
    let second = second.expect("the idle listener never reconnected");
    let old_alive = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
    )
    .bind(first)
    .fetch_one(&pool)
    .await
    .expect("pg_stat_activity");
    assert!(!old_alive, "the idle session was left open");
    let reloaded = within(Duration::from_secs(1), || async {
        !Arc::ptr_eq(&before, &cache.snapshot())
    })
    .await;
    assert!(reloaded.is_some(), "the reconnect didn't reload");
    assert!(cache.snapshot().age() < idle);

    // Act: a change notice to the new session, well before its own idle
    // reconnect.
    admin::revoke_key(&mut conn, &ctx(), alice.key)
        .await
        .expect("revoke");

    // Assert: heard within half a second, so by the notice, not a reconnect.
    let took = within(Duration::from_millis(500), || async {
        !accepts(&cache, ALICE_KEY).await
    })
    .await;
    assert!(took.is_some(), "the reconnected listener missed the notice");
    assert_eq!(listener_pid(&pool).await, second, "no reconnect in between");
}
