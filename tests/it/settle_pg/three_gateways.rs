//! Two-zone strict's acceptance (milestone 5a slice 3, part 3c-i; the 5a
//! plan's slice 3 "Acceptance"): three gateways on one Postgres, each with
//! its far zone and its own resync task, settlement writer and control
//! cache, as three `garmr serve` processes would have, and one org with a
//! $1.00 hard cap.
//!
//! The bound under test (ADR 0007 Decision 3): counted spend never passes
//! the cap by more than the usage above each request's estimate. Each test
//! settles every request it admitted and lets the writers flush before it
//! reads the org's counter, which must equal the cost of every settlement
//! as the test computes it. The slack is zero except in the steady-traffic
//! test, where it is bounded from the catalog's rate, not from what the
//! gate held.
//!
//! The resync tasks run on a 100 ms interval in real time, so these tests
//! take a few seconds each.

use std::{
    collections::HashSet,
    sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering},
};

use garmr::store::{LedgerSink, LedgerWriter, ResyncHandle, SpendResync, TwoZone};
use sqlx::postgres::PgPoolOptions;
use time::Date;

use super::*;

const INTERVAL: Duration = Duration::from_millis(100);

/// The org's daily hard cap: $1.00, as in the audit's burst.
const CAP: i64 = 1_000_000;

/// `max_tokens` of an ordinary request: about a cent held at
/// `claude-haiku-5-5`'s output rate, so a hundred or so fill the cap.
const ORDINARY: u64 = 20_000;

/// `max_tokens` at the model's maximum output: the largest estimate the
/// price book allows for this body.
const LARGEST: u64 = 128_000;

/// How long a burst's request stays open before it settles: long enough
/// that far-zone holds are still open while the near zone fills the cap,
/// which is when a near zone that ignored claims would pass it.
const HELD_FOR: Duration = Duration::from_millis(200);

/// How long a steady-traffic request stays open.
const PACE: Duration = Duration::from_millis(80);

/// Each steady-traffic worker's pause between requests: with [`PACE`],
/// under one resync interval, so its gateway's claim is never idle long
/// enough to be released.
const GAP: Duration = Duration::from_millis(10);

/// Concurrent senders per gateway in the steady-traffic test.
const WORKERS: usize = 8;

/// The steady-traffic test's cap: $5.00, so eight workers per gateway
/// take over ten resync intervals to use it.
const STEADY_CAP: i64 = 5_000_000;

/// What the test settled, computed by the test from each request's usage
/// and the catalog, shared by the three gateways.
#[derive(Debug, Default)]
struct Tally {
    /// Micro-USD every settlement costs, summed: what Postgres must count.
    settled: AtomicI64,
    /// Micro-USD settled above what each request held, summed.
    above_estimate: AtomicI64,
}

/// One gateway: its own pool, outage state, cache, far zone, resync task,
/// gate and settlement sink, sharing only the database with the others.
struct Gateway {
    gate: PgBudgetGate,
    sink: LedgerSink,
    two_zone: Arc<TwoZone>,
    gateway_id: Uuid,
    who: Arc<Identity>,
    tally: Arc<Tally>,
    _resync: ResyncHandle,
}

/// Three gateways on one org's budget.
struct Rig {
    pool: PgPool,
    org: Uuid,
    /// The day the test counts in, fixed when it starts.
    day: Date,
    gateways: Vec<Arc<Gateway>>,
    writers: Vec<LedgerWriter>,
    tally: Arc<Tally>,
    heartbeats: HeartbeatWatch,
}

/// After every gateway stopped and its writer flushed.
struct Totals {
    /// The org's counted spend.
    counted: i64,
    /// Settled above estimates (see [`Tally::above_estimate`]).
    above: i64,
    /// Each gateway's heartbeat as the watch saw it (see [`HeartbeatWatch`]).
    heartbeats: Heartbeats,
}

/// How often [`HeartbeatWatch`] reads the heartbeats: a fifth of the
/// resync interval, so a window of five intervals is read many times over.
const WATCH_EVERY: Duration = Duration::from_millis(20);

/// Watches every gateway's heartbeat while a test runs, on Postgres's
/// clock, as the claims judge liveness (`store::claims`). A gateway whose
/// heartbeat is older than its window counts as dead to the others, who
/// then stop counting its claim while its far-zone holds may still be
/// open: ADR 0007's documented gap for a gateway cut off from Postgres or
/// stalled past its window. A cap assertion that fails names what the
/// watch saw, so that gap can be told from a broken bound.
struct HeartbeatWatch {
    stop: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<Heartbeats>,
}

