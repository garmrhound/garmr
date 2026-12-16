//! The outage policy: Postgres goes away (a relay is unplugged) and comes
//! back. Under `allow`, requests are admitted from the in-memory counters
//! and their ledger writes buffered, then replayed; under `block`, 503.
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

use crate::common::relay;
use crate::control::fixtures;

mod commit;

use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use fixtures::{ALICE_KEY, Tenant, catalog, conn, ctx, tenant, within};
use garmr::{
    AppState,
    admin::{self, BudgetLimit, BudgetTarget, NewBudget, NewPolicy},
    budget::{Admission, AdmitError, AdmitFacts, AdmitRequest, BudgetGate, RequestFacts},
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    control::ControlCache,
    identity::{Identity, hash_key},
    money::Micros,
    period::Period,
    policy::{Enforcement, StoreUnavailable},
    provider::Upstream,
    record::{BodyEnd, UsageRecord, UsageSink},
    request_id::RequestId,
    store::{
        GateTiming, Health, LedgerSink, LedgerWriter, Outage, PgBudgetGate, PgStore, WriterTiming,
        ledger_with_timing,
    },
    usage::{StreamOutcome, Usage},
};
use http_body_util::BodyExt;
use relay::Relay;
use sqlx::{PgPool, postgres::PgPoolOptions};
use time::{OffsetDateTime, UtcDateTime};
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

const MODEL: &str = "claude-haiku-5-5";
const BODY: &str = r#"{"model":"claude-haiku-5-5","max_tokens":1000,"messages":[]}"#;
/// How long Postgres may take to be seen back and the buffer replayed.
const RECOVERY: Duration = Duration::from_secs(10);

/// A gate and ledger reaching Postgres only through a relay that can be
/// unplugged, sharing one outage state.
struct Rig {
    relay: Relay,
    /// The pool the gate reserves on, through the relay.
    pool: PgPool,
    gate: PgBudgetGate,
    cache: Arc<ControlCache>,
    outage: Arc<Outage>,
    sink: LedgerSink,
    writer: LedgerWriter,
}

/// The rig's settlement queue: more than any test sends at once.
const SETTLE_QUEUE: usize = 1_024;
/// The size of the pool the gate reserves on, and how long it waits for a
/// connection, unless a test asks for others.
const CONNECTIONS: u32 = 4;
const ACQUIRE_TIMEOUT: Duration = Duration::from_millis(300);
/// The gate's reservation timeout, production's default.
const RESERVE_TIMEOUT: Duration = Duration::from_millis(250);
/// The gate's waits around a `COMMIT`, in production's order: half its
/// commit wait (2 s) and idle margin (1 s), and all of its lookup (1 s),
/// which must open a connection to the lookup pool (through the relay, in
/// a debug build, on a loaded runner) before it can ask. `commit.rs` times
/// its faults from them.
const GATE_TIMING: GateTiming = GateTiming {
    commit_wait: Duration::from_secs(1),
    resolve_wait: Duration::from_secs(1),
    idle_margin: Duration::from_millis(500),
};
/// The writer probes a down store ten times as often as production's
/// (once a second), so recoveries are seen sooner, and a write gives up
/// after 500 ms rather than 2 s (still twice the reservation timeout).
const WRITER_TIMING: WriterTiming = WriterTiming {
    write_timeout: Duration::from_millis(500),
    probe_every: Duration::from_millis(100),
};

impl Rig {
    async fn start(pool: &PgPool, buffer: usize) -> Self {
        Self::start_with(pool, buffer, CONNECTIONS, ACQUIRE_TIMEOUT).await
    }

    /// As [`Rig::start`], with a pool of `connections` that waits up to
    /// `acquire_timeout` for one.
    async fn start_with(
        pool: &PgPool,
        buffer: usize,
        connections: u32,
        acquire_timeout: Duration,
    ) -> Self {
        let options = pool.connect_options();
        let target: SocketAddr = tokio::net::lookup_host((options.get_host(), options.get_port()))
            .await
            .expect("resolve postgres")
            .next()
            .expect("an address");
        let relay = Relay::start(target).await;
        let relayed = PgPoolOptions::new()
            .max_connections(connections)
            .acquire_timeout(acquire_timeout)
            .connect_with((*options).clone().host("127.0.0.1").port(relay.port()))
            .await
            .expect("connect through the relay");
        let store = PgStore::from_pool(relayed.clone());
        // The rig's own setup reads go straight to Postgres, not through the
        // relay's pool: that pool's short acquire timeout is for the tests'
        // faults, and on a loaded runner the setup's first reads could hit it
        // (`PoolTimedOut`) before any test had begun.
        let direct = PgStore::from_pool(pool.clone());
        let snapshot = direct.load_snapshot(&catalog()).await.expect("snapshot");
        let cache = Arc::new(ControlCache::new(snapshot));
        let outage = Outage::load(&direct, buffer).await.expect("counters");
        let gate = PgBudgetGate::with_timing(
            store.clone(),
            Arc::clone(&cache),
            10,
            RESERVE_TIMEOUT,
            Arc::clone(&outage),
            GATE_TIMING,
        );
        // Room for every test's burst: while the writer probes a down
        // store, settlements queue up, and past 75% admission pushes back.
        let (sink, writer) =
            ledger_with_timing(store, SETTLE_QUEUE, Arc::clone(&outage), WRITER_TIMING);
        Self {
            relay,
            pool: relayed,
            gate,
            cache,
            outage,
            sink,
            writer,
        }
    }

