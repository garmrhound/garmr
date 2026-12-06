//! Two-zone strict, wired (milestone 5a slice 3, part 3b-ii): the gate
//! admits strict requests far from the cap from memory within this
//! gateway's budget claim, and the resync task keeps those claims, fencing
//! the far zone whenever its claims can't be trusted.
//!
//! Each test drives the resync by hand (`SpendResync::pass`), so its timing
//! is the test's. The interval is wide enough that a slow runner (CI's
//! instrumented coverage job) finishes a pass's upkeep, which must end two
//! intervals after the pass began, and admits while the pass is fresh
//! (three intervals): at 100 ms both failed there once.

use garmr::store::{SpendResync, TwoZone};
use sqlx::postgres::PgPoolOptions;

use super::*;

const INTERVAL: Duration = Duration::from_millis(400);

/// An interval no test outlasts: for a test that something must not happen
/// within two intervals, however slow the runner.
const NEVER: Duration = Duration::from_secs(600);

/// One gateway with a far zone, on `pool`.
struct Gateway {
    gate: PgBudgetGate,
    resync: SpendResync,
    two_zone: Arc<TwoZone>,
    cache: Arc<ControlCache>,
    who: Arc<Identity>,
    interval: Duration,
}

/// A strict org with a $1,000 daily cap, and one gateway with a far zone.
async fn gateway(pool: &PgPool) -> Gateway {
    gateway_on(pool, pool.clone()).await
}

/// As [`gateway`], with `own` as the gateway's pool (admission and
/// settlement), as a separate process would have.
async fn gateway_on(pool: &PgPool, own: PgPool) -> Gateway {
    acme(pool).await;
    gateway_every(pool, own, INTERVAL).await
}

