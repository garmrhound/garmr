//! Two-zone strict at its edges (#49's review, LOW 12): the store going
//! down with far-zone holds open, under `allow` and under `block`, through
//! the gate; a team cap tighter than the org's; and a heartbeat that
//! lapsed with far-zone holds open.
//!
//! The gateway reaches Postgres only through a relay the tests unplug, as
//! `outage_pg` does. Each test drives the resync by hand, so its timing is
//! the test's.

use crate::common::relay::Relay;
use garmr::{
    policy::StoreUnavailable,
    store::{
        GateTiming, Health, LedgerSink, LedgerWriter, SpendResync, TwoZone, WriterTiming,
        ledger_with_timing,
    },
};
use sqlx::postgres::PgPoolOptions;
use std::net::SocketAddr;

use super::*;

/// Longer than `two_zone.rs`'s: the far zone admits only within three
/// intervals of a resync, and these tests fill a claim inside that.
const INTERVAL: Duration = Duration::from_millis(250);
/// The gate's reservation timeout, and its waits around a `COMMIT`, as
/// `outage_pg` sets them, so an unplugged store is seen in well under a
/// second.
const RESERVE_TIMEOUT: Duration = Duration::from_millis(250);
const GATE_TIMING: GateTiming = GateTiming {
    commit_wait: Duration::from_secs(1),
    resolve_wait: Duration::from_secs(1),
    idle_margin: Duration::from_millis(500),
};
const WRITER_TIMING: WriterTiming = WriterTiming {
    write_timeout: Duration::from_millis(500),
    probe_every: Duration::from_millis(100),
};
/// How long Postgres may take to be seen back and the buffer replayed.
const RECOVERY: Duration = Duration::from_secs(10);

/// One gateway with a far zone, reaching Postgres through `relay`, with
/// its ledger writer on the same outage state.
struct Rig {
    relay: Relay,
    gate: PgBudgetGate,
    resync: SpendResync,
    two_zone: Arc<TwoZone>,
    outage: Arc<Outage>,
    sink: LedgerSink,
    writer: LedgerWriter,
}

impl Rig {
    async fn start(pool: &PgPool) -> Self {
        let options = pool.connect_options();
        let target: SocketAddr = tokio::net::lookup_host((options.get_host(), options.get_port()))
            .await
            .expect("resolve postgres")
            .next()
            .expect("an address");
        let relay = Relay::start(target).await;
        let relayed = PgPoolOptions::new()
            .max_connections(4)
            .acquire_timeout(Duration::from_millis(300))
            .connect_with((*options).clone().host("127.0.0.1").port(relay.port()))
            .await
            .expect("connect through the relay");
        let store = PgStore::from_pool(relayed);
        let outage = fresh_outage();
        let cache = cache(pool).await;
        let two_zone = TwoZone::new(INTERVAL);
        let resync = SpendResync::new(&store, Arc::clone(&outage), INTERVAL)
            .with_two_zone(Arc::clone(&two_zone), Arc::clone(&cache))
            .expect("one reload hook");
        let gate = PgBudgetGate::with_timing(
            store.clone(),
            cache,
            10,
            RESERVE_TIMEOUT,
            Arc::clone(&outage),
            GATE_TIMING,
        )
        .with_two_zone(Arc::clone(&two_zone))
        .expect("one far zone");
        let (sink, writer) = ledger_with_timing(store, 1_024, Arc::clone(&outage), WRITER_TIMING);
        Self {
            relay,
            gate,
            resync,
            two_zone,
            outage,
            sink,
            writer,
        }
    }

    async fn admit(&self, who: &Identity) -> Result<(RequestId, Admission), AdmitError> {
        let id = RequestId::generate();
        let admission = admit_at(&self.gate, who, &id, UtcDateTime::now()).await?;
        Ok((id, admission))
    }

    async fn pass(&self) {
        assert!(self.resync.pass().await.expect("resync"), "resynced");
    }

    /// As `two_zone.rs`'s `open`: a first resync, one request through
    /// Postgres, two intervals, then the resync that opens and claims.
    async fn open(&self, who: &Identity) {
        self.pass().await;
        let (_, first) = self.admit(who).await.expect("admitted");
        assert!(!first.far_zone, "a new gateway waits");
        tokio::time::sleep(INTERVAL * 2).await;
        self.pass().await;
    }

    /// Admits from memory until the claim is full: the far-zone tickets,
    /// and the one that then took the Postgres path.
    async fn fill_far_zone(
        &self,
        who: &Identity,
    ) -> (Vec<(RequestId, Admission)>, (RequestId, Admission)) {
        let mut far = Vec::new();
        loop {
            let (id, admission) = self.admit(who).await.expect("admitted");
            if !admission.far_zone {
                return (far, (id, admission));
            }
            far.push((id, admission));
            assert!(far.len() < 100, "the claim never filled");
        }
    }