    fn identity(&self, key: &str) -> Arc<Identity> {
        self.cache
            .snapshot()
            .lookup(&hash_key(key), OffsetDateTime::now_utc())
            .expect("key is usable")
    }

    async fn admit(&self, who: &Identity, id: &RequestId) -> Result<Admission, AdmitError> {
        let facts = RequestFacts::parse(BODY.as_bytes()).expect("facts");
        self.gate
            .admit(AdmitRequest {
                forwarded: false,
                alternates: &[],
                request_id: id,
                identity: who,
                provider: garmr::provider::ANTHROPIC,
                facts: &AdmitFacts::from(facts.clone()),
                body_len: BODY.len(),
                started_at: UtcDateTime::now(),
            })
            .await
    }

    /// Admits, then settles at `used`.
    async fn request(&self, who: &Arc<Identity>, used: Usage) -> Result<Admission, AdmitError> {
        let id = RequestId::generate();
        let admission = self.admit(who, &id).await?;
        self.sink
            .record(completed(who, &id, admission.clone(), used));
        Ok(admission)
    }

    /// Plugs the relay back in and waits for the buffer to be replayed.
    async fn recover(&self) {
        self.relay.plug();
        assert!(back_up(&self.outage).await, "replayed within {RECOVERY:?}");
    }

    async fn finish(self) {
        drop(self.sink);
        self.writer.finish(Duration::from_secs(5)).await;
    }
}

/// Waits for the store to be up with the buffer replayed.
async fn back_up(outage: &Arc<Outage>) -> bool {
    within(RECOVERY, || {
        let outage = Arc::clone(outage);
        async move { outage.health() == Health::Up }
    })
    .await
    .is_some()
}

/// The record a completed 200 with `usage` produces.
fn completed(
    who: &Arc<Identity>,
    id: &RequestId,
    admission: Admission,
    usage: Usage,
) -> UsageRecord {
    UsageRecord {
        request_id: id.as_str().to_owned(),
        identity: Arc::clone(who),
        provider: Some("anthropic".into()),
        model: Some(MODEL.into()),
        alias: None,
        response_model: Some(MODEL.into()),
        status: Some(StatusCode::OK),
        upstream_status: Some(StatusCode::OK),
        stream: false,
        usage: Some(usage),
        outcome: Some(StreamOutcome::Completed),
        body_end: Some(BodyEnd::Complete),
        usage_uncertain: false,
        latency: Duration::from_millis(5),
        admission: Some(admission),
        upstream_request_id: Some("req_011CUpstream".into()),
        decisions: Vec::new(),
    }
}

fn usage(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::ANTHROPIC_ZERO
    }
}

/// An org with a daily budget of `micros` and the given policies.
async fn org(
    pool: &PgPool,
    slug: &str,
    key: &str,
    micros: i64,
    enforcement: Enforcement,
    on_store_unavailable: StoreUnavailable,
) -> Tenant {
    let mut conn = conn(pool).await;
    let t = tenant(&mut conn, slug, key).await;
    let limit = BudgetLimit::new(Some(Micros::new(micros)), None).expect("limit");
    let budget = NewBudget {
        org_id: t.org,
        target: BudgetTarget::Org,
        period: Period::Daily,
        limit,
        effective_from: None,
    };
    admin::create_budget(&mut conn, &ctx(), budget)
        .await
        .expect("budget");
    let policy = NewPolicy {
        org_id: t.org,
        team_id: None,
        on_store_unavailable: Some(on_store_unavailable),
        on_budget_exhausted: None,
        on_unknown_model: None,
        enforcement: Some(enforcement),
        effective_from: None,
    };
    admin::set_policy(&mut conn, &ctx(), policy)
        .await
        .expect("policy");
    t
}