/// The strict org with its $1,000 daily cap, and Alice's identity.
async fn acme(pool: &PgPool) -> Arc<Identity> {
    let mut conn = conn(pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    budget(pool, t.org, 1_000_000_000).await;
    identity(pool, ALICE_KEY).await
}

/// A gateway on the tenant [`acme`] wrote, resyncing every `interval`.
async fn gateway_every(pool: &PgPool, own: PgPool, interval: Duration) -> Gateway {
    let store = PgStore::from_pool(own);
    let outage = fresh_outage();
    let cache = cache(pool).await;
    let two_zone = TwoZone::new(interval);
    let resync = SpendResync::new(&store, Arc::clone(&outage), interval)
        .with_two_zone(Arc::clone(&two_zone), Arc::clone(&cache))
        .expect("one reload hook");
    let gate = PgBudgetGate::new(
        store,
        Arc::clone(&cache),
        10,
        Duration::from_secs(5),
        outage,
    )
    .with_two_zone(Arc::clone(&two_zone))
    .expect("one far zone");
    Gateway {
        gate,
        resync,
        two_zone,
        cache,
        who: identity(pool, ALICE_KEY).await,
        interval,
    }
}

impl Gateway {
    async fn admit(&self) -> Admission {
        admit_at(
            &self.gate,
            &self.who,
            &RequestId::generate(),
            UtcDateTime::now(),
        )
        .await
        .expect("admitted")
    }

    async fn pass(&self) {
        assert!(self.resync.pass().await.expect("resync"), "resynced");
    }

    /// Resyncs every interval until just before `at`, then waits for it:
    /// the far zone stays fresh, and no renewal runs after `at` before the
    /// next admission. The last pass starts between two intervals and one
    /// interval before `at`, so it ends before `at` (a pass after it would
    /// rightly claim again on the new cap) and the admission after `at`
    /// comes within the three intervals the far zone trusts a resync.
    async fn keep_fresh_until(&self, at: OffsetDateTime) {
        while OffsetDateTime::now_utc() + self.interval * 2 < at {
            self.pass().await;
            tokio::time::sleep(self.interval).await;
        }
        self.pass().await;
        assert!(
            OffsetDateTime::now_utc() < at,
            "the last pass ran past `at`: too slow a machine for this test"
        );
        let left = at - OffsetDateTime::now_utc();
        if left.is_positive() {
            tokio::time::sleep(left.unsigned_abs()).await;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    /// First resync, a request that asks for the far zone (and takes the
    /// Postgres path), two intervals, then the resync that opens the far
    /// zone and claims.
    async fn open(&self) {
        self.pass().await;
        assert!(!self.admit().await.far_zone, "a new gateway waits");
        tokio::time::sleep(self.interval * 2).await;
        self.pass().await;
    }
}

async fn claims(pool: &PgPool) -> i64 {
    count(pool, "SELECT count(*) FROM budget_claims").await
}

async fn reserves(pool: &PgPool) -> i64 {
    count(
        pool,
        "SELECT count(*) FROM ledger_entries WHERE kind = 'reserve'",
    )
    .await
}

#[sqlx::test]
async fn strict_admits_from_memory_within_its_claim_once_the_far_zone_opens(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    gw.open().await;
    let reserved_before = reserves(&pool).await;

    // Act
    let admission = gw.admit().await;

    // Assert
    assert!(admission.far_zone, "admitted from memory");
    assert_eq!(
        reserves(&pool).await,
        reserved_before,
        "nothing written to Postgres at admission"
    );
    assert!(claims(&pool).await >= 1, "the org's budget is claimed");
    assert_eq!(
        gw.two_zone.zone().held(garmr::store::BudgetKey {
            scope: garmr::budget::BudgetScope::Org,
            subject: gw.who.org_id,
            period: Period::Daily,
            start: UtcDateTime::now().date(),
        }),
        garmr::store::Held {
            micros: admission.held.get(),
            tokens: i64::try_from(admission.held_tokens).expect("tokens"),
        }
    );
}

#[sqlx::test]
async fn strict_admissions_are_counted_by_zone(pool: PgPool) {
    // Arrange: a new gateway's first request takes the Postgres path.
    let gw = gateway(&pool).await;

    // Act
    gw.open().await;
    let far = gw.admit().await;
    let stats = gw.two_zone.stats();

    // Assert: the two counters add up to every strict admission, so the
    // far zone's share can be worked out.
    assert!(far.far_zone);
    assert_eq!(stats.near_admitted_total, 1, "the first, through Postgres");
    assert_eq!(stats.admitted_total, 1, "the second, from memory");
}

#[sqlx::test]
async fn a_new_gateway_admits_nothing_from_memory_for_two_intervals(pool: PgPool) {
    // Arrange: an interval no runner outlasts, so the second pass is
    // sooner than two intervals after the first, however slow the runner.
    acme(&pool).await;
    let gw = gateway_every(&pool, pool.clone(), NEVER).await;
    gw.pass().await;
    gw.admit().await;

    // Act: the next resync comes sooner than two intervals after the first.
    gw.pass().await;
    let admission = gw.admit().await;

    // Assert
    assert!(!admission.far_zone);
    assert_eq!(claims(&pool).await, 0, "nothing claimed while fenced");
}

#[sqlx::test]
async fn a_stale_resync_sends_strict_back_to_postgres(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    gw.open().await;
    assert!(gw.admit().await.far_zone);

    // Act: no resync for longer than the far zone trusts its last one.
    tokio::time::sleep(INTERVAL * (garmr::store::STALE_AFTER + 1)).await;
    let admission = gw.admit().await;

    // Assert
    assert!(!admission.far_zone);
}

#[sqlx::test]
async fn a_failed_resync_fences_the_far_zone(pool: PgPool) {
    // Arrange: a second resync for the same far zone, against a database
    // that doesn't exist, so its pass fails.
    let gw = gateway(&pool).await;
    gw.open().await;
    assert!(gw.admit().await.far_zone);
    let nowhere = PgPoolOptions::new()
        .max_connections(1)
        .connect_lazy_with((*pool.connect_options()).clone().database("garmr_nowhere"));
    // A cache of its own: the gateway's already has its one reload hook.
    let broken = SpendResync::new(&PgStore::from_pool(nowhere), fresh_outage(), INTERVAL)
        .with_two_zone(Arc::clone(&gw.two_zone), cache(&pool).await)
        .expect("a fresh cache takes the hook");

    // Act
    assert!(broken.pass().await.is_err());
    let admission = gw.admit().await;

    // Assert
    assert!(!admission.far_zone, "fenced at once, though still fresh");
}

#[sqlx::test]
async fn a_reload_voids_every_claim_until_claimed_again(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    gw.open().await;
    assert!(gw.admit().await.far_zone);
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");

    // Act
    gw.cache.replace(snapshot);
    let after_reload = gw.admit().await;
    tokio::time::sleep(INTERVAL).await;
    gw.pass().await;
    let after_claim = gw.admit().await;

    // Assert
    assert!(!after_reload.far_zone, "no claim survives a reload");
    assert!(after_claim.far_zone, "claimed again under the new limits");
}

#[sqlx::test]
async fn an_idle_claim_is_released(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    gw.open().await;
    assert!(claims(&pool).await >= 1);

    // Act: no request for an interval.
    tokio::time::sleep(INTERVAL).await;
    gw.pass().await;

    // Assert
    assert_eq!(claims(&pool).await, 0);
}

#[sqlx::test]
async fn a_used_claim_is_renewed_while_its_hold_is_open(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    gw.open().await;
    let admission = gw.admit().await;
    assert!(admission.far_zone);
    let written: (OffsetDateTime,) = sqlx::query_as("SELECT max(written_at) FROM budget_claims")
        .fetch_one(&pool)
        .await
        .expect("claim");

    // Act
    tokio::time::sleep(INTERVAL).await;
    gw.pass().await;

    // Assert: renewed (a later write), not released: a hold is open.
    let renewed: (OffsetDateTime,) = sqlx::query_as("SELECT max(written_at) FROM budget_claims")
        .fetch_one(&pool)
        .await
        .expect("claim");
    assert!(renewed.0 > written.0);
    assert!(gw.admit().await.far_zone, "the renewed claim admits");
}

#[sqlx::test]
async fn an_alert_budget_takes_the_postgres_path(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    let mut conn = conn(&pool).await;
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: gw.who.org_id,
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: Some(garmr::policy::BudgetExhausted::Alert),
            on_unknown_model: None,
            enforcement: None,
            effective_from: already_in_force(),
        },
    )
    .await
    .expect("policy");
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    gw.cache.replace(snapshot);

    // Act
    gw.open().await;
    let admission = gw.admit().await;

    // Assert
    assert!(!admission.far_zone);
    assert_eq!(claims(&pool).await, 0, "nothing to claim for");
}

/// How far ahead the scheduled versions below take force: past the
/// gateway's opening and its first far-zone admission.
const SCHEDULED_IN: Duration = Duration::from_secs(2);

/// Reloads `gw`'s snapshot from Postgres (a version scheduled for later is
/// in it, not yet in force), then opens the far zone.
async fn reload_then_open(pool: &PgPool, gw: &Gateway) {
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    gw.cache.replace(snapshot);
    gw.open().await;
}

#[sqlx::test]
async fn a_scheduled_lower_cap_sends_its_budget_to_postgres_without_a_reload(pool: PgPool) {
    // Arrange: the $1,000 cap drops to $500 in two seconds; the snapshot
    // already holds that version, so no reload will come.
    let gw = gateway(&pool).await;
    let takes_force = OffsetDateTime::now_utc() + SCHEDULED_IN;
    let mut conn = conn(&pool).await;
    admin::create_budget(
        &mut conn,
        &ctx(),
        NewBudget {
            org_id: gw.who.org_id,
            target: BudgetTarget::Org,
            period: Period::Daily,
            limit: BudgetLimit::new(Some(Micros::new(500_000_000)), None).expect("limit"),
            effective_from: Some(takes_force),
        },
    )
    .await
    .expect("scheduled budget");
    reload_then_open(&pool, &gw).await;
    assert!(gw.admit().await.far_zone, "within the claim on $1,000");

    // Act
    gw.keep_fresh_until(takes_force).await;
    let admission = gw.admit().await;

    // Assert: the claim was sized on the old cap, so it no longer counts;
    // the next pass claims again on the new one.
    assert!(
        !admission.far_zone,
        "a claim sized on $1,000 admits nothing under $500"
    );
    gw.pass().await;
    assert!(gw.admit().await.far_zone, "claimed again on $500");
}

/// What this gateway's one claim holds, in micro-USD.
async fn claimed_micros(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT claim_micros FROM budget_claims")
        .fetch_one(pool)
        .await
        .expect("one claim")
}

#[sqlx::test]
async fn a_scheduled_lower_cap_rewrites_a_claim_with_holds_open_unasked(pool: PgPool) {
    // Arrange: #49's review, LOW 7 and its follow-up. A hold admitted from
    // memory stays open; the $1,000 cap drops to $500 on schedule, and no
    // request comes after it.
    let gw = gateway(&pool).await;
    let takes_force = OffsetDateTime::now_utc() + SCHEDULED_IN;
    let mut conn = conn(&pool).await;
    admin::create_budget(
        &mut conn,
        &ctx(),
        NewBudget {
            org_id: gw.who.org_id,
            target: BudgetTarget::Org,
            period: Period::Daily,
            limit: BudgetLimit::new(Some(Micros::new(500_000_000)), None).expect("limit"),
            effective_from: Some(takes_force),
        },
    )
    .await
    .expect("scheduled budget");
    reload_then_open(&pool, &gw).await;
    assert!(gw.admit().await.far_zone, "a hold left open");
    gw.keep_fresh_until(takes_force).await;
    let before = claimed_micros(&pool).await;

    // Act: a pass with no request since the cap changed.
    gw.pass().await;

    // Assert: the row is sized on $500 now, not left on $1,000 until a
    // request asks or the hold settles.
    let after = claimed_micros(&pool).await;
    // A claim takes a quarter of the headroom with one gateway live.
    assert!(before > 200_000_000, "sized on $1,000: {before}");
    assert!(after < 150_000_000, "sized on $500: {after}");
}

#[sqlx::test]
async fn a_scheduled_move_to_alert_sends_its_budget_to_postgres_without_a_reload(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    let takes_force = OffsetDateTime::now_utc() + SCHEDULED_IN;
    let mut conn = conn(&pool).await;
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: gw.who.org_id,
            team_id: None,
            on_store_unavailable: None,
            on_budget_exhausted: Some(garmr::policy::BudgetExhausted::Alert),
            on_unknown_model: None,
            enforcement: None,
            effective_from: Some(takes_force),
        },
    )
    .await
    .expect("scheduled policy");
    reload_then_open(&pool, &gw).await;
    assert!(gw.admit().await.far_zone, "blocking, within the claim");

    // Act
    gw.keep_fresh_until(takes_force).await;
    let admission = gw.admit().await;

    // Assert: only the Postgres path flags an alert budget.
    assert!(!admission.far_zone);
}