/// Per gateway: the oldest its heartbeat was seen, its window, and how
/// many reads found it past the window.
#[derive(Debug, Default)]
struct Heartbeats {
    seen: std::collections::BTreeMap<Uuid, Seen>,
    /// Reads that failed (the watch's own connection starved), so a report
    /// with none lapsed but many misses is read with care.
    failed_reads: u32,
}

#[derive(Debug, Default, Clone, Copy)]
struct Seen {
    oldest_ms: i64,
    window_ms: i64,
    lapsed_reads: u32,
}

impl Heartbeats {
    fn any_lapsed(&self) -> bool {
        self.seen.values().any(|s| s.lapsed_reads > 0)
    }
}

impl std::fmt::Display for Heartbeats {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let verdict = if self.any_lapsed() {
            "a heartbeat lapsed: ADR 0007's documented gap (a gateway stalled past its window), not a broken bound"
        } else {
            "no heartbeat lapsed: the bound itself broke (a HIGH)"
        };
        write!(f, "{verdict};")?;
        for (gateway, s) in &self.seen {
            write!(
                f,
                " {}: oldest {} ms of a {} ms window, {} reads past it;",
                &gateway.simple().to_string()[..8],
                s.oldest_ms,
                s.window_ms,
                s.lapsed_reads
            )?;
        }
        write!(f, " {} reads failed", self.failed_reads)
    }
}

impl HeartbeatWatch {
    fn start(pool: &PgPool) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let task = tokio::spawn(Self::watch(pool.clone(), Arc::clone(&stop)));
        Self { stop, task }
    }

    async fn watch(pool: PgPool, stop: Arc<AtomicBool>) -> Heartbeats {
        let mut beats = Heartbeats::default();
        while !stop.load(Ordering::Relaxed) {
            let rows: Result<Vec<(Uuid, i64, i64)>, _> = sqlx::query_as(
                "SELECT gateway_id,
                        (extract(epoch FROM now() - last_seen) * 1000)::bigint,
                        live_for_ms
                 FROM gateway_heartbeats WHERE live_for_ms IS NOT NULL",
            )
            .fetch_all(&pool)
            .await;
            match rows {
                Ok(rows) => {
                    for (gateway, age_ms, window_ms) in rows {
                        let s = beats.seen.entry(gateway).or_default();
                        s.oldest_ms = s.oldest_ms.max(age_ms);
                        s.window_ms = window_ms;
                        if age_ms > window_ms {
                            s.lapsed_reads += 1;
                        }
                    }
                }
                Err(_) => beats.failed_reads += 1,
            }
            tokio::time::sleep(WATCH_EVERY).await;
        }
        beats
    }

    async fn finish(self) -> Heartbeats {
        self.stop.store(true, Ordering::Relaxed);
        self.task.await.expect("heartbeat watch")
    }
}

async fn gateway(pool: &PgPool, tally: &Arc<Tally>) -> (Gateway, LedgerWriter) {
    // Its own pool, as a separate process would have.
    let own = PgPoolOptions::new()
        .max_connections(10)
        .connect_with((*pool.connect_options()).clone())
        .await
        .expect("gateway pool");
    let store = PgStore::from_pool(own);
    let outage = fresh_outage();
    let cache = cache(pool).await;
    let two_zone = TwoZone::new(INTERVAL);
    let resync = SpendResync::new(&store, Arc::clone(&outage), INTERVAL)
        .with_two_zone(Arc::clone(&two_zone), Arc::clone(&cache))
        .expect("one reload hook");
    let gateway_id = resync.gateway_id();
    let gate = PgBudgetGate::new(
        store.clone(),
        Arc::clone(&cache),
        10,
        Duration::from_secs(5),
        Arc::clone(&outage),
    )
    .with_two_zone(Arc::clone(&two_zone))
    .expect("one far zone");
    let (sink, writer) = ledger(store, 4096, outage);
    let who = cache
        .snapshot()
        .lookup(&hash_key(ALICE_KEY), OffsetDateTime::now_utc())
        .expect("key is usable");
    let gw = Gateway {
        gate,
        sink,
        two_zone,
        gateway_id,
        who,
        tally: Arc::clone(tally),
        _resync: resync.spawn(),
    };
    (gw, writer)
}

/// A strict org with a [`CAP`] daily cap and three gateways whose far
/// zones are open and hold a claim on it.
async fn rig(pool: &PgPool) -> Rig {
    rig_with_cap(pool, CAP).await
}