/// (micros, tokens) on the org's daily counter.
async fn org_spent(pool: &PgPool, org: Uuid) -> (i64, i64) {
    sqlx::query_as(
        "SELECT spent_micros, spent_tokens FROM spend_counters
         WHERE subject_kind = 'org' AND subject_id = $1 AND period = 'daily'",
    )
    .bind(org)
    .fetch_optional(pool)
    .await
    .expect("counter")
    .unwrap_or((0, 0))
}

/// The org's ledger as (kind, amount, tokens, flags), in a stable order.
async fn entries(pool: &PgPool, org: Uuid) -> Vec<(String, i64, i64, Vec<String>)> {
    sqlx::query_as(
        "SELECT kind, amount_micros, tokens, flags FROM ledger_entries WHERE org_id = $1
         ORDER BY kind, amount_micros",
    )
    .bind(org)
    .fetch_all(pool)
    .await
    .expect("entries")
}

fn without_flags(entries: &[(String, i64, i64, Vec<String>)]) -> Vec<(String, i64, i64)> {
    entries
        .iter()
        .map(|(kind, amount, tokens, _)| (kind.clone(), *amount, *tokens))
        .collect()
}

#[sqlx::test]
async fn allow_keeps_serving_from_memory_within_the_budget(pool: PgPool) {
    // Arrange: a strict org with room for three estimates and a half; one
    // hold is taken in Postgres before the outage.
    let probe = org(
        &pool,
        "probe",
        "sk-garmr-probe",
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let cost = {
        let rig = Rig::start(&pool, 8).await;
        let who = rig.identity("sk-garmr-probe");
        rig.admit(&who, &RequestId::generate())
            .await
            .expect("admitted")
            .estimated_cost
            .get()
    };
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        cost * 7 / 2,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    let before = rig
        .admit(&who, &RequestId::generate())
        .await
        .expect("held in Postgres");

    // Act: Postgres goes away.
    rig.relay.unplug();
    let second = rig.admit(&who, &RequestId::generate()).await;
    let third = rig.admit(&who, &RequestId::generate()).await;
    let fourth = rig.admit(&who, &RequestId::generate()).await;

    // Assert
    assert!(!before.during_outage);
    assert!(second.expect("admitted from memory").during_outage);
    assert!(third.expect("admitted from memory").during_outage);
    assert!(
        matches!(fourth, Err(AdmitError::Exhausted { .. })),
        "memory counts the hold taken before the outage: {fourth:?}"
    );
    assert_eq!(rig.outage.health(), Health::Down);
    assert_eq!(
        org_spent(&pool, acme.org).await.0,
        cost,
        "Postgres saw one hold"
    );
    assert_ne!(probe.org, acme.org);
}

#[sqlx::test]
async fn block_refuses_with_503_during_an_outage(pool: PgPool) {
    // Arrange
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Loose,
        StoreUnavailable::Block,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);

    // Act
    rig.relay.unplug();
    let first = rig.admit(&who, &RequestId::generate()).await;
    let started = std::time::Instant::now();
    let second = rig.admit(&who, &RequestId::generate()).await;
    let waited = started.elapsed();

    // Assert
    assert_eq!(first.err(), Some(AdmitError::StoreUnavailable));
    assert_eq!(second.err(), Some(AdmitError::StoreUnavailable));
    assert!(
        waited < Duration::from_millis(50),
        "once down, refused without waiting on Postgres ({waited:?})"
    );
    assert_eq!(entries(&pool, acme.org).await, []);
}