/// A heartbeat from a gateway from before budget claims: no window.
async fn gateway_without_window(pool: &PgPool) {
    sqlx::query("INSERT INTO gateway_heartbeats (gateway_id, live_for_ms) VALUES ($1, NULL)")
        .bind(Uuid::new_v4())
        .execute(pool)
        .await
        .expect("heartbeat");
}

#[sqlx::test]
async fn a_gateway_without_a_window_keeps_the_far_zone_closed(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    gateway_without_window(&pool).await;

    // Act
    gw.open().await;
    let admission = gw.admit().await;

    // Assert
    assert!(!admission.far_zone);
    assert_eq!(claims(&pool).await, 0);
}

#[sqlx::test]
async fn a_fenced_gateway_releases_its_idle_claims(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    gw.open().await;
    assert!(claims(&pool).await >= 1);
    gateway_without_window(&pool).await;

    // Act: the next pass fences.
    tokio::time::sleep(INTERVAL).await;
    gw.pass().await;

    // Assert: no room left claimed that this gateway can't use.
    assert!(!gw.admit().await.far_zone);
    assert_eq!(claims(&pool).await, 0);
}

#[sqlx::test]
async fn a_good_resync_after_a_gap_voids_claims_others_may_have_deleted(pool: PgPool) {
    // Arrange: a far-zone hold left open, its claim renewed since.
    let gw = gateway(&pool).await;
    gw.open().await;
    assert!(gw.admit().await.far_zone);
    tokio::time::sleep(INTERVAL).await;
    gw.pass().await;

    // Act: no resync for longer than the far zone trusts its claims; in the
    // gap another gateway deleted them as dead.
    tokio::time::sleep(INTERVAL * (garmr::store::STALE_AFTER + 1)).await;
    sqlx::query("DELETE FROM budget_claims")
        .execute(&pool)
        .await
        .expect("delete");
    gw.pass().await;
    let admission = gw.admit().await;

    // Assert
    assert!(
        !admission.far_zone,
        "a claim Postgres no longer has admits nothing"
    );
}