/// As [`rig`], with a daily cap of `cap` micro-USD.
async fn rig_with_cap(pool: &PgPool, cap: i64) -> Rig {
    let mut conn = conn(pool).await;
    let t = tenant(&mut conn, "acme", ALICE_KEY).await;
    budget(pool, t.org, cap).await;
    let tally = Arc::new(Tally::default());
    let mut gateways = Vec::new();
    let mut writers = Vec::new();
    for _ in 0..3 {
        let (gw, writer) = gateway(pool, &tally).await;
        gateways.push(Arc::new(gw));
        writers.push(writer);
    }
    let rig = Rig {
        pool: pool.clone(),
        org: t.org,
        day: UtcDateTime::now().date(),
        gateways,
        writers,
        tally,
        heartbeats: HeartbeatWatch::start(pool),
    };
    rig.open().await;
    rig
}

/// How many times [`Gateway::admit`] retries the store's retryable `503`
/// before it gives up.
const STORE_BUSY_RETRIES: u32 = 20;

impl Gateway {
    /// Admits a request as a client that honours `x-should-retry: true`
    /// does: [`AdmitError::StoreUnavailable`] (the store's retryable `503`,
    /// which a starved 2-CPU machine can produce when a reservation passes
    /// its bound) is retried after a short pause, never counted as an
    /// answer. Every other result, budget refusals included, is returned.
    async fn admit(&self, max_tokens: u64) -> Result<(RequestId, Admission), AdmitError> {
        let mut attempt = 0;
        loop {
            match self.admit_once(max_tokens).await {
                Err(AdmitError::StoreUnavailable) if attempt < STORE_BUSY_RETRIES => {
                    attempt += 1;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                result => return result,
            }
        }
    }

    async fn admit_once(&self, max_tokens: u64) -> Result<(RequestId, Admission), AdmitError> {
        let body = format!(r#"{{"model":"{MODEL}","max_tokens":{max_tokens},"messages":[]}}"#);
        let facts = RequestFacts::parse(body.as_bytes()).expect("facts");
        let id = RequestId::generate();
        let admission = self
            .gate
            .admit(AdmitRequest {
                forwarded: false,
                alternates: &[],
                request_id: &id,
                identity: &self.who,
                provider: garmr::provider::ANTHROPIC,
                facts: &AdmitFacts::from(facts),
                body_len: body.len(),
                started_at: UtcDateTime::now(),
            })
            .await?;
        Ok((id, admission))
    }

    /// Settles `admission` having produced `output` tokens, and tallies
    /// what that costs.
    fn settle(&self, id: &RequestId, admission: Admission, output: u64) {
        let used = usage(1, output);
        let cost = actual(&admission, &used);
        self.tally.settled.fetch_add(cost, Ordering::Relaxed);
        let excess = cost - admission.held.get();
        if excess > 0 {
            self.tally
                .above_estimate
                .fetch_add(excess, Ordering::Relaxed);
        }
        self.sink.record(completed(&self.who, id, admission, used));
    }

    fn far_admitted(&self) -> u64 {
        self.two_zone.stats().admitted_total
    }
}

/// What an admission ended in, for the tests' tallies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outcome {
    Far,
    Postgres,
    Refused,
}

fn outcome(result: &Result<(RequestId, Admission), AdmitError>) -> Outcome {
    match result {
        Ok((_, admission)) if admission.far_zone => Outcome::Far,
        Ok(_) => Outcome::Postgres,
        Err(AdmitError::Exhausted { .. }) => Outcome::Refused,
        Err(other) => panic!("only budget refusals expected, got {other:?}"),
    }
}

impl Rig {
    /// Until every far zone is open with a claim: a small request on each
    /// gateway still without one (the Postgres path, which notes the budget
    /// as wanted once the resync is fresh), settled at once.
    async fn open(&self) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mut ready = true;
            for gw in &self.gateways {
                let stats = gw.two_zone.stats();
                if stats.open && stats.claims >= 1 {
                    continue;
                }
                ready = false;
                let (id, admission) = gw.admit(1).await.expect("warm-up");
                assert!(!admission.far_zone, "no far zone before its claim");
                gw.settle(&id, admission, 1);
            }
            if ready {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "every far zone opens with a claim"
            );
            tokio::time::sleep(INTERVAL / 2).await;
        }
    }

    /// The org's counted spend on the test's day, as Postgres has it.
    async fn counted(&self) -> i64 {
        counted(&self.pool, self.org, self.day).await
    }

    /// Micro-USD `gateway` has claimed on the org's budget, if any.
    async fn claim_of(&self, gateway: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT coalesce(sum(claim_micros), 0)::bigint FROM budget_claims
             WHERE gateway_id = $1 AND subject_kind = 'org'",
        )
        .bind(gateway)
        .fetch_one(&self.pool)
        .await
        .expect("claim")
    }

    fn far_admitted(&self) -> u64 {
        self.gateways.iter().map(|gw| gw.far_admitted()).sum()
    }

    /// Stops the gateways and flushes every writer. Every admitted request
    /// must have been settled by then, and Postgres must count exactly what
    /// the test settled: a lost or doubled settlement fails here.
    async fn finish(self) -> Totals {
        let Rig {
            pool,
            org,
            day,
            gateways,
            writers,
            tally,
            heartbeats,
        } = self;
        let heartbeats = heartbeats.finish().await;
        for gw in gateways {
            drop(Arc::into_inner(gw).expect("no task still holds a gateway"));
        }
        for writer in writers {
            writer.finish(Duration::from_secs(10)).await;
        }
        let unsettled = count(
            &pool,
            "SELECT count(*) FROM ledger_entries r WHERE kind = 'reserve'
               AND NOT EXISTS (SELECT 1 FROM ledger_entries s
                               WHERE s.request_id = r.request_id AND s.kind = 'settle')",
        )
        .await;
        assert_eq!(unsettled, 0, "every admitted request settled");
        let counted = counted(&pool, org, day).await;
        assert_eq!(
            counted,
            tally.settled.load(Ordering::Relaxed),
            "Postgres counts exactly what was settled"
        );
        Totals {
            counted,
            above: tally.above_estimate.load(Ordering::Relaxed),
            heartbeats,
        }
    }
}