    async fn finish(self) {
        drop(self.sink);
        self.writer.finish(Duration::from_secs(5)).await;
    }
}

/// What one request of [`BODY`] holds: admitted once for an org of its own.
async fn one_hold(pool: &PgPool) -> i64 {
    let mut conn = conn(pool).await;
    let t = tenant(&mut conn, "probe", "sk-garmr-probe").await;
    budget(pool, t.org, 1_000_000_000).await;
    let who = identity(pool, "sk-garmr-probe").await;
    let admission = admit_at(
        &gate(pool).await,
        &who,
        &RequestId::generate(),
        UtcDateTime::now(),
    )
    .await
    .expect("admitted");
    admission.held.get()
}

/// Acme, strict, with a daily org cap of `cap` and `on_store_unavailable`.
async fn acme(pool: &PgPool, cap: i64, outage: StoreUnavailable) -> Arc<Identity> {
    let mut conn = conn(pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    budget(pool, t.org, cap).await;
    admin::set_policy(
        &mut conn,
        &ctx(),
        NewPolicy {
            org_id: t.org,
            team_id: None,
            on_store_unavailable: Some(outage),
            on_budget_exhausted: None,
            on_unknown_model: None,
            enforcement: None,
            effective_from: already_in_force(),
        },
    )
    .await
    .expect("policy");
    identity(pool, ALICE_KEY).await
}

#[sqlx::test]
async fn allow_during_an_outage_counts_the_far_zones_open_holds(pool: PgPool) {
    // Arrange: room for twenty holds. The far zone opens (one hold in
    // Postgres), fills its claim, and one more goes through Postgres; none
    // of them settles.
    let hold = one_hold(&pool).await;
    let cap = hold * 20;
    let who = acme(&pool, cap, StoreUnavailable::Allow).await;
    let rig = Rig::start(&pool).await;
    rig.open(&who).await;
    let (far, _near) = rig.fill_far_zone(&who).await;
    assert!(far.len() >= 2, "the claim held {} requests", far.len());

    // Act: Postgres goes away; requests are judged from memory until one
    // is refused.
    rig.relay.unplug();
    let mut during = 0_i64;
    let refused = loop {
        match rig.admit(&who).await {
            Ok((_, admission)) => {
                assert!(admission.during_outage, "admitted from memory");
                during += 1;
                assert!(during < 100, "never refused");
            }
            Err(error) => break error,
        }
    };

    // Assert: the open far-zone holds count, so every hold together stays
    // within the cap.
    assert!(
        matches!(refused, AdmitError::Exhausted { .. }),
        "refused for the cap: {refused:?}"
    );
    assert_eq!(rig.outage.health(), Health::Down);
    let open = 2 + i64::try_from(far.len()).expect("small") + during;
    assert!(
        open * hold <= cap,
        "{open} holds of {hold} open against a cap of {cap} ({} from memory in the far zone, \
         {during} during the outage)",
        far.len()
    );
    rig.finish().await;
}

/// Waits for the store to be up with the buffer replayed.
async fn back_up(outage: &Arc<Outage>) -> bool {
    fixtures::within(RECOVERY, || {
        let outage = Arc::clone(outage);
        async move { outage.health() == Health::Up }
    })
    .await
    .is_some()
}

#[sqlx::test]
async fn block_refuses_during_an_outage_and_far_zone_holds_settle_once_after_it(pool: PgPool) {
    // Arrange: far-zone tickets open when Postgres goes away.
    let hold = one_hold(&pool).await;
    let who = acme(&pool, hold * 20, StoreUnavailable::Block).await;
    let rig = Rig::start(&pool).await;
    rig.open(&who).await;
    let (far, _near) = rig.fill_far_zone(&who).await;
    assert!(far.len() >= 2, "the claim held {} requests", far.len());
    let counted_before = spent_on(&pool, &who, UtcDateTime::now())
        .await
        .expect("counter")
        .0;

    // Act: the store goes down; a new request comes, and the far-zone
    // requests finish and settle while it is down; then it comes back.
    rig.relay.unplug();
    let refused = rig.admit(&who).await;
    let mut finals = 0;
    for (id, admission) in &far {
        let used = usage(10, 20);
        finals += actual(admission, &used);
        rig.sink
            .record(completed(&who, id, admission.clone(), used));
    }
    tokio::time::sleep(INTERVAL * 3).await;
    let held_while_down = rig.two_zone.zone().stats();
    rig.relay.plug();
    assert!(back_up(&rig.outage).await, "replayed within {RECOVERY:?}");

    // Assert: refused under block; each far-zone settlement written once
    // after the outage, with its own reserve, the counter moved by the
    // finals, and the holds gone from memory only then.
    assert!(
        matches!(refused, Err(AdmitError::StoreUnavailable)),
        "{refused:?}"
    );
    assert_eq!(
        held_while_down.unsettled_requests,
        far.len(),
        "the holds stay in memory until written"
    );
    for (id, _) in &far {
        let (reserves, settles): (i64, i64) = sqlx::query_as(
            "SELECT count(*) FILTER (WHERE kind = 'reserve'),
                    count(*) FILTER (WHERE kind = 'settle')
             FROM ledger_entries WHERE request_id = $1",
        )
        .bind(id.as_str())
        .fetch_one(&pool)
        .await
        .expect("entries");
        assert_eq!((reserves, settles), (1, 1), "request {}", id.as_str());
    }
    let counted_after = spent_on(&pool, &who, UtcDateTime::now())
        .await
        .expect("counter")
        .0;
    assert_eq!(counted_after - counted_before, finals);
    assert_eq!(rig.two_zone.zone().stats().unsettled_requests, 0);
    rig.finish().await;
}

#[sqlx::test]
async fn a_team_cap_tighter_than_the_orgs_bounds_the_far_zone(pool: PgPool) {
    // Arrange: the org has $1,000 a day, Alice's team room for ten holds.
    let hold = one_hold(&pool).await;
    let team_cap = hold * 10;
    let who = acme(&pool, 1_000_000_000, StoreUnavailable::Block).await;
    team_budget(&pool, who.org_id, who.team_id, team_cap).await;
    let rig = Rig::start(&pool).await;
    // The team's budget is in the snapshot the gateway loads.
    let who = {
        let snapshot = PgStore::from_pool(pool.clone())
            .load_snapshot(&catalog())
            .await
            .expect("snapshot");
        let cache = Arc::new(ControlCache::new(snapshot));
        cache
            .snapshot()
            .lookup(&hash_key(ALICE_KEY), OffsetDateTime::now_utc())
            .expect("key")
    };
    rig.open(&who).await;

    // Act: requests until one is refused, none settling.
    let mut far = 0_i64;
    let mut near = 1_i64;
    let refused = loop {
        match rig.admit(&who).await {
            Ok((_, admission)) if admission.far_zone => far += 1,
            Ok(_) => near += 1,
            Err(error) => break error,
        }
        assert!(far + near < 100, "never refused");
    };

    // Assert: refused by the team's cap, with every hold, from memory or
    // Postgres, within it; and the team's budget is claimed beside the
    // org's.
    assert!(far >= 1, "some were admitted from memory");
    match refused {
        AdmitError::Exhausted { scope, .. } => assert_eq!(scope, BudgetScope::Team),
        other => panic!("refused for the team's cap: {other:?}"),
    }
    assert!(
        (far + near) * hold <= team_cap,
        "{far} far and {near} near holds of {hold} against {team_cap}"
    );
    let teams: i64 = sqlx::query_scalar("SELECT count(*) FROM budget_claims WHERE subject_id = $1")
        .bind(who.team_id)
        .fetch_one(&pool)
        .await
        .expect("claims");
    assert_eq!(teams, 1, "the team's budget is claimed");
    rig.finish().await;
}

#[sqlx::test]
async fn a_client_that_leaves_on_a_far_zone_ticket_settles_it_once(pool: PgPool) {
    // Arrange: the real router on a gateway whose far zone is open, against
    // a fake Anthropic that answers only after five seconds.
    let who = acme(&pool, 1_000_000_000, StoreUnavailable::Block).await;
    let store = PgStore::from_pool(pool.clone());
    let outage = fresh_outage();
    let cache = cache(&pool).await;
    let two_zone = TwoZone::new(INTERVAL);
    let resync = SpendResync::new(&store, Arc::clone(&outage), INTERVAL)
        .with_two_zone(Arc::clone(&two_zone), Arc::clone(&cache))
        .expect("one reload hook");
    let gate = Arc::new(
        PgBudgetGate::new(
            store.clone(),
            Arc::clone(&cache),
            10,
            Duration::from_secs(5),
            Arc::clone(&outage),
        )
        .with_two_zone(Arc::clone(&two_zone))
        .expect("one far zone"),
    );
    let (sink, writer) = ledger(store, 16, Arc::clone(&outage));
    assert!(resync.pass().await.expect("resync"));
    admit_at(&gate, &who, &RequestId::generate(), UtcDateTime::now())
        .await
        .expect("the opening request, through Postgres");
    tokio::time::sleep(INTERVAL * 2).await;
    assert!(resync.pass().await.expect("resync"));
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(serde_json::json!({
                    "type": "message",
                    "model": MODEL,
                    "usage": {"input_tokens": 40, "output_tokens": 12},
                })),
        )
        .mount(&upstream)
        .await;
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n[upstream]\nbase_url = \"{}\"\n",
        upstream.uri()
    );
    let config = Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".into()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .expect("config");
    let upstream_client = Upstream::new(config.upstream.as_ref().unwrap()).expect("upstream");
    let state = AppState::new(
        cache,
        upstream_client,
        Arc::clone(&gate) as Arc<dyn BudgetGate>,
    )
    .expect("state")
    .with_usage_sink(Arc::new(sink));
    let app = build_app(state);
    let request = Request::post("/v1/messages")
        .header("x-api-key", ALICE_KEY)
        .header("content-type", "application/json")
        .body(Body::from(BODY))
        .unwrap();

    // Act: the client leaves once the request has reached the provider.
    let client = tokio::spawn(app.clone().oneshot(request));
    let sent = fixtures::within(Duration::from_secs(5), || {
        let upstream = &upstream;
        async move {
            upstream
                .received_requests()
                .await
                .is_some_and(|requests| !requests.is_empty())
        }
    })
    .await;
    assert!(sent.is_some(), "the request reached the provider");
    let held_in_flight = two_zone.zone().stats().unsettled_requests;
    client.abort();
    assert!(client.await.is_err(), "the client left");
    drop(app);
    writer.finish(Duration::from_secs(5)).await;

    // Assert: admitted from memory; its reserve and one settle written
    // together, at no less than the estimate it held (the provider may
    // have generated unseen); the counter moved by that; memory let go.
    assert_eq!(held_in_flight, 1, "admitted from memory");
    let (id, held): (String, i64) = sqlx::query_as(
        "SELECT request_id, amount_micros FROM ledger_entries
         WHERE kind = 'reserve' AND 'far_zone' = ANY(flags)",
    )
    .fetch_one(&pool)
    .await
    .expect("one far-zone reserve");
    let settles: Vec<i64> = sqlx::query_scalar(
        "SELECT amount_micros FROM ledger_entries WHERE kind = 'settle' AND request_id = $1",
    )
    .bind(&id)
    .fetch_all(&pool)
    .await
    .expect("settles");
    assert_eq!(settles.len(), 1, "settled once");
    assert!(
        settles[0] >= held,
        "{} settled against {held} held",
        settles[0]
    );
    assert_eq!(two_zone.zone().stats().unsettled_requests, 0);
}