#[sqlx::test]
async fn a_heartbeat_postgres_saw_lapse_fences_a_gateway_that_feels_fresh(pool: PgPool) {
    // Arrange: a far-zone hold left open, its claim renewed since.
    let gw = gateway(&pool).await;
    gw.open().await;
    assert!(gw.admit().await.far_zone);
    tokio::time::sleep(INTERVAL).await;
    gw.pass().await;

    // Act: on Postgres's clock the heartbeat is past its window (a paused
    // VM, or the database's clock stepping forward), while this gateway's
    // monotonic clock says its last resync was moments ago; another gateway
    // has deleted its claims as dead and used that room.
    sqlx::query("UPDATE gateway_heartbeats SET started_at = now() - interval '2 hours', last_seen = now() - interval '1 hour'",
    )
        .execute(&pool)
        .await
        .expect("age the heartbeat");
    sqlx::query("DELETE FROM budget_claims")
        .execute(&pool)
        .await
        .expect("delete");
    gw.pass().await;
    let admission = gw.admit().await;

    // Assert
    assert!(
        !admission.far_zone,
        "an allowance whose claim Postgres saw lapse admits nothing"
    );
}

#[sqlx::test]
async fn far_zone_headers_count_this_gateways_unsettled_holds(pool: PgPool) {
    // Arrange: a team cap beside the org's (the headers show team budgets),
    // loaded before the far zone opens. Opening takes one request through
    // Postgres; then two are admitted from memory and neither settles.
    const TEAM_CAP: i64 = 1_000_000_000;
    let gw = gateway(&pool).await;
    team_budget(&pool, gw.who.org_id, gw.who.team_id, TEAM_CAP).await;
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    gw.cache.replace(snapshot);
    let in_postgres = admit_at(
        &gw.gate,
        &gw.who,
        &RequestId::generate(),
        UtcDateTime::now(),
    )
    .await
    .expect("admitted");
    gw.open().await;
    let first = gw.admit().await;

    // Act
    let second = gw.admit().await;

    // Assert: the cap less every hold this gateway knows of, the first
    // far-zone request's included though Postgres hasn't seen it yet.
    assert!(first.far_zone && second.far_zone, "both from memory");
    let opening = spent_on(&pool, &gw.who, UtcDateTime::now())
        .await
        .map_or(0, |(micros, _)| micros);
    assert!(
        opening >= in_postgres.held.get(),
        "Postgres holds the first"
    );
    assert_eq!(
        headers_left(&second),
        TEAM_CAP - opening - first.held.get() - second.held.get()
    );
}