#[sqlx::test]
async fn after_replay_the_ledger_and_counters_match_an_outage_free_run(pool: PgPool) {
    // Arrange: for each strategy, two identical orgs; one sends its
    // requests during an outage, the other after it.
    let mut pairs = Vec::new();
    for (enforcement, name) in [
        (Enforcement::Strict, "strict"),
        (Enforcement::Loose, "loose"),
    ] {
        let mut pair = Vec::new();
        for when in ["outage", "calm"] {
            let slug = format!("{name}-{when}");
            let key = format!("sk-garmr-{slug}");
            let t = org(
                &pool,
                &slug,
                &key,
                100_000_000,
                enforcement,
                StoreUnavailable::Allow,
            )
            .await;
            pair.push((t, key));
        }
        pairs.push(pair);
    }
    let rig = Rig::start(&pool, 64).await;
    let work = [usage(40, 12), usage(900, 300), usage(1, 1)];
    let run = async |key: &str| {
        let who = rig.identity(key);
        for used in work {
            rig.request(&who, used).await.expect("admitted");
        }
    };

    // Act: one org of each pair during the outage, then the other.
    rig.relay.unplug();
    for pair in &pairs {
        run(&pair[0].1).await;
    }
    rig.recover().await;
    for pair in &pairs {
        run(&pair[1].1).await;
    }
    let outage = Arc::clone(&rig.outage);
    rig.finish().await;
    let kept = outage.kept_slots();

    // Assert
    assert_eq!(
        kept, 0,
        "every request admitted during the outage gave its slot back"
    );
    for pair in &pairs {
        let (during, calm) = (pair[0].0.org, pair[1].0.org);
        assert_eq!(org_spent(&pool, during).await, org_spent(&pool, calm).await);
        let (during, calm) = (entries(&pool, during).await, entries(&pool, calm).await);
        assert_eq!(without_flags(&during), without_flags(&calm));
        assert_eq!(during.len(), 6, "a reserve and a settle per request");
        for (kind, _, _, flags) in &during {
            assert!(
                flags.iter().any(|flag| flag == "during_outage"),
                "the {kind} written during the outage is flagged"
            );
        }
    }
}

#[sqlx::test]
async fn a_full_buffer_refuses_until_it_drains(pool: PgPool) {
    // Arrange: room for one strict request's hold and settlement.
    org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 3).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.unplug();

    // Act
    let first = rig.request(&who, usage(40, 12)).await;
    let second = rig.admit(&who, &RequestId::generate()).await;
    rig.recover().await;
    let after = rig.admit(&who, &RequestId::generate()).await;

    // Assert
    assert!(first.expect("admitted from memory").during_outage);
    assert_eq!(second.err(), Some(AdmitError::StoreUnavailable));
    assert!(!after.expect("admitted through Postgres").during_outage);
    rig.finish().await;
}

#[sqlx::test]
async fn keys_keep_working_through_an_outage(pool: PgPool) {
    // Arrange: the real router against a fake Anthropic.
    org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "type": "message",
            "model": MODEL,
            "usage": {"input_tokens": 40, "output_tokens": 12},
        })))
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
    let Rig {
        relay,
        gate,
        cache,
        outage,
        sink,
        writer,
        ..
    } = Rig::start(&pool, 64).await;
    let upstream = Upstream::new(config.upstream.as_ref().unwrap()).expect("upstream");
    let state = AppState::new(cache, upstream, Arc::new(gate))
        .expect("state")
        .with_usage_sink(Arc::new(garmr::record::outbox::Outbox::gateway(
            None,
            Arc::new(sink),
        )));
    let app = build_app(state);
    let send = async |app: axum::Router| {
        let request = Request::post("/v1/messages")
            .header("x-api-key", ALICE_KEY)
            .header("content-type", "application/json")
            .body(Body::from(BODY))
            .expect("request");
        let response = app.oneshot(request).await.expect("response");
        let status = response.status();
        response.into_body().collect().await.expect("body");
        status
    };

    // Act
    relay.unplug();
    let during = send(app.clone()).await;
    relay.plug();
    let up = back_up(&outage).await;
    let after = send(app.clone()).await;
    drop(app);
    writer.finish(Duration::from_secs(5)).await;

    // Assert
    assert_eq!(during, StatusCode::OK);
    assert!(up, "replayed");
    assert_eq!(after, StatusCode::OK);
    let rows: Vec<Vec<String>> =
        sqlx::query_scalar("SELECT flags FROM ledger_entries ORDER BY started_at, kind")
            .fetch_all(&pool)
            .await
            .expect("entries");
    let outage_flag = String::from("during_outage");
    assert_eq!(rows.len(), 4, "a reserve and a settle per request");
    assert!(rows[..2].iter().all(|flags| flags.contains(&outage_flag)));
    assert!(rows[2..].iter().all(Vec::is_empty));
}