#[sqlx::test]
async fn a_lapsed_heartbeat_still_counts_its_own_open_far_zone_holds(pool: PgPool) {
    // Arrange: room for twenty holds. The far zone opens (one hold in
    // Postgres), fills its claim, and one more goes through Postgres; none
    // of them settles. Then this gateway's heartbeat lapses on Postgres's
    // clock (as after an outage that outlasted it), so its claim no longer
    // counts, and no resync runs to claim again.
    let hold = one_hold(&pool).await;
    let cap = hold * 20;
    let who = acme(&pool, cap, StoreUnavailable::Block).await;
    let rig = Rig::start(&pool).await;
    rig.open(&who).await;
    let (far, _near) = rig.fill_far_zone(&who).await;
    assert!(far.len() >= 2, "the claim held {} requests", far.len());
    sqlx::query(
        "UPDATE gateway_heartbeats
         SET started_at = now() - interval '2 hours', last_seen = now() - interval '1 hour'
         WHERE gateway_id = $1",
    )
    .bind(rig.resync.gateway_id())
    .execute(&pool)
    .await
    .expect("age the heartbeat");

    // Act: requests go through Postgres until one is refused.
    let mut more = 0_i64;
    let refused = loop {
        match rig.admit(&who).await {
            Ok((_, admission)) => {
                assert!(!admission.far_zone, "the claim was full");
                more += 1;
                assert!(more < 100, "never refused");
            }
            Err(error) => break error,
        }
    };

    // Assert: the claim no longer counts, but this gateway's own open
    // far-zone holds do, so every hold together stays within the cap.
    assert!(
        matches!(refused, AdmitError::Exhausted { .. }),
        "refused for the cap: {refused:?}"
    );
    let live: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM budget_claims c JOIN gateway_heartbeats h USING (gateway_id)
         WHERE h.last_seen >= now() - h.live_for_ms * interval '1 millisecond'",
    )
    .fetch_one(&pool)
    .await
    .expect("live claims");
    assert_eq!(live, 0, "the lapsed gateway's claim no longer counts");
    let open = 2 + i64::try_from(far.len()).expect("small") + more;
    assert!(
        open * hold <= cap,
        "{open} holds of {hold} open against a cap of {cap} ({} from memory in the far zone, \
         {more} through Postgres after the lapse)",
        far.len()
    );
    rig.finish().await;
}