#[sqlx::test]
async fn a_renewal_never_waits_for_the_gateways_own_pool(pool: PgPool) {
    // Arrange: a gateway whose own pool a burst of admissions has used up.
    // Its claims must not queue there: while the renewal waits, the
    // resync's next heartbeat waits too, and a gateway whose heartbeat
    // lapsed drops the claim covering its open far-zone holds (seen as
    // the three-gateway burst passing the cap).
    let own = PgPoolOptions::new()
        .max_connections(2)
        .acquire_timeout(Duration::from_secs(5))
        .connect_with((*pool.connect_options()).clone())
        .await
        .expect("gateway pool");
    let gw = gateway_on(&pool, own.clone()).await;
    gw.open().await;
    assert!(gw.admit().await.far_zone, "used since its claim");
    let written: OffsetDateTime = sqlx::query_scalar("SELECT max(written_at) FROM budget_claims")
        .fetch_one(&pool)
        .await
        .expect("written_at");
    let _busy = (
        own.acquire().await.expect("first"),
        own.acquire().await.expect("second"),
    );
    tokio::time::sleep(INTERVAL).await;

    // Act
    let started = std::time::Instant::now();
    gw.pass().await;
    let took = started.elapsed();

    // Assert
    let renewed: OffsetDateTime = sqlx::query_scalar("SELECT max(written_at) FROM budget_claims")
        .fetch_one(&pool)
        .await
        .expect("written_at");
    assert!(renewed > written, "the used claim was renewed");
    assert!(took < INTERVAL * 5, "the pass took {took:?}");
}

/// Daily, weekly and monthly dollar caps on the org (beside the daily one
/// [`gateway`] sets) and on its team: six budgets for one request.
async fn six_budgets(pool: &PgPool, who: &Identity) {
    let mut conn = conn(pool).await;
    let targets = [BudgetTarget::Org, BudgetTarget::Team(who.team_id)];
    for target in targets {
        for period in [Period::Daily, Period::Weekly, Period::Monthly] {
            if matches!(target, BudgetTarget::Org) && period == Period::Daily {
                continue;
            }
            let new = NewBudget {
                org_id: who.org_id,
                target,
                period,
                limit: BudgetLimit::new(Some(Micros::new(1_000_000_000)), None).expect("limit"),
                effective_from: already_in_force(),
            };
            admin::create_budget(&mut conn, &ctx(), new)
                .await
                .expect("budget");
        }
    }
}