/// The org's counted spend on `day`.
async fn counted(pool: &PgPool, org: Uuid, day: Date) -> i64 {
    sqlx::query_scalar(
        "SELECT spent_micros FROM spend_counters
         WHERE subject_kind = 'org' AND subject_id = $1 AND period = 'daily'
           AND period_start = $2",
    )
    .bind(org)
    .bind(day)
    .fetch_one(pool)
    .await
    .expect("org counter")
}

#[sqlx::test]
async fn a_burst_split_across_three_gateways_never_passes_the_cap(pool: PgPool) {
    // Arrange
    let rig = rig(&pool).await;

    // Act: 200 requests at once, round-robin over the gateways, each held
    // open as a real call would be, then settled at its estimate.
    let mut tasks = Vec::new();
    for i in 0..200 {
        let gw = Arc::clone(&rig.gateways[i % 3]);
        tasks.push(tokio::spawn(async move {
            let result = gw.admit(ORDINARY).await;
            let seen = outcome(&result);
            if let Ok((id, admission)) = result {
                tokio::time::sleep(HELD_FOR).await;
                gw.settle(&id, admission, ORDINARY);
            }
            seen
        }));
    }
    let mut seen = Vec::new();
    for task in tasks {
        seen.push(task.await.expect("request task"));
    }
    let far = seen.iter().filter(|o| **o == Outcome::Far).count();
    let refused = seen.iter().filter(|o| **o == Outcome::Refused).count();
    let Totals {
        counted,
        above,
        heartbeats,
    } = rig.finish().await;

    // Assert
    assert!(far >= 3, "the far zone took part ({far} from memory)");
    assert!(refused > 0, "the burst reached the cap");
    assert_eq!(above, 0, "every request settled within its estimate");
    assert!(
        counted <= CAP,
        "counted {counted} µ$ passed the cap {CAP}: {heartbeats}"
    );
}

