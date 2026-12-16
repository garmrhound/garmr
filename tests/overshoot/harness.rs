//! The real gateway (router, Postgres gate, ledger writer) on the production
//! defaults, a fake Anthropic, a concurrent sender and the checks every
//! scenario shares.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
};
use futures_util::future::BoxFuture;
use garmr::{
    AppState,
    budget::{
        Admission, AdmitError, AdmitRequest, BudgetGate, BudgetView, DEFAULT_SERVER_TOOL_USES,
    },
    build_app,
    config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV},
    control::ControlCache,
    identity::Identity,
    metrics::{Gauges, Metrics, render},
    pricing::Catalog,
    provider::Upstream,
    store::{
        LedgerWriter, Outage, PgBudgetGate, PgStore, ResyncHandle, SpendResync, TwoZone, ledger,
    },
};
use http_body_util::BodyExt;
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use tokio::{sync::Semaphore, task::JoinSet};
use tower::ServiceExt;
use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

/// Opus 5.5: $4 in, $20 out per million. Its fast and US multipliers make
/// the estimate's dearest rates $17.60 in (the 1h cache-write rate) and $44
/// out, which an upstream answer can match exactly.
pub const MODEL: &str = "claude-opus-5-5";
pub const MAX_TOKENS: u64 = 1_000;
/// Body size; the estimate counts bytes ÷ 3 as input tokens.
const BODY_BYTES: usize = 3_000;
/// How long `finish` gives the writer. Far more than it needs: `finish`
/// returns once everything is written, and a deadline the writer misses
/// loses settlements (logged), which would fail the scenario for the
/// harness's sake. A store marked down under load replays its buffer one
/// write at a time, which takes most of a minute on a 2-CPU runner.
const FLUSH_WITHIN: Duration = Duration::from_secs(300);
/// How often the settlement queue's depth is sampled.
const QUEUE_SAMPLE_EVERY: Duration = Duration::from_millis(1);

/// One load scenario at a time. Each `#[sqlx::test]` runs the whole gateway
/// (200 requests at once, the writer, sqlx's tasks) on one current-thread
/// runtime of a debug build; two at once on a 2-CPU runner, sharing it with
/// Postgres, starve each other past the production timeouts (2 s for a
/// connection, 250 ms for a reservation), and those 503s say nothing about
/// budgets. Every test in this binary takes it first. Tokio's mutex, not
/// std's: it is held across awaits, and each test waits on its own runtime.
static LOAD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Waits for the other scenarios to finish; held until dropped (a test
/// that panics drops it as it unwinds).
pub async fn one_at_a_time() -> tokio::sync::MutexGuard<'static, ()> {
    LOAD.lock().await
}

/// A Messages body the estimate sizes at 1,000 input and 1,000 output tokens.
pub fn body() -> String {
    let head = format!(
        r#"{{"model":"{MODEL}","max_tokens":{MAX_TOKENS},"messages":[{{"role":"user","content":""#
    );
    let tail = r#""}]}"#;
    let pad = BODY_BYTES - head.len() - tail.len();
    format!("{head}{}{tail}", "x".repeat(pad))
}

/// The input tokens the estimate assumes for [`body`].
pub fn estimated_input() -> u64 {
    u64::try_from(BODY_BYTES).expect("small").div_ceil(3)
}

/// What the fake Anthropic answers.
#[derive(Debug, Clone, Copy)]
pub enum Answer {
    /// Usage at `percent` of the estimated input and all of `max_tokens`,
    /// all input written to the 1h cache, US-only and fast: the dearest
    /// rates, so at 100% it costs exactly the reservation.
    Usage { percent: u64 },
    /// A complete reply with no usage at all.
    NoUsage,
    /// A stream cut short: input reported, then no end.
    Truncated,
}

fn json_usage(input: u64) -> serde_json::Value {
    serde_json::json!({
        "input_tokens": 0,
        "cache_creation_input_tokens": input,
        "cache_creation": {"ephemeral_5m_input_tokens": 0, "ephemeral_1h_input_tokens": input},
        "output_tokens": MAX_TOKENS,
        "inference_geo": "us",
        "speed": "fast",
    })
}