#[sqlx::test]
async fn a_pass_stops_claiming_in_time_for_the_next_heartbeat(pool: PgPool) {
    // Arrange: one request on six budgets, all used since their claims, and
    // another session holding all six counters, so each renewal waits its
    // whole lock timeout (one interval) and fails. Claimed one after
    // another, they would outlast the heartbeat's window (five intervals)
    // and the gateway, no longer live to the others, would lose the claims
    // covering its open far-zone holds.
    // The file's interval: the bounds below are in intervals, so a wider one
    // keeps them while leaving more room for a slow runner's fixed costs
    // (at 200 ms the heartbeat once took 804 ms against an 800 ms bound).
    let interval = INTERVAL;
    let who = acme(&pool).await;
    six_budgets(&pool, &who).await;
    let gw = gateway_every(&pool, pool.clone(), interval).await;
    gw.open().await;
    assert!(gw.admit().await.far_zone, "used since its claims");
    assert_eq!(claims(&pool).await, 6, "six budgets claimed");
    let mut holder = pool.begin().await.expect("holder");
    sqlx::query("SELECT 1 FROM spend_counters FOR UPDATE")
        .execute(&mut *holder)
        .await
        .expect("lock the counters");
    tokio::time::sleep(interval).await;

    // Act: this pass, then the next at once, as after a missed tick.
    let started = std::time::Instant::now();
    let first = heartbeat(&pool, &gw).await;
    gw.pass().await;
    let took = started.elapsed();
    gw.pass().await;
    let next = heartbeat(&pool, &gw).await;
    holder.rollback().await.expect("rollback");

    // Assert: the upkeep stops two intervals after the resync began, and
    // the next heartbeat, though it waits for a cut claim's statement to
    // end, comes inside the window (five intervals), with one to spare.
    assert!(took < interval * 3, "the pass took {took:?}");
    let gap = next - first;
    assert!(
        gap < TimeDuration::try_from(interval * 4).expect("small"),
        "the heartbeat went {gap} without a write"
    );
}

/// This gateway's heartbeat, as last written (Postgres's clock).
async fn heartbeat(pool: &PgPool, gw: &Gateway) -> OffsetDateTime {
    sqlx::query_scalar("SELECT last_seen FROM gateway_heartbeats WHERE gateway_id = $1")
        .bind(gw.resync.gateway_id())
        .fetch_one(pool)
        .await
        .expect("heartbeat")
}

/// The far-zone headers test's setup: a team cap beside the org's, one
/// request through Postgres, the far zone opened, and one request admitted
/// from memory that hasn't settled. Returns the team cap less what
/// Postgres holds, and that unsettled far-zone request.
async fn one_unsettled_far_zone_hold(pool: &PgPool, gw: &Gateway) -> (i64, Admission) {
    const TEAM_CAP: i64 = 1_000_000_000;
    team_budget(pool, gw.who.org_id, gw.who.team_id, TEAM_CAP).await;
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    gw.cache.replace(snapshot);
    admit_at(
        &gw.gate,
        &gw.who,
        &RequestId::generate(),
        UtcDateTime::now(),
    )
    .await
    .expect("admitted");
    gw.open().await;
    let far = gw.admit().await;
    assert!(far.far_zone, "from memory");
    let in_postgres = spent_on(pool, &gw.who, UtcDateTime::now())
        .await
        .map_or(0, |(micros, _)| micros);
    (TEAM_CAP - in_postgres, far)
}

#[sqlx::test]
async fn a_preview_counts_this_gateways_unsettled_far_zone_holds(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    let (left_in_postgres, far) = one_unsettled_far_zone_hold(&pool, &gw).await;
    let facts = AdmitFacts::from(RequestFacts::parse(BODY.as_bytes()).expect("facts"));

    // Act
    let previewed = gw
        .gate
        .preview(
            AdmitRequest {
                forwarded: false,
                alternates: &[],
                request_id: &RequestId::generate(),
                identity: &gw.who,
                provider: garmr::provider::ANTHROPIC,
                facts: &facts,
                body_len: BODY.len(),
                started_at: UtcDateTime::now(),
            },
            &tokio::sync::Semaphore::new(1),
        )
        .await
        .expect("previewed");

    // Assert: what the next far-zone admission's headers would show.
    assert_eq!(previewed.refused, None);
    assert_eq!(
        headers_left(&previewed.admission),
        left_in_postgres - far.held.get() - previewed.admission.held.get()
    );
}