#[sqlx::test]
async fn a_request_admitted_before_the_outage_settles_after_it(pool: PgPool) {
    // Arrange: a strict hold taken in Postgres, then Postgres goes away.
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    let id = RequestId::generate();
    let admission = rig.admit(&who, &id).await.expect("held in Postgres");
    let used = usage(40, 12);
    rig.relay.unplug();
    // The next request finds the store down.
    rig.admit(&who, &RequestId::generate())
        .await
        .expect("admitted from memory");

    // Act: the first request finishes during the outage.
    rig.sink.record(completed(&who, &id, admission, used));
    let outage = Arc::clone(&rig.outage);
    let buffered = within(RECOVERY, || {
        let outage = Arc::clone(&outage);
        async move { outage.buffered() == 2 }
    })
    .await;
    assert!(buffered.is_some(), "the settle is buffered behind the hold");
    rig.recover().await;
    rig.finish().await;

    // Assert: its settle replayed; the hold is down to the real cost.
    let settles: Vec<(i64, Vec<String>)> = sqlx::query_as(
        "SELECT tokens, flags FROM ledger_entries WHERE org_id = $1 AND kind = 'settle'",
    )
    .bind(acme.org)
    .fetch_all(&pool)
    .await
    .expect("settles");
    assert_eq!(settles.len(), 1);
    assert_eq!(settles[0].0, 52);
    assert!(settles[0].1.contains(&"during_outage".to_owned()));
}

#[sqlx::test]
async fn shutdown_during_an_outage_stops_in_time_and_gives_up_the_buffer(pool: PgPool) {
    // Arrange: one request admitted and settled during an outage.
    org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.unplug();
    rig.request(&who, usage(40, 12)).await.expect("admitted");
    let outage = Arc::clone(&rig.outage);

    // Act
    let started = std::time::Instant::now();
    drop(rig.sink);
    rig.writer.finish(Duration::from_millis(500)).await;
    let took = started.elapsed();

    // Assert: nothing reached Postgres; the buffer was logged and dropped.
    assert!(took < Duration::from_secs(2), "stopped in {took:?}");
    assert_eq!(outage.buffered(), 0);
    let written: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_entries")
        .fetch_one(&pool)
        .await
        .expect("count");
    assert_eq!(written, 0);
}