fn truncated_stream() -> String {
    let start = serde_json::json!({
        "type": "message_start",
        "message": {"type": "message", "model": MODEL, "usage": {"input_tokens": 10}},
    });
    let delta = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": {"type": "text_delta", "text": "Hi"},
    });
    format!("event: message_start\ndata: {start}\n\nevent: content_block_delta\ndata: {delta}\n\n")
}

fn response(answer: Answer) -> ResponseTemplate {
    let ok = ResponseTemplate::new(200).insert_header("request-id", "req_011CUpstream");
    let message = |usage: Option<serde_json::Value>| {
        let mut message = serde_json::json!({"type": "message", "model": MODEL, "content": []});
        if let Some(usage) = usage {
            message["usage"] = usage;
        }
        message
    };
    match answer {
        Answer::Usage { percent } => {
            ok.set_body_json(message(Some(json_usage(estimated_input() * percent / 100))))
        }
        Answer::NoUsage => ok.set_body_json(message(None)),
        Answer::Truncated => ok.set_body_raw(truncated_stream(), "text/event-stream"),
    }
}

/// A fake Anthropic that always gives `answer`.
pub async fn anthropic(answer: Answer) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(response(answer))
        .mount(&server)
        .await;
    server
}

/// The gateway config, with every `[database]` setting at its default.
pub fn config(upstream: &str) -> Config {
    config_with(upstream, "")
}

/// The gateway config with `database` as the body of its `[database]`
/// table.
pub fn config_with(upstream: &str, database: &str) -> Config {
    let source = format!(
        "[server]\nlisten_addr = \"127.0.0.1:0\"\n[upstream]\nbase_url = \"{upstream}\"\n\
         [database]\n{database}\n"
    );
    Config::parse(&source, |name| match name {
        ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".into()),
        DATABASE_URL_ENV => Some("postgres://localhost/unused".into()),
        _ => None,
    })
    .expect("config")
}

/// A pool sized as `main` sizes it from `config`.
pub async fn pool(options: PgPoolOptions, connect: PgConnectOptions, config: &Config) -> PgPool {
    options
        .max_connections(config.database().expect("durable").max_connections)
        .acquire_timeout(config.database().expect("durable").connect_timeout)
        .connect_with(connect)
        .await
        .expect("pool")
}

/// How long each admission took, from the gate's point of view.
#[derive(Default)]
pub struct Timings(Mutex<Vec<Duration>>);

impl Timings {
    pub fn all(&self) -> Vec<Duration> {
        self.0.lock().expect("timings").clone()
    }

    fn clear(&self) {
        self.0.lock().expect("timings").clear();
    }
}

/// The Postgres gate, timed.
struct TimedGate {
    inner: PgBudgetGate,
    timings: Arc<Timings>,
}

impl BudgetGate for TimedGate {
    fn admit<'a>(
        &'a self,
        request: AdmitRequest<'a>,
    ) -> BoxFuture<'a, Result<Admission, AdmitError>> {
        Box::pin(async move {
            let started = Instant::now();
            let decided = self.inner.admit(request).await;
            self.timings
                .0
                .lock()
                .expect("timings")
                .push(started.elapsed());
            decided
        })
    }

    fn remaining<'a>(
        &'a self,
        identity: &'a Identity,
        at: time::UtcDateTime,
    ) -> BoxFuture<'a, Result<BudgetView, AdmitError>> {
        self.inner.remaining(identity, at)
    }

    fn preview<'a>(
        &'a self,
        request: AdmitRequest<'a>,
        database_reads: &'a tokio::sync::Semaphore,
    ) -> BoxFuture<'a, Result<garmr::budget::Preview, AdmitError>> {
        self.inner.preview(request, database_reads)
    }

    fn price(
        &self,
        request: &garmr::budget::AdmitRequest<'_>,
    ) -> Result<Option<garmr::money::Micros>, AdmitError> {
        self.inner.price(request)
    }

    fn remaining_in_memory(
        &self,
        identity: &Identity,
        at: time::UtcDateTime,
    ) -> Option<Result<garmr::budget::MemoryRead, AdmitError>> {
        self.inner.remaining_in_memory(identity, at)
    }
}

