//! The real gateway (router, Postgres gate, ledger writer) on the production
//! defaults, a fake Anthropic, a concurrent sender and the checks every
//! scenario shares.

use std::{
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
    pricing::Catalog,
    provider::Upstream,
    store::{LedgerWriter, Outage, PgBudgetGate, PgStore, ledger},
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
/// How long `finish` gives the writer.
const FLUSH_WITHIN: Duration = Duration::from_secs(30);
/// How often the settlement queue's depth is sampled.
const QUEUE_SAMPLE_EVERY: Duration = Duration::from_millis(1);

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
}

/// The gateway as `main` builds it, minus the listeners and the refresher.
pub struct Gateway {
    pub app: Router,
    pub admits: Arc<Timings>,
    writer: LedgerWriter,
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
        let admits = Arc::new(Timings::default());
        let gate = TimedGate {
            inner: PgBudgetGate::new(
                store.clone(),
                Arc::clone(&cache),
                DEFAULT_SERVER_TOOL_USES,
                config.database().expect("durable").reserve_timeout,
                Arc::clone(&outage),
            ),
            timings: Arc::clone(&admits),
        };
        let (sink, writer) = ledger(
            store,
            config.database().expect("durable").settle_queue_entries,
            outage,
        );
        let upstream =
            Arc::new(Upstream::new(config.upstream.as_ref().unwrap()).expect("upstream"));
        let state = AppState::new(cache, upstream, Arc::new(gate))
            .expect("state")
            .with_usage_sink(Arc::new(sink));
        Self {
            app: build_app(state),
            admits,
            writer,
        }
    }

    /// Sends `total` requests, at most `concurrency` at a time, using the
    /// keys in turn, while sampling the settlement queue's depth.
    pub async fn send(&self, keys: &[String], total: usize, concurrency: usize) -> Run {
        let started = Instant::now();
        let sending = send_all(&self.app, keys, total, concurrency);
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
    /// does. Returns how long the writer still needed.
    pub async fn finish(self) -> Duration {
        let Self { app, writer, .. } = self;
        drop(app);
        let started = Instant::now();
        writer.finish(FLUSH_WITHIN).await;
        started.elapsed()
    }
}

/// One request's outcome.
#[derive(Debug, Clone)]
pub struct Reply {
    pub status: StatusCode,
    /// `error.type` from an error body.
    pub error_type: Option<String>,
    /// `x-should-retry`, if sent.
    pub should_retry: Option<String>,
    pub took: Duration,
}

pub struct Run {
    pub replies: Vec<Reply>,
    pub took: Duration,
    pub deepest_queue: usize,
}

impl Run {
    pub fn count(&self, status: StatusCode) -> usize {
        self.replies.iter().filter(|r| r.status == status).count()
    }

    pub fn latencies(&self) -> Vec<Duration> {
        self.replies.iter().map(|r| r.took).collect()
    }
}

pub async fn send_one(app: &Router, key: &str) -> Reply {
    let request = Request::post("/v1/messages")
        .header("x-api-key", key)
        .header("content-type", "application/json")
        .body(Body::from(body()))
        .expect("request");
    let started = Instant::now();
    let response = app.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let should_retry = response
        .headers()
        .get("x-should-retry")
        .map(|v| v.to_str().unwrap_or("?").to_owned());
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let error_type = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .and_then(|v| v["error"]["type"].as_str().map(str::to_owned));
    Reply {
        status,
        error_type,
        should_retry,
        took: started.elapsed(),
    }
}

async fn send_all(app: &Router, keys: &[String], total: usize, concurrency: usize) -> Vec<Reply> {
    let permits = Arc::new(Semaphore::new(concurrency));
    let mut tasks = JoinSet::new();
    for i in 0..total {
        let app = app.clone();
        let key = keys[i % keys.len()].clone();
        let permits = Arc::clone(&permits);
        tasks.spawn(async move {
            let _permit = permits.acquire_owned().await.expect("semaphore");
            send_one(&app, &key).await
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
             SELECT r.org_id, r.team_id, r.membership_id, r.started_at,
                    COALESCE(s.amount_micros, r.amount_micros) AS micros,
                    COALESCE(s.tokens, r.tokens) AS tokens
             FROM ledger_entries r
             LEFT JOIN ledger_entries s ON s.request_id = r.request_id AND s.kind = 'settle'
             WHERE r.kind = 'reserve'),
         subject AS (
             SELECT 'org' AS kind, org_id AS id, started_at, micros, tokens FROM charge
             UNION ALL SELECT 'team', team_id, started_at, micros, tokens FROM charge
             UNION ALL SELECT 'membership', membership_id, started_at, micros, tokens FROM charge),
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

pub async fn scalar(pool: &PgPool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(pool)
        .await
        .expect("scalar")
}