#[sqlx::test]
async fn the_budget_read_from_memory_counts_this_gateways_unsettled_far_zone_holds(pool: PgPool) {
    // Arrange
    let gw = gateway(&pool).await;
    let (left_in_postgres, far) = one_unsettled_far_zone_hold(&pool, &gw).await;

    // Act
    let read = gw
        .gate
        .remaining_in_memory(&gw.who, UtcDateTime::now())
        .expect("from memory: the resync is fresh")
        .expect("read");

    // Assert
    let left = read
        .view
        .tightest_usd()
        .expect("a dollar budget is shown")
        .remaining
        .get();
    assert_eq!(left, left_in_postgres - far.held.get());
}

/// One gateway's far zone and outage state, with a second gate on the same
/// outage that fails its next connection: the way a test takes the store
/// down without losing the far zone's open holds.
struct Outaged {
    gw: Gateway,
    breaker: PgBudgetGate,
    outage: Arc<Outage>,
}

/// A strict org whose daily cap is `estimates` of this file's request, and
/// [`Outaged`] on it. The estimate is learned from one request admitted
/// yesterday, before any budget, so today's counters start at zero.
async fn outaged(pool: &PgPool, estimates: i64) -> (Outaged, i64) {
    let mut conn = conn(pool).await;
    let org = tenant(&mut conn, "acme", ALICE_KEY).await.org;
    let probe = gate(pool).await;
    let who = identity(pool, ALICE_KEY).await;
    let yesterday = UtcDateTime::now() - TimeDuration::days(1);
    let estimate = admit_at(&probe, &who, &RequestId::generate(), yesterday)
        .await
        .expect("the probe is admitted")
        .held
        .get();
    budget(pool, org, estimates * estimate).await;
    let store = PgStore::from_pool(pool.clone());
    let outage = fresh_outage();
    let cache = cache(pool).await;
    let two_zone = TwoZone::new(INTERVAL);
    let resync = SpendResync::new(&store, Arc::clone(&outage), INTERVAL)
        .with_two_zone(Arc::clone(&two_zone), Arc::clone(&cache))
        .expect("one reload hook");
    let gate = PgBudgetGate::new(
        store.clone(),
        Arc::clone(&cache),
        10,
        Duration::from_secs(5),
        Arc::clone(&outage),
    )
    .with_two_zone(Arc::clone(&two_zone))
    .expect("one far zone");
    let breaker = PgBudgetGate::new(
        store,
        Arc::clone(&cache),
        10,
        Duration::from_secs(5),
        Arc::clone(&outage),
    )
    .with_failpoints(garmr::store::Failpoints::once(&[
        garmr::store::Failpoint::AdmitConnect,
    ]));
    let gw = Gateway {
        gate,
        resync,
        two_zone,
        cache,
        who,
        interval: INTERVAL,
    };
    (
        Outaged {
            gw,
            breaker,
            outage,
        },
        estimate,
    )
}

/// Opens the far zone (its first request takes the Postgres path), then
/// admits from memory until the claim is full, keeping every hold open.
/// Returns what every admission counts, Postgres reservations included,
/// and what the far zone alone holds.
async fn fill_the_claim(gw: &Gateway) -> (i64, i64) {
    gw.pass().await;
    let first = gw.admit().await;
    assert!(!first.far_zone, "a new gateway waits");
    tokio::time::sleep(gw.interval * 2).await;
    gw.pass().await;
    let mut far = 0;
    loop {
        let admission = gw.admit().await;
        if !admission.far_zone {
            // The claim is full: a reservation, counted in Postgres.
            return (first.held.get() + far + admission.held.get(), far);
        }
        far += admission.held.get();
    }
}

#[sqlx::test]
async fn an_outage_counts_this_gateways_open_far_zone_holds(pool: PgPool) {
    // Arrange: far-zone holds open up to the claim, then the store goes
    // down (default policy: allow, so admission continues from memory).
    // The cap is daily: a run across UTC midnight would not hold.
    let (Outaged { gw, breaker, .. }, estimate) = outaged(&pool, 12).await;
    let cap = 12 * estimate;
    let (counted_before, far) = fill_the_claim(&gw).await;
    assert!(
        far >= 2 * estimate,
        "the far zone holds at least two estimates, so the test can fail"
    );
    let marked_down = admit_at(
        &breaker,
        &gw.who,
        &RequestId::generate(),
        UtcDateTime::now(),
    )
    .await
    .expect("admitted from memory");
    assert!(marked_down.during_outage, "the store is down");
    let mut counted = counted_before + marked_down.held.get();

    // Act: admit from memory until refused.
    loop {
        match admit_at(
            &gw.gate,
            &gw.who,
            &RequestId::generate(),
            UtcDateTime::now(),
        )
        .await
        {
            Ok(admission) => {
                assert!(admission.during_outage);
                counted += admission.held.get();
            }
            Err(AdmitError::Exhausted { .. }) => break,
            Err(other) => panic!("refused for another reason: {other:?}"),
        }
        assert!(counted <= 3 * cap, "never refused");
    }

    // Assert: the open far-zone holds, the reservation and every outage
    // hold together stay within the cap.
    assert!(
        counted <= cap,
        "counted {counted} µ$ on a {cap} µ$ cap ({} estimates on 12)",
        counted / estimate
    );
}