/// The gateway as `main` builds it, minus the listeners and the refresher.
pub struct Gateway {
    pub app: Router,
    pub admits: Arc<Timings>,
    writer: LedgerWriter,
    /// What the gate, sink and writer counted: store losses, lost
    /// settlements.
    metrics: Arc<Metrics>,
    /// Strict's far zone and the resync that keeps it, with
    /// `[database] two_zone_strict`.
    two_zone: Option<(Arc<TwoZone>, ResyncHandle)>,
}

/// How long [`Gateway::open_far_zone`] waits for the first admission from
/// memory: two resync intervals, then a claim, at the 1 s default.
const FAR_ZONE_OPENS_WITHIN: Duration = Duration::from_secs(15);

/// What the gateway's shutdown found.
pub struct Finished {
    /// How long the writer still needed.
    pub took: Duration,
    /// Times the store was marked down during the run.
    pub store_downs: u64,
    /// Settlements given up (each also logged by the gateway).
    pub settlements_lost: u64,
}

impl Gateway {
    /// Build it after the tenants and budgets exist: the snapshot is loaded
    /// once.
    pub async fn start(pool: &PgPool, config: &Config) -> Self {
        // `RUST_LOG=garmr=warn` shows what the gateway logs.
        let _ = tracing_subscriber::fmt()
            .with_test_writer()
            .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
            .try_init();
        let store = PgStore::from_pool(pool.clone());
        let catalog = Arc::new(Catalog::built_in().expect("catalog"));
        let snapshot = store.load_snapshot(&catalog).await.expect("snapshot");
        let cache = Arc::new(ControlCache::new(snapshot));
        let outage = Outage::load(
            &store,
            config.database().expect("durable").outage_buffer_entries,
        )
        .await
        .expect("outage state");
        let metrics = Arc::new(Metrics::new(false));
        outage.attach_metrics(Arc::clone(&metrics));
        let admits = Arc::new(Timings::default());
        let database = config.database().expect("durable");
        let inner = PgBudgetGate::new(
            store.clone(),
            Arc::clone(&cache),
            DEFAULT_SERVER_TOOL_USES,
            database.reserve_timeout,
            Arc::clone(&outage),
        );
        // As `main` does: the resync keeps the far zone's claims.
        let (inner, two_zone) = if database.two_zone_strict {
            let two_zone = TwoZone::new(database.spend_resync_interval);
            let resync =
                SpendResync::new(&store, Arc::clone(&outage), database.spend_resync_interval)
                    .with_two_zone(Arc::clone(&two_zone), Arc::clone(&cache))
                    .expect("one reload hook")
                    .spawn();
            (
                inner
                    .with_two_zone(Arc::clone(&two_zone))
                    .expect("one far zone"),
                Some((two_zone, resync)),
            )
        } else {
            (inner, None)
        };
        let gate = TimedGate {
            inner,
            timings: Arc::clone(&admits),
        };
        let (sink, writer) = ledger(
            store,
            config.database().expect("durable").settle_queue_entries,
            outage,
        );
        let upstream = Upstream::new(config.upstream.as_ref().unwrap()).expect("upstream");
        let state = AppState::new(cache, upstream, Arc::new(gate))
            .expect("state")
            .with_usage_sink(Arc::new(sink));
        Self {
            app: build_app(state),
            admits,
            writer,
            metrics,
            two_zone,
        }
    }

    /// Hard-cap requests admitted from memory so far (0 without a far zone).
    pub fn far_zone_admissions(&self) -> u64 {
        self.two_zone
            .as_ref()
            .map_or(0, |(two_zone, _)| two_zone.stats().admitted_total)
    }