#[sqlx::test]
async fn a_quiet_window_then_a_burst_at_the_largest_estimate_never_passes_the_cap(pool: PgPool) {
    // Arrange: a quiet window of five intervals, in which each gateway
    // sends only a one-token request every 50 ms, settled at once: the
    // claims stay alive and are renewed while almost nothing is spent, so
    // the burst meets claims sized on the whole cap's headroom.
    let rig = rig(&pool).await;
    let quiet_until = std::time::Instant::now() + INTERVAL * 5;
    while std::time::Instant::now() < quiet_until {
        for gw in &rig.gateways {
            let (id, admission) = gw.admit(1).await.expect("a quiet request");
            gw.settle(&id, admission, 1);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let far_before = rig.far_admitted();

    // Act: each gateway admits a request at the largest estimate every
    // 20 ms, each held open in its own task, until ten in a row are
    // refused.
    let mut senders = Vec::new();
    for gw in &rig.gateways {
        let gw = Arc::clone(gw);
        senders.push(tokio::spawn(async move {
            let mut held = Vec::new();
            let mut refusals_in_a_row = 0;
            while refusals_in_a_row < 10 {
                let result = gw.admit(LARGEST).await;
                if outcome(&result) == Outcome::Refused {
                    refusals_in_a_row += 1;
                } else {
                    refusals_in_a_row = 0;
                    let (id, admission) = result.expect("admitted");
                    let gw = Arc::clone(&gw);
                    held.push(tokio::spawn(async move {
                        tokio::time::sleep(HELD_FOR).await;
                        gw.settle(&id, admission, LARGEST);
                    }));
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            for request in held {
                request.await.expect("held request");
            }
        }));
    }
    for sender in senders {
        sender.await.expect("sender");
    }
    let far_during = rig.far_admitted() - far_before;
    let Totals {
        counted,
        above,
        heartbeats,
    } = rig.finish().await;

    // Assert
    assert!(far_during > 0, "the burst was admitted from memory too");
    assert_eq!(above, 0, "every request settled within its estimate");
    assert!(
        counted <= CAP,
        "counted {counted} µ$ passed the cap {CAP}: {heartbeats}"
    );
}

#[sqlx::test]
async fn streams_held_open_on_one_gateway_keep_the_others_below_the_cap(pool: PgPool) {
    // Arrange: gateway 0 opens long streams from memory up to its
    // allowance; the first request it can't admit from memory is settled.
    let rig = rig(&pool).await;
    let holder = Arc::clone(&rig.gateways[0]);
    let mut streams = Vec::new();
    // Why the holder stopped admitting from memory, as seen just after
    // the gate decided (a renewal can begin or end in between): its
    // allowance ran out, or a renewal, a fence or another gate condition
    // (the store down, a stale resync) closed it for a moment. Only the
    // first is the scenario's premise; the rest are shown if the streams
    // came out too few.
    let mut stopped_by = "nothing (500 streams)";
    for _ in 0..500 {
        match holder.admit(ORDINARY).await {
            Ok((id, admission)) if admission.far_zone => streams.push((id, admission)),
            Ok((id, admission)) => {
                let stats = holder.two_zone.stats();
                stopped_by = if !stats.open {
                    "a fence"
                } else if stats.renewals_in_flight > 0 {
                    "a renewal in flight"
                } else {
                    "its allowance, or another gate condition"
                };
                holder.settle(&id, admission, ORDINARY);
                break;
            }
            Err(error) => panic!("the holder isn't refused: {error:?}"),
        }
    }
    let open_holds: i64 = streams.iter().map(|(_, a)| a.held.get()).sum();
    let streams_opened = streams.len();
    let one_estimate = streams.first().map_or(0, |(_, a)| a.held.get());

    // Act: the other two admit and settle at their estimates until both
    // are refused, while the streams stay open.
    let mut admitted = 0;
    let mut refused = [false, false];
    for _ in 0..2_000 {
        for (i, gw) in rig.gateways[1..].iter().enumerate() {
            if refused[i] {
                continue;
            }
            let result = gw.admit(ORDINARY).await;
            match outcome(&result) {
                Outcome::Refused => refused[i] = true,
                _ => {
                    let (id, admission) = result.expect("admitted");
                    gw.settle(&id, admission, ORDINARY);
                    admitted += 1;
                }
            }
        }
        if refused == [true, true] {
            break;
        }
    }
    // Let the others' settlements reach Postgres.
    tokio::time::sleep(INTERVAL * 3).await;
    let counted_while_open = rig.counted().await;
    let holder_claim = rig.claim_of(holder.gateway_id).await;

    for (id, admission) in streams {
        holder.settle(&id, admission, ORDINARY);
    }
    drop(holder);
    let Totals {
        counted,
        above,
        heartbeats,
    } = rig.finish().await;

    // Assert
    assert!(
        streams_opened >= 2,
        "streams open from memory ({streams_opened}); seen just after it stopped: {stopped_by}"
    );
    assert_eq!(
        refused,
        [true, true],
        "both refused while the streams were open"
    );
    assert!(admitted > 0, "the others admitted up to the cap");
    // Refused no earlier than the near-zone rule allows: room left unspent
    // is at most one estimate plus the three gateways' claims, each at most
    // an eighth of the cap (headroom over twice the live gateways plus one).
    assert!(
        counted > CAP - one_estimate - 3 * (CAP / 8),
        "refused too early: counted {counted} µ$ of {CAP}"
    );
    assert!(
        holder_claim >= open_holds,
        "the holder's claim {holder_claim} µ$ still covers its open streams {open_holds}"
    );
    assert!(
        counted_while_open + open_holds <= CAP,
        "while the streams were open: counted {counted_while_open} µ$ plus their holds \
         {open_holds} passed the cap {CAP}: {heartbeats}"
    );
    assert_eq!(above, 0, "every request settled within its estimate");
    assert!(
        counted <= CAP,
        "counted {counted} µ$ passed the cap {CAP}: {heartbeats}"
    );
}

#[sqlx::test]
async fn steady_traffic_across_many_renewals_never_passes_the_cap(pool: PgPool) {
    // Arrange
    let rig = rig_with_cap(&pool, STEADY_CAP).await;
    let writes = Arc::new(std::sync::Mutex::new(HashSet::new()));
    let watching = Arc::new(AtomicBool::new(true));
    let watcher = {
        let pool = pool.clone();
        let writes = Arc::clone(&writes);
        let watching = Arc::clone(&watching);
        tokio::spawn(async move {
            while watching.load(Ordering::Relaxed) {
                let rows: Vec<(Uuid, OffsetDateTime)> =
                    sqlx::query_as("SELECT gateway_id, written_at FROM budget_claims")
                        .fetch_all(&pool)
                        .await
                        .expect("claims");
                writes.lock().expect("writes").extend(rows);
                tokio::time::sleep(INTERVAL / 4).await;
            }
        })
    };

    // Act: eight workers per gateway, each sending one request at a time,
    // held 80 ms then a 10 ms pause: more than a claim covers in flight on
    // each gateway, renewals landing with holds open, and the cap lasting
    // over ten resync intervals; one request in forty produces 2,000
    // output tokens more than its estimate allowed. A worker stops after
    // ten refusals in a row.
    let sent_total = Arc::new(AtomicU64::new(0));
    let mut tasks = Vec::new();
    for gw in &rig.gateways {
        for _ in 0..WORKERS {
            let gw = Arc::clone(gw);
            let sent_total = Arc::clone(&sent_total);
            tasks.push(tokio::spawn(async move {
                let mut refusals_in_a_row = 0;
                while refusals_in_a_row < 10 {
                    match gw.admit(ORDINARY).await {
                        Ok((id, admission)) => {
                            refusals_in_a_row = 0;
                            tokio::time::sleep(PACE).await;
                            let nth = sent_total.fetch_add(1, Ordering::Relaxed) + 1;
                            let output = if nth.is_multiple_of(40) {
                                ORDINARY + 2_000
                            } else {
                                ORDINARY
                            };
                            gw.settle(&id, admission, output);
                        }
                        Err(AdmitError::Exhausted { .. }) => refusals_in_a_row += 1,
                        Err(other) => panic!("only budget refusals expected, got {other:?}"),
                    }
                    tokio::time::sleep(GAP).await;
                }
            }));
        }
    }
    for task in tasks {
        task.await.expect("traffic task");
    }
    watching.store(false, Ordering::Relaxed);
    watcher.await.expect("watcher");
    let far = rig.far_admitted();
    let over_estimate = sent_total.load(Ordering::Relaxed) / 40;
    let Totals {
        counted,
        above,
        heartbeats,
    } = rig.finish().await;

    // Assert: the slack is bounded from outside the code under test, by
    // the catalog's dearest output rate for this model ($0.50 per million
    // tokens times its `us_multiplier` of 1.1, applied when usage reports
    // no region) times the extra tokens: 1,100 µ$ per request over its
    // estimate.
    let slack = i64::try_from(over_estimate).expect("count") * 1_100;
    let claim_writes = writes.lock().expect("writes").len();
    assert!(
        claim_writes >= 20,
        "claims were renewed many times ({claim_writes} writes seen)"
    );
    assert!(far >= 50, "most traffic admitted from memory ({far})");
    assert!(
        above > 0 && above <= slack,
        "usage above estimates {above} µ$, at most {slack}"
    );
    assert!(
        counted <= STEADY_CAP + slack,
        "counted {counted} µ$ passed the cap {STEADY_CAP} plus usage above estimates {slack}: \
         {heartbeats}"
    );
}