#[sqlx::test]
async fn a_busy_counter_refuses_that_request_but_is_not_an_outage(pool: PgPool) {
    // Arrange: the counters exist; another session then holds the org
    // counter's lock past the reservation timeout.
    org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    rig.admit(&who, &RequestId::generate())
        .await
        .expect("first");
    let mut blocker = pool.begin().await.expect("blocker");
    sqlx::query("SELECT 1 FROM spend_counters WHERE subject_kind = 'org' FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .expect("lock");

    // Act
    let busy = rig.admit(&who, &RequestId::generate()).await;
    blocker.rollback().await.expect("release");
    // Give the writer time to probe.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let after = rig.admit(&who, &RequestId::generate()).await;

    // Assert
    assert_eq!(busy.err(), Some(AdmitError::StoreUnavailable));
    assert_eq!(
        rig.outage.health(),
        Health::Up,
        "the probe found the store up"
    );
    assert!(!after.expect("admitted through Postgres").during_outage);
    rig.finish().await;
}

/// Longer than the writer's three tries at a write blocked on a lock
/// (`WRITER_TIMING`: 500 ms each, with waits between), its probe, and some
/// room.
const GIVES_UP_WRITING_DIRECTLY: Duration = Duration::from_secs(8);

#[sqlx::test]
async fn a_settlement_that_keeps_timing_out_while_the_store_answers_is_written_later(pool: PgPool) {
    // Arrange: a strict hold taken in Postgres; then another session holds
    // the org counter's lock past every write attempt, while the store
    // still answers probes.
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let metrics = Arc::new(garmr::metrics::Metrics::new(false));
    rig.outage.attach_metrics(Arc::clone(&metrics));
    let who = rig.identity(ALICE_KEY);
    let id = RequestId::generate();
    let admission = rig.admit(&who, &id).await.expect("held in Postgres");
    let mut blocker = pool.begin().await.expect("blocker");
    sqlx::query("SELECT 1 FROM spend_counters WHERE subject_kind = 'org' FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .expect("lock");

    // Act: it settles while the lock is held; the lock goes once the writer
    // has stopped trying to write it directly.
    rig.sink
        .record(completed(&who, &id, admission, usage(40, 12)));
    let outage = Arc::clone(&rig.outage);
    let kept = within(GIVES_UP_WRITING_DIRECTLY, || {
        let outage = Arc::clone(&outage);
        async move { outage.health() == Health::Recovering }
    })
    .await;
    blocker.rollback().await.expect("release");
    let up = back_up(&outage).await;
    rig.finish().await;

    // Assert: kept for a later write and written, not given up; not
    // flagged as an outage, since there was none.
    assert!(kept.is_some(), "kept for a later write");
    assert!(up, "written once the lock went");
    let text = garmr::metrics::render(&metrics, &garmr::metrics::Gauges::default());
    assert!(text.contains("garmr_settlements_lost_total 0\n"), "{text}");
    assert!(text.contains("garmr_store_down_total 0\n"), "{text}");
    let settles: Vec<(i64, Vec<String>)> = sqlx::query_as(
        "SELECT tokens, flags FROM ledger_entries WHERE org_id = $1 AND kind = 'settle'",
    )
    .bind(acme.org)
    .fetch_all(&pool)
    .await
    .expect("settles");
    assert_eq!(settles, [(52, Vec::new())]);
    assert_eq!(org_spent(&pool, acme.org).await.1, 52, "the hold settled");
}

/// Long enough for the writer to pick a settlement up and be blocked in
/// its write before the test calls `finish`.
const WRITE_UNDER_WAY: Duration = Duration::from_millis(150);

#[sqlx::test]
async fn a_write_already_under_way_sees_a_shutdown_shorter_than_its_limit(pool: PgPool) {
    // Arrange: a strict hold in Postgres; another session holds the org
    // counter's lock, so the settlement's write blocks. The write is under
    // way, with its own 500 ms limit, before shutdown begins.
    org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let metrics = Arc::new(garmr::metrics::Metrics::new(false));
    rig.outage.attach_metrics(Arc::clone(&metrics));
    let who = rig.identity(ALICE_KEY);
    let id = RequestId::generate();
    let admission = rig.admit(&who, &id).await.expect("held in Postgres");
    let mut blocker = pool.begin().await.expect("blocker");
    sqlx::query("SELECT 1 FROM spend_counters WHERE subject_kind = 'org' FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .expect("lock");
    rig.sink
        .record(completed(&who, &id, admission, usage(40, 12)));
    tokio::time::sleep(WRITE_UNDER_WAY).await;

    // Act: shut down with less time than the write under way has left.
    let started = std::time::Instant::now();
    drop(rig.sink);
    rig.writer.finish(Duration::from_millis(200)).await;
    let took = started.elapsed();
    blocker.rollback().await.expect("release");

    // Assert: the write was cut at the shutdown, not aborted with the
    // task, so its settlement is logged and counted as lost, and nothing
    // reached the ledger behind finish's back.
    assert!(took <= Duration::from_millis(300), "stopped in {took:?}");
    let text = garmr::metrics::render(&metrics, &garmr::metrics::Gauges::default());
    assert!(text.contains("garmr_settlements_lost_total 1\n"), "{text}");
    let settles: i64 =
        sqlx::query_scalar("SELECT count(*) FROM ledger_entries WHERE kind = 'settle'")
            .fetch_one(&pool)
            .await
            .expect("settles");
    assert_eq!(settles, 0, "the cut write rolled back");
}

#[sqlx::test]
async fn a_write_stuck_on_a_lock_at_shutdown_is_logged_as_lost_in_time(pool: PgPool) {
    // Arrange: a strict hold in Postgres, then another session holds the
    // org counter's lock, so its settlement's write blocks while the store
    // still answers. The write starts before shutdown, with its retries.
    org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let metrics = Arc::new(garmr::metrics::Metrics::new(false));
    rig.outage.attach_metrics(Arc::clone(&metrics));
    let who = rig.identity(ALICE_KEY);
    let id = RequestId::generate();
    let admission = rig.admit(&who, &id).await.expect("held in Postgres");
    let mut blocker = pool.begin().await.expect("blocker");
    sqlx::query("SELECT 1 FROM spend_counters WHERE subject_kind = 'org' FOR UPDATE")
        .execute(&mut *blocker)
        .await
        .expect("lock");
    rig.sink
        .record(completed(&who, &id, admission, usage(40, 12)));
    // Let the writer take the settlement and start its write: on the
    // test's current-thread runtime nothing else runs until this await.
    tokio::time::sleep(WRITE_UNDER_WAY).await;

    // Act: shut down with less time than the write's retries would take.
    let started = std::time::Instant::now();
    drop(rig.sink);
    rig.writer.finish(Duration::from_secs(2)).await;
    let took = started.elapsed();
    blocker.rollback().await.expect("release");

    // Assert: back within its time, and the settlement logged as lost
    // rather than dropped with an aborted task.
    assert!(took <= Duration::from_millis(2_100), "stopped in {took:?}");
    let text = garmr::metrics::render(&metrics, &garmr::metrics::Gauges::default());
    assert!(text.contains("garmr_settlements_lost_total 1\n"), "{text}");
}

#[sqlx::test]
async fn shutdown_while_replaying_stops_in_time_and_accounts_for_every_write(pool: PgPool) {
    // Arrange: a long buffer, and Postgres back.
    org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 1_000).await;
    let who = rig.identity(ALICE_KEY);
    rig.relay.unplug();
    for _ in 0..200 {
        rig.request(&who, usage(40, 12)).await.expect("admitted");
    }
    rig.relay.plug();
    let outage = Arc::clone(&rig.outage);
    let replaying = within(RECOVERY, || {
        let outage = Arc::clone(&outage);
        async move { outage.health() == Health::Recovering }
    })
    .await;

    // Act
    let started = std::time::Instant::now();
    drop(rig.sink);
    rig.writer.finish(Duration::from_millis(50)).await;
    let took = started.elapsed();

    // Assert: stopped within the deadline plus one write; nothing is left
    // buffered (each write was replayed or logged as lost).
    assert!(replaying.is_some(), "the replay started");
    assert!(took < Duration::from_secs(3), "stopped in {took:?}");
    assert_eq!(outage.buffered(), 0);
}

#[sqlx::test]
async fn an_admission_from_memory_carries_what_is_left(pool: PgPool) {
    // Arrange: a team budget of $1 under a large org cap; one hold is taken
    // in Postgres before the outage.
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        1_000_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let team_budget = NewBudget {
        org_id: acme.org,
        target: BudgetTarget::Team(acme.team),
        period: Period::Daily,
        limit: BudgetLimit::new(Some(Micros::new(1_000_000)), None).expect("limit"),
        effective_from: None,
    };
    let mut admin_conn = conn(&pool).await;
    admin::create_budget(&mut admin_conn, &ctx(), team_budget)
        .await
        .expect("team budget");
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    let left = |admission: &Admission| admission.view.tightest_usd().map(|t| t.remaining.get());
    let before = rig
        .admit(&who, &RequestId::generate())
        .await
        .expect("held in Postgres");

    // Act: Postgres goes away.
    rig.relay.unplug();
    let during = rig
        .admit(&who, &RequestId::generate())
        .await
        .expect("admitted from memory");

    // Assert: memory counts the hold taken before the outage.
    let cost = before.held.get();
    assert!(during.during_outage);
    assert_eq!(left(&before), Some(1_000_000 - cost));
    assert_eq!(left(&during), Some(1_000_000 - 2 * cost));
}

#[sqlx::test]
async fn remaining_during_an_outage_comes_from_memory(pool: PgPool) {
    // Arrange: a $1 team budget; one hold taken before Postgres goes away.
    let acme = org(
        &pool,
        "acme",
        ALICE_KEY,
        1_000_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let team_budget = NewBudget {
        org_id: acme.org,
        target: BudgetTarget::Team(acme.team),
        period: Period::Daily,
        limit: BudgetLimit::new(Some(Micros::new(1_000_000)), None).expect("limit"),
        effective_from: None,
    };
    let mut admin_conn = conn(&pool).await;
    admin::create_budget(&mut admin_conn, &ctx(), team_budget)
        .await
        .expect("team budget");
    let rig = Rig::start(&pool, 64).await;
    let who = rig.identity(ALICE_KEY);
    let held = rig
        .admit(&who, &RequestId::generate())
        .await
        .expect("held in Postgres")
        .held
        .get();

    // Act
    rig.relay.unplug();
    let during = rig.gate.remaining(&who, UtcDateTime::now()).await;

    // Assert
    let left = during
        .expect("answered from memory")
        .tightest_usd()
        .map(|t| t.remaining.get());
    assert_eq!(left, Some(1_000_000 - held));
}

#[sqlx::test]
async fn losing_the_store_is_counted_once(pool: PgPool) {
    // Arrange
    org(
        &pool,
        "acme",
        ALICE_KEY,
        1_000_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let metrics = Arc::new(garmr::metrics::Metrics::new(false));
    rig.outage.attach_metrics(Arc::clone(&metrics));
    let who = rig.identity(ALICE_KEY);

    // Act: two requests after Postgres goes away.
    rig.relay.unplug();
    for _ in 0..2 {
        rig.admit(&who, &RequestId::generate())
            .await
            .expect("admitted from memory");
    }

    // Assert
    let stats = rig.outage.stats();
    let text = garmr::metrics::render(&metrics, &garmr::metrics::Gauges::default());
    assert!(text.contains("garmr_store_down_total 1\n"), "{text}");
    assert_eq!(stats.health, Health::Down);
    assert!(stats.unhealthy_for.is_some());
}

/// The refusal count for `reason` in a scrape of `metrics`.
fn refusals(metrics: &garmr::metrics::Metrics, reason: &str) -> String {
    let text = garmr::metrics::render(metrics, &garmr::metrics::Gauges::default());
    text.lines()
        .find(|line| {
            line.starts_with(&format!(
                "garmr_admission_refusals_total{{reason=\"{reason}\"}}"
            ))
        })
        .and_then(|line| line.rsplit(' ').next())
        .unwrap_or("missing")
        .to_owned()
}

#[sqlx::test]
async fn a_refusal_under_the_block_policy_is_counted_as_outage_block(pool: PgPool) {
    // Arrange
    org(
        &pool,
        "acme",
        ALICE_KEY,
        1_000_000_000,
        Enforcement::Strict,
        StoreUnavailable::Block,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let metrics = Arc::new(garmr::metrics::Metrics::new(false));
    rig.outage.attach_metrics(Arc::clone(&metrics));
    let who = rig.identity(ALICE_KEY);

    // Act
    rig.relay.unplug();
    let refused = rig.admit(&who, &RequestId::generate()).await;

    // Assert
    assert!(
        matches!(refused, Err(AdmitError::StoreUnavailable)),
        "{refused:?}"
    );
    assert_eq!(refusals(&metrics, "outage_block"), "1");
    assert_eq!(refusals(&metrics, "buffer_full"), "0");
}

#[sqlx::test]
async fn a_refusal_by_a_full_buffer_is_counted_as_buffer_full(pool: PgPool) {
    // Arrange: room for one strict request's hold and settlement.
    org(
        &pool,
        "acme",
        ALICE_KEY,
        100_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    let rig = Rig::start(&pool, 3).await;
    let metrics = Arc::new(garmr::metrics::Metrics::new(false));
    rig.outage.attach_metrics(Arc::clone(&metrics));
    let who = rig.identity(ALICE_KEY);
    rig.relay.unplug();

    // Act
    let first = rig.admit(&who, &RequestId::generate()).await;
    let second = rig.admit(&who, &RequestId::generate()).await;

    // Assert
    assert!(first.is_ok(), "{first:?}");
    assert!(
        matches!(second, Err(AdmitError::StoreUnavailable)),
        "{second:?}"
    );
    assert_eq!(refusals(&metrics, "buffer_full"), "1");
    assert_eq!(refusals(&metrics, "outage_block"), "0");
}

#[sqlx::test]
async fn a_preview_during_an_outage_is_judged_from_memory_under_allow_and_refused_under_block(
    pool: PgPool,
) {
    // Arrange: one org per outage policy; Postgres goes away.
    let blocks_key = "sk-garmr-test-outage-preview-blocks";
    org(
        &pool,
        "allows",
        ALICE_KEY,
        1_000_000_000,
        Enforcement::Strict,
        StoreUnavailable::Allow,
    )
    .await;
    org(
        &pool,
        "blocks",
        blocks_key,
        1_000_000_000,
        Enforcement::Strict,
        StoreUnavailable::Block,
    )
    .await;
    let rig = Rig::start(&pool, 64).await;
    let allows = rig.identity(ALICE_KEY);
    let blocks = rig.identity(blocks_key);
    rig.relay.unplug();
    let facts = AdmitFacts::from(RequestFacts::parse(BODY.as_bytes()).expect("facts"));
    let preview = |who: Arc<Identity>, reads: Arc<tokio::sync::Semaphore>| {
        let facts = facts.clone();
        let gate = &rig.gate;
        async move {
            gate.preview(
                AdmitRequest {
                    forwarded: false,
                    alternates: &[],
                    request_id: &RequestId::generate(),
                    identity: &who,
                    provider: garmr::provider::ANTHROPIC,
                    facts: &facts,
                    body_len: BODY.len(),
                    started_at: UtcDateTime::now(),
                },
                &reads,
            )
            .await
        }
    };

    // Act: the first finds the store gone and marks it down; the second,
    // with no read permit, must not need one.
    let allowed = preview(
        Arc::clone(&allows),
        Arc::new(tokio::sync::Semaphore::new(1)),
    )
    .await;
    let blocked = preview(blocks, Arc::new(tokio::sync::Semaphore::new(0))).await;
    let allowed_again = preview(allows, Arc::new(tokio::sync::Semaphore::new(0))).await;

    // Assert
    let allowed = allowed.expect("judged from memory");
    assert_eq!(allowed.refused, None);
    assert!(allowed.admission.during_outage);
    assert_eq!(blocked.err(), Some(AdmitError::StoreUnavailable));
    assert!(allowed_again.expect("from memory").admission.during_outage);
    assert_eq!(rig.outage.health(), Health::Down);
}