    /// With a far zone, sends one request at a time on `keys` until one is
    /// admitted from memory, so a measurement starts with the far zone open
    /// rather than in a new gateway's first intervals; then forgets those
    /// requests' admission times. Without one, does nothing.
    pub async fn open_far_zone(&self, keys: &[String]) {
        if self.two_zone.is_none() {
            return;
        }
        let deadline = Instant::now() + FAR_ZONE_OPENS_WITHIN;
        while self.far_zone_admissions() == 0 {
            assert!(Instant::now() < deadline, "the far zone never opened");
            self.send(keys, 1, 1, Client::Once).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        self.admits.clear();
    }

    /// Sends `total` requests, at most `concurrency` at a time, using the
    /// keys in turn, while sampling the settlement queue's depth. `client`
    /// says whether a retryable 503 is retried.
    pub async fn send(
        &self,
        keys: &[String],
        total: usize,
        concurrency: usize,
        client: Client,
    ) -> Run {
        let started = Instant::now();
        let sending = send_all(&self.app, keys, total, concurrency, client);
        tokio::pin!(sending);
        let mut deepest_queue = 0;
        let replies = loop {
            tokio::select! {
                replies = &mut sending => break replies,
                () = tokio::time::sleep(QUEUE_SAMPLE_EVERY) => {
                    deepest_queue = deepest_queue.max(self.writer.queued());
                }
            }
        };
        Run {
            replies,
            took: started.elapsed(),
            deepest_queue,
        }
    }

    /// Drops the router and writes every queued settlement, as shutdown
    /// does.
    pub async fn finish(self) -> Finished {
        let Self {
            app,
            writer,
            metrics,
            ..
        } = self;
        drop(app);
        let started = Instant::now();
        writer.finish(FLUSH_WITHIN).await;
        Finished {
            took: started.elapsed(),
            store_downs: counted(&metrics, "garmr_store_down_total"),
            settlements_lost: counted(&metrics, "garmr_settlements_lost_total"),
        }
    }
}

/// The value of the unlabelled counter `name` in a scrape of `metrics`.
fn counted(metrics: &Metrics, name: &str) -> u64 {
    let text = render(metrics, &Gauges::default());
    let prefix = format!("{name} ");
    text.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no {name} in the scrape:\n{text}"))
}

/// How a sender treats a `503` the gateway says to retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Client {
    /// Takes the first answer: what the capacity tables count.
    Once,
    /// Retries as Anthropic's SDKs do: a `503` with `x-should-retry: true`,
    /// after its `retry-after`, a few times. Busy answers are capacity, not
    /// budgets, and Garmr promises them only as retryable.
    LikeAnSdk,
}

/// Tries per request under [`Client::LikeAnSdk`]: SDKs default to 2
/// retries; a few more ride out a cold pool on a starved runner.
const SDK_ATTEMPTS: usize = 5;
/// The wait before a retry when the answer names none.
const SDK_BACKOFF: Duration = Duration::from_millis(500);
/// The longest `retry-after` an SDK honours.
const SDK_MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

/// One request's outcome.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: StatusCode,
    /// `error.type` from an error body.
    pub error_type: Option<String>,
    /// `error.garmr.request_id` from an error body: the ledger's ID for the
    /// attempt.
    pub request_id: Option<String>,
    /// `error.garmr.reason` from an error body: which refusal or 503 it was.
    pub reason: Option<String>,
    /// `x-should-retry`, if sent.
    pub should_retry: Option<String>,
    /// `retry-after`, if sent and a whole number of seconds.
    retry_after: Option<Duration>,
    /// From the first attempt to this answer.
    pub took: Duration,
    /// The retryable `503`s answered before this one, oldest first.
    pub busy: Vec<Reply>,
}

impl Reply {
    /// A `503` the gateway says to retry.
    pub fn retryable(&self) -> bool {
        self.status == StatusCode::SERVICE_UNAVAILABLE
            && self.should_retry.as_deref() == Some("true")
    }
}