#[sqlx::test]
async fn a_reservation_judged_by_memory_counts_this_gateways_open_far_zone_holds(pool: PgPool) {
    // Arrange: far-zone holds open up to the claim; then the claim is gone
    // (deleted as a lapsed gateway's would be) and the store is recovering,
    // so reservations are judged by memory, which lacks those holds.
    let (Outaged { gw, outage, .. }, estimate) = outaged(&pool, 12).await;
    let cap = 12 * estimate;
    let (mut counted, far) = fill_the_claim(&gw).await;
    assert!(
        far >= 2 * estimate,
        "the far zone holds at least two estimates"
    );
    sqlx::query("DELETE FROM budget_claims")
        .execute(&pool)
        .await
        .expect("claims gone");
    outage.recovering_for_test();

    // Act: reserve until refused.
    loop {
        match admit_at(
            &gw.gate,
            &gw.who,
            &RequestId::generate(),
            UtcDateTime::now(),
        )
        .await
        {
            Ok(admission) => {
                assert!(!admission.far_zone && !admission.during_outage);
                counted += admission.held.get();
            }
            Err(AdmitError::Exhausted { .. }) => break,
            Err(other) => panic!("refused for another reason: {other:?}"),
        }
        assert!(counted <= 3 * cap, "never refused");
    }

    // Assert
    assert!(
        counted <= cap,
        "counted {counted} µ$ on a {cap} µ$ cap ({} estimates on 12)",
        counted / estimate
    );
}

/// The org turned loose with its cap set to `micros`, and the gateway's
/// snapshot reloaded (which voids its claims; its open holds stay).
async fn loose_with_cap(pool: &PgPool, gw: &Gateway, micros: i64) {
    loose(pool, gw.who.org_id).await;
    let mut conn = conn(pool).await;
    let limit = BudgetLimit::new(Some(Micros::new(micros)), None).expect("limit");
    admin::create_budget(
        &mut conn,
        &ctx(),
        NewBudget {
            org_id: gw.who.org_id,
            target: BudgetTarget::Org,
            period: Period::Daily,
            limit,
            effective_from: Some(OffsetDateTime::now_utc() - TimeDuration::minutes(30)),
        },
    )
    .await
    .expect("the lower cap");
    let snapshot = PgStore::from_pool(pool.clone())
        .load_snapshot(&catalog())
        .await
        .expect("snapshot");
    gw.cache.replace(snapshot);
}

#[sqlx::test]
async fn loose_admission_counts_this_gateways_open_far_zone_holds(pool: PgPool) {
    // Arrange: far-zone holds open, then the org turns loose with a cap
    // that Postgres's spend plus those holds exactly uses up.
    let (Outaged { gw, .. }, _) = outaged(&pool, 12).await;
    let (counted, _far) = fill_the_claim(&gw).await;
    loose_with_cap(&pool, &gw, counted).await;

    // Act: judged by the resync's copy (fresh), then by a Postgres read
    // once the copy is stale.
    gw.pass().await;
    let from_the_copy = admit_at(
        &gw.gate,
        &gw.who,
        &RequestId::generate(),
        UtcDateTime::now(),
    )
    .await;
    tokio::time::sleep(INTERVAL * (garmr::store::STALE_AFTER + 1)).await;
    let from_postgres = admit_at(
        &gw.gate,
        &gw.who,
        &RequestId::generate(),
        UtcDateTime::now(),
    )
    .await;

    // Assert: the budget is used up either way.
    assert!(
        matches!(from_the_copy, Err(AdmitError::Exhausted { .. })),
        "from the copy: {from_the_copy:?}"
    );
    assert!(
        matches!(from_postgres, Err(AdmitError::Exhausted { .. })),
        "from Postgres: {from_postgres:?}"
    );
}