pub struct Run {
    pub replies: Vec<Reply>,
    pub took: Duration,
    pub deepest_queue: usize,
}

impl Run {
    /// Final answers with `status`.
    pub fn count(&self, status: StatusCode) -> usize {
        self.replies.iter().filter(|r| r.status == status).count()
    }

    pub fn latencies(&self) -> Vec<Duration> {
        self.replies.iter().map(|r| r.took).collect()
    }

    /// Final answers that were not `200`, at most `limit` of them: what a
    /// failed "every request admitted" assertion prints, so a flake says
    /// which status, error type and reason it was.
    pub fn not_ok(&self, limit: usize) -> Vec<&Reply> {
        self.replies
            .iter()
            .filter(|r| r.status != StatusCode::OK)
            .take(limit)
            .collect()
    }

    /// Every busy answer that was retried.
    pub fn busy(&self) -> impl Iterator<Item = &Reply> {
        self.replies.iter().flat_map(|r| &r.busy)
    }

    /// Requests whose first answer was a retryable `503`: what a client
    /// that doesn't retry would have seen fail.
    pub fn busy_first_time(&self) -> usize {
        self.replies
            .iter()
            .filter(|r| !r.busy.is_empty() || r.retryable())
            .count()
    }

    /// Every attempt answered with a `503`, retried or final.
    fn unavailable(&self) -> impl Iterator<Item = &Reply> {
        self.busy().chain(
            self.replies
                .iter()
                .filter(|r| r.status == StatusCode::SERVICE_UNAVAILABLE),
        )
    }

    /// Checks that every busy answer was one an SDK retries: a `503`
    /// `api_error` with `x-should-retry: true`.
    pub fn assert_busy_is_retryable(&self) {
        for busy in self.busy() {
            assert!(busy.retryable(), "{busy:?}");
            assert_eq!(busy.error_type.as_deref(), Some("api_error"), "{busy:?}");
        }
    }
}

/// One attempt.
pub async fn send_one(app: &Router, key: &str) -> Reply {
    let request = Request::post("/v1/messages")
        .header("x-api-key", key)
        .header("content-type", "application/json")
        .body(Body::from(body()))
        .expect("request");
    let started = Instant::now();
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let should_retry = header(&response, "x-should-retry");
    let retry_after = header(&response, "retry-after")
        .and_then(|v| v.parse().ok())
        .map(Duration::from_secs);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let error = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .map(|v| v["error"].clone());
    let text = |pointer: &str| {
        error
            .as_ref()
            .and_then(|e| e.pointer(pointer))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    Reply {
        status,
        error_type: text("/type"),
        request_id: text("/garmr/request_id"),
        reason: text("/garmr/reason"),
        should_retry,
        retry_after,
        took: started.elapsed(),
        busy: Vec::new(),
    }
}

fn header(response: &axum::response::Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .map(|v| v.to_str().unwrap_or("?").to_owned())
}

/// One request, retried as `client` does.
pub async fn send_as(app: &Router, key: &str, client: Client) -> Reply {
    let started = Instant::now();
    let mut busy = Vec::new();
    loop {
        let reply = send_one(app, key).await;
        let tries_left = client == Client::LikeAnSdk && busy.len() + 1 < SDK_ATTEMPTS;
        if !(reply.retryable() && tries_left) {
            return Reply {
                took: started.elapsed(),
                busy,
                ..reply
            };
        }
        let wait = reply
            .retry_after
            .filter(|after| *after <= SDK_MAX_RETRY_AFTER)
            .unwrap_or(SDK_BACKOFF);
        busy.push(reply);
        tokio::time::sleep(wait).await;
    }
}

async fn send_all(
    app: &Router,
    keys: &[String],
    total: usize,
    concurrency: usize,
    client: Client,
) -> Vec<Reply> {
    let permits = Arc::new(Semaphore::new(concurrency));
    let mut tasks = JoinSet::new();
    for i in 0..total {
        let app = app.clone();
        let key = keys[i % keys.len()].clone();
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await.expect("semaphore");
            send_as(&app, &key, client).await
        });
    }
    tasks.join_all().await
}

/// The `p`th percentile (0–100) of `samples`, nearest-rank.
pub fn percentile(samples: &[Duration], p: usize) -> Duration {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let rank = (p * sorted.len()).div_ceil(100).max(1);
    sorted[rank - 1]
}

/// Counters that don't equal what the ledger says: each request's settle
/// (or its reserve, if unsettled), summed per subject and period. A counter
/// at zero with no entries is fine.
pub async fn mismatched_counters(pool: &PgPool) -> i64 {
    sqlx::query_scalar(
        "WITH charge AS (
             SELECT r.org_id, r.team_id, r.membership_id, r.key_id, r.started_at,
                    COALESCE(s.amount_micros, r.amount_micros) AS micros,
                    COALESCE(s.tokens, r.tokens) AS tokens
             FROM ledger_entries r
             LEFT JOIN ledger_entries s ON s.request_id = r.request_id AND s.kind = 'settle'
             WHERE r.kind = 'reserve'),
         subject AS (
             SELECT 'org' AS kind, org_id AS id, started_at, micros, tokens FROM charge
             UNION ALL SELECT 'team', team_id, started_at, micros, tokens FROM charge
             UNION ALL SELECT 'membership', membership_id, started_at, micros, tokens FROM charge
             UNION ALL SELECT 'key', key_id, started_at, micros, tokens FROM charge),
         expected AS (
             SELECT s.kind, s.id, p.period,
                    date_trunc(p.unit, s.started_at AT TIME ZONE 'UTC')::date AS start,
                    sum(s.micros) AS micros, sum(s.tokens) AS tokens
             FROM subject s
             CROSS JOIN (VALUES ('daily', 'day'), ('weekly', 'week'), ('monthly', 'month'))
                 AS p(period, unit)
             GROUP BY 1, 2, 3, 4)
         SELECT count(*)
         FROM expected e
         FULL JOIN spend_counters c
           ON (c.subject_kind, c.subject_id, c.period, c.period_start)
            = (e.kind, e.id, e.period, e.start)
         WHERE COALESCE(e.micros, 0) <> COALESCE(c.spent_micros, 0)
            OR COALESCE(e.tokens, 0) <> COALESCE(c.spent_tokens, 0)",
    )
    .fetch_one(pool)
    .await
    .expect("reconcile")
}

/// Checks what Garmr promises about settlement: every admitted request
/// settled exactly once, and a hold with no settlement only for an attempt
/// answered `503`: a reservation whose commit outcome stayed unknown, so
/// its hold stands, counted at the estimate, for the planned cleanup job.
pub async fn assert_settled(pool: &PgPool, run: &Run) {
    let admitted = i64::try_from(run.count(StatusCode::OK)).expect("small");
    let settles = scalar(
        pool,
        "SELECT count(*) FROM ledger_entries WHERE kind = 'settle'",
    )
    .await;
    assert_eq!(
        settles, admitted,
        "every admitted request settled; none lost"
    );
    let unsettled: Vec<String> = sqlx::query_scalar(
        "SELECT r.request_id FROM ledger_entries r
         WHERE r.kind = 'reserve' AND NOT EXISTS (
             SELECT 1 FROM ledger_entries s
             WHERE s.request_id = r.request_id AND s.kind = 'settle')",
    )
    .fetch_all(pool)
    .await
    .expect("unsettled holds");
    let refused: HashSet<&str> = run
        .unavailable()
        .filter_map(|reply| reply.request_id.as_deref())
        .collect();
    for id in &unsettled {
        assert!(
            refused.contains(id.as_str()),
            "{id} holds with no settle, but was never answered 503"
        );
    }
    if !unsettled.is_empty() {
        eprintln!(
            "[overshoot]   {} holds stand with no settle: 503s whose commit outcome was unknown",
            unsettled.len()
        );
    }
}

pub async fn scalar(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("scalar")
}
