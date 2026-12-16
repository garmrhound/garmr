//! The decision store (5a slice 5): each request's per-phase decisions,
//! kept in `request_decisions` for `GET /admin/v1/requests/{id}`.
//!
//! Best-effort by design (Product's conditions on decision
//! engineering-20261209-decision-lookup-store): [`DecisionSink`], the
//! outbox's last consumer, only `try_send`s into a bounded queue of its
//! own, and one writer task on a one-connection pool of its own inserts
//! what arrives within [`LINGER`] of the first, up to [`BATCH`] rows in
//! one statement, committed without waiting for the WAL flush. Nothing here
//! shares the ledger's queue, pool, connection or transaction, so a slow or
//! failing insert can never delay, roll back or reorder a settlement. A full
//! queue or a failed insert drops those rows and counts them
//! (`garmr_decision_records_dropped_total`); nothing retries or buffers
//! through an outage, so a row can be missing. At shutdown
//! [`DecisionWriter::finish`] writes what is queued without lingering,
//! within the time `main` gives it (beside the ledger's flush, never ahead
//! of it); what it can't write by then is dropped and counted.
//!
//! [`DecisionExpiry`] deletes rows older than `[database]
//! decision_retention_days` once a minute, on a connection of its own, in
//! batches of at most [`EXPIRY_BATCH`] for at most [`EXPIRY_PASS_LIMIT`] a
//! pass, split between replicas, only while the store is up;
//! `garmr_decision_records_expired_total` counts them. Its retention is a
//! [`NonZeroU32`], so there is no pass at 0: retention 0 stores no new
//! records and deletes none, and a gateway set to 0 never deletes another
//! replica's rows. Rows already stored stay until a gateway with retention
//! above 0 expires them, or until an operator clears the table
//! (`TRUNCATE request_decisions`).

use std::{num::NonZeroU32, sync::Arc, time::Duration};

use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions},
};
use time::format_description::well_known::Rfc3339;
use tokio::{
    sync::{
        mpsc::{self, error::TrySendError},
        oneshot,
    },
    task::JoinHandle,
    time::Instant,
};

use super::{
    PgStore,
    outage::{Health, Outage},
};
use crate::{
    logging::LogThrottle,
    metrics::{DecisionDrop, Metrics},
    record::{
        DecisionRow,
        outbox::{Completed, Consumer},
    },
    request_id::RequestId,
};

/// Requests waiting to have their decisions written. Rows are a few
/// hundred bytes; past this the newest are dropped and counted.
pub const DECISION_QUEUE_ENTRIES: usize = 16_384;
/// The most requests written in one statement.
pub const BATCH: usize = 100;
/// How long one insert may take, server-side and client-side.
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long the writer waits after a request's decisions arrive for more
/// to share its statement (up to [`BATCH`]). Without it, under steady
/// load each request was its own insert and commit, and slice 5's bench
/// (2026-12-10) put the durable cells' p99 0.6 to 1.6 ms behind `main`. A
/// row is readable this much later; nothing waits on it. Tests set their
/// own through [`DecisionTiming`].
pub const LINGER: Duration = Duration::from_millis(50);
/// How long before `finish`'s end its last insert must stop, so the task
/// ends by itself rather than being aborted mid-statement.
const FINISH_MARGIN: Duration = Duration::from_millis(100);

/// The decision writer's waits. The default is production's; only tests
/// pass others.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecisionTiming {
    /// How long the writer gathers after a request's decisions arrive.
    pub linger: Duration,
}

impl Default for DecisionTiming {
    fn default() -> Self {
        Self { linger: LINGER }
    }
}
/// A request has a handful of phases; more than this is a bug, and is cut
/// rather than let one oversized row fail its whole batch.
const MAX_ROWS_PER_REQUEST: usize = 32;

/// One request's decisions, ready to insert.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    request_id: String,
    /// A JSON array, one object per phase.
    decisions: String,
}

/// The outbox's decision consumer: queues each request's decisions for the
/// writer, never waiting.
pub struct DecisionSink {
    queue: mpsc::Sender<Pending>,
    metrics: Option<Arc<Metrics>>,
}

impl DecisionSink {
    fn dropped(&self, reason: DecisionDrop) {
        if let Some(metrics) = &self.metrics {
            metrics.decisions_dropped(reason, 1);
        }
    }
}

impl Consumer for DecisionSink {
    fn name(&self) -> &'static str {
        "decisions"
    }

    fn consume(&self, event: &Completed) {
        let record = event.record();
        // A request no phase decided on (none today) has nothing to keep;
        // an ID not of the gateway's shape would fail its whole batch.
        if record.decisions.is_empty() || !RequestId::is_gateway_id(&record.request_id) {
            return;
        }
        let pending = Pending {
            request_id: record.request_id.clone(),
            decisions: to_json(&record.decisions),
        };
        match self.queue.try_send(pending) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => self.dropped(DecisionDrop::QueueFull),
            Err(TrySendError::Closed(_)) => {
                self.dropped(DecisionDrop::WriterStopped);
                if let Some(suppressed) = WRITER_STOPPED.allow() {
                    tracing::warn!(
                        suppressed,
                        "the decision writer has stopped: decision records are not stored"
                    );
                }
            }
        }
    }
}

/// The running writer. [`DecisionWriter::finish`] stops it after writing
/// what is queued; dropping it instead stops the task at once, and anything
/// still queued is lost (best-effort, as the lookup's documentation says).
#[derive(Debug)]
pub struct DecisionWriter {
    task: Option<JoinHandle<()>>,
    /// Tells the task to write what is queued, without lingering, by the
    /// instant it carries, then stop.
    stop: Option<oneshot::Sender<Instant>>,
}

impl DecisionWriter {
    /// Writes the decisions already queued, without lingering, and returns
    /// within `within` however the writer is doing. Its inserts stop a
    /// little before `within` ends; rows not written by then are dropped
    /// and counted (`writer_stopped`), and a writer still busy at `within`
    /// is aborted. `main` runs it beside the ledger's
    /// `LedgerWriter::finish`, with what is left of the shutdown deadline.
    pub async fn finish(mut self, within: Duration) {
        let hard = Instant::now() + within;
        let write_by = hard.checked_sub(FINISH_MARGIN).unwrap_or(hard);
        if let Some(stop) = self.stop.take() {
            // The task may already have ended (every sink dropped).
            let _ = stop.send(write_by);
        }
        let Some(task) = self.task.take() else {
            return;
        };
        let abort = task.abort_handle();
        match tokio::time::timeout_at(hard, task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::warn!(%error, "the decision writer failed"),
            Err(_) => {
                abort.abort();
                tracing::warn!(
                    "the decision writer didn't stop in time: its last decision records are not stored"
                );
            }
        }
    }
}

impl Drop for DecisionWriter {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// The decision store's sink and its writer, on a one-connection pool of
/// its own on `store`'s database. `queue` is the most requests waiting
/// ([`DECISION_QUEUE_ENTRIES`] in production).
#[must_use]
pub fn decision_store(
    store: &PgStore,
    queue: usize,
    metrics: Option<Arc<Metrics>>,
) -> (DecisionSink, DecisionWriter) {
    decision_store_with_timing(store, queue, metrics, DecisionTiming::default())
}

/// [`decision_store`] with its waits set (tests).
#[must_use]
pub fn decision_store_with_timing(
    store: &PgStore,
    queue: usize,
    metrics: Option<Arc<Metrics>>,
    timing: DecisionTiming,
) -> (DecisionSink, DecisionWriter) {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(WRITE_TIMEOUT)
        .connect_lazy_with(writer_options(store));
    let (sender, receiver) = mpsc::channel(queue.max(1));
    let (stop, stopped) = oneshot::channel();
    let task = tokio::spawn(write_loop(
        pool,
        receiver,
        stopped,
        metrics.clone(),
        timing.linger,
    ));
    (
        DecisionSink {
            queue: sender,
            metrics,
        },
        DecisionWriter {
            task: Some(task),
            stop: Some(stop),
        },
    )
}

/// The writer's session: its own statement timeout, and commits that
/// don't wait for the WAL flush. The rows are best-effort (a crash may lose
/// the last fraction of a second of them, which a dropped row already
/// allows), and the ledger's commits keep waiting for theirs.
fn writer_options(store: &PgStore) -> PgConnectOptions {
    let timeout_ms = WRITE_TIMEOUT.as_millis().to_string();
    (*store.pool().connect_options()).clone().options([
        ("statement_timeout", timeout_ms.as_str()),
        ("synchronous_commit", "off"),
    ])
}

/// How long one batch may take in all: the pool's acquire and the
/// statement are each bounded by `WRITE_TIMEOUT`.
const BATCH_BOUND: Duration = Duration::from_millis(4_500);

async fn write_loop(
    pool: PgPool,
    mut receiver: mpsc::Receiver<Pending>,
    mut stop: oneshot::Receiver<Instant>,
    metrics: Option<Arc<Metrics>>,
    linger: Duration,
) {
    let mut batch = Vec::with_capacity(BATCH);
    // Set by `finish`: write what is queued by then, without lingering.
    let mut write_by: Option<Instant> = None;
    loop {
        if write_by.is_none() {
            tokio::select! {
                biased;
                at = &mut stop => {
                    write_by = Some(at.unwrap_or_else(|_| Instant::now()));
                }
                first = receiver.recv() => match first {
                    Some(first) => batch.push(first),
                    None => return,
                },
            }
        }
        if write_by.is_none() {
            let linger = tokio::time::sleep(linger);
            tokio::pin!(linger);
            while batch.len() < BATCH {
                tokio::select! {
                    biased;
                    at = &mut stop, if write_by.is_none() => {
                        write_by = Some(at.unwrap_or_else(|_| Instant::now()));
                        break;
                    }
                    next = receiver.recv() => match next {
                        Some(next) => batch.push(next),
                        None => break,
                    },
                    () = &mut linger => break,
                }
            }
        }
        let bound = match write_by {
            None => BATCH_BOUND,
            Some(write_by) => {
                // Stopping: take what is queued now, never waiting for more.
                while batch.len() < BATCH {
                    match receiver.try_recv() {
                        Ok(next) => batch.push(next),
                        Err(_) => break,
                    }
                }
                if batch.is_empty() {
                    return;
                }
                let left = write_by.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    let mut lost = batch.len();
                    while receiver.try_recv().is_ok() {
                        lost += 1;
                    }
                    if let Some(metrics) = &metrics {
                        metrics.decisions_dropped(DecisionDrop::WriterStopped, lost);
                    }
                    tracing::warn!(
                        rows = lost,
                        "decision records not stored: out of time at shutdown"
                    );
                    return;
                }
                left.min(BATCH_BOUND)
            }
        };
        write(
            &pool,
            &batch,
            Instant::now() + bound,
            &mut stop,
            &mut write_by,
            metrics.as_ref(),
        )
        .await;
        batch.clear();
    }
}

/// Inserts `batch` by `until`, counting it as dropped if it fails. A stop
/// that arrives meanwhile (`finish`) shortens the wait to its `write_by`, so
/// the insert ends, and is counted, before `finish` would abort the task.
async fn write(
    pool: &PgPool,
    batch: &[Pending],
    until: Instant,
    stop: &mut oneshot::Receiver<Instant>,
    write_by: &mut Option<Instant>,
    metrics: Option<&Arc<Metrics>>,
) {
    let insert = insert(pool, batch);
    tokio::pin!(insert);
    let mut until = write_by.map_or(until, |write_by| until.min(write_by));
    let result = loop {
        tokio::select! {
            biased;
            at = &mut *stop, if write_by.is_none() => {
                let at = at.unwrap_or_else(|_| Instant::now());
                *write_by = Some(at);
                until = until.min(at);
            }
            result = tokio::time::timeout_at(until, &mut insert) => break result,
        }
    };
    let failed = match result {
        Ok(Ok(())) => false,
        Ok(Err(error)) => {
            if let Some(suppressed) = WRITE_FAILED.allow() {
                tracing::warn!(%error, rows = batch.len(), suppressed, "decision records not stored");
            }
            true
        }
        Err(_) => {
            if let Some(suppressed) = WRITE_FAILED.allow() {
                tracing::warn!(
                    rows = batch.len(),
                    suppressed,
                    "decision records not stored: timed out"
                );
            }
            true
        }
    };
    if failed && let Some(metrics) = metrics {
        metrics.decisions_dropped(DecisionDrop::WriteFailed, batch.len());
    }
}

/// One multi-row insert; a request already stored keeps its first row.
async fn insert(pool: &PgPool, batch: &[Pending]) -> Result<(), sqlx::Error> {
    let (ids, decisions): (Vec<&str>, Vec<&str>) = batch
        .iter()
        .map(|pending| (pending.request_id.as_str(), pending.decisions.as_str()))
        .unzip();
    sqlx::query(
        "INSERT INTO request_decisions (request_id, decisions)
         SELECT id, d::jsonb FROM unnest($1::text[], $2::text[]) AS t(id, d)
         ON CONFLICT (request_id) DO NOTHING",
    )
    .bind(&ids)
    .bind(&decisions)
    .execute(pool)
    .await
    .map(|_| ())
}

/// The rows as a JSON array, one object per phase, at most
/// [`MAX_ROWS_PER_REQUEST`].
fn to_json(rows: &[DecisionRow]) -> String {
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .take(MAX_ROWS_PER_REQUEST)
        .map(|row| {
            let mut value = serde_json::json!({
                "phase": row.phase,
                "outcome": row.outcome,
                "provider": row.provider,
                "reason": row.reason.map(|reason| reason.as_str()),
                "upstream_status": row.status,
                "alias": row.alias,
                "at": row.at.format(&Rfc3339).ok(),
            });
            // A callout's fields only on its own rows, so every other row
            // (and every row written before 5c) reads as it did.
            if let Some(fields) = value.as_object_mut() {
                if let Some(callout) = &row.callout {
                    fields.insert("callout".to_owned(), callout.as_str().into());
                }
                if let Some(reason) = &row.callout_reason {
                    fields.insert("callout_reason".to_owned(), reason.as_str().into());
                }
            }
            value
        })
        .collect();
    serde_json::Value::Array(rows).to_string()
}

/// The most rows one expiry statement deletes.
pub const EXPIRY_BATCH: i64 = 1_000;
/// How long one pass keeps deleting full batches; the rest wait a minute.
/// Replicas' passes split the rows (`SKIP LOCKED`), so the cluster keeps up
/// with more traffic as it grows.
pub const EXPIRY_PASS_LIMIT: Duration = Duration::from_secs(10);
/// One warn line a minute for each repeated failure.
static WRITE_FAILED: LogThrottle = LogThrottle::per(60);
static WRITER_STOPPED: LogThrottle = LogThrottle::per(60);
static EXPIRY_FAILED: LogThrottle = LogThrottle::per(60);
/// How often the expiry pass runs.
const EXPIRY_EVERY: Duration = Duration::from_secs(60);

/// Deletes decision rows past their retention: see the module's comment.
pub struct DecisionExpiry {
    pool: PgPool,
    outage: Arc<Outage>,
    retention_days: NonZeroU32,
    batch: i64,
    metrics: Option<Arc<Metrics>>,
}

impl DecisionExpiry {
    /// The pass for `store`'s database, on a one-connection pool of its own.
    #[must_use]
    pub fn new(store: &PgStore, outage: Arc<Outage>, retention_days: NonZeroU32) -> Self {
        let timeout_ms = (WRITE_TIMEOUT * 5).as_millis().to_string();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(WRITE_TIMEOUT)
            .connect_lazy_with(
                (*store.pool().connect_options())
                    .clone()
                    .options([("statement_timeout", timeout_ms.as_str())]),
            );
        Self {
            pool,
            outage,
            retention_days,
            batch: EXPIRY_BATCH,
            metrics: None,
        }
    }

    /// Counts what it deletes in `garmr_decision_records_expired_total`.
    #[must_use]
    pub fn with_metrics(self, metrics: Arc<Metrics>) -> Self {
        Self {
            metrics: Some(metrics),
            ..self
        }
    }

    /// Deletes at most `batch` rows per statement (tests pass smaller).
    #[must_use]
    pub fn with_batch(self, batch: i64) -> Self {
        Self {
            batch: batch.max(1),
            ..self
        }
    }

    /// One pass: full batches for up to [`EXPIRY_PASS_LIMIT`], stopping at
    /// the first statement that deletes less than a batch. Nothing while the store isn't up.
    /// Returns how many rows it deleted.
    ///
    /// # Errors
    /// The statement's error; rows deleted before it stay deleted and
    /// counted.
    pub async fn once(&self) -> Result<u64, sqlx::Error> {
        if self.outage.health() != Health::Up {
            return Ok(0);
        }
        let mut total = 0;
        let started = std::time::Instant::now();
        while started.elapsed() < EXPIRY_PASS_LIMIT {
            let deleted = sqlx::query(
                "DELETE FROM request_decisions WHERE ctid = ANY(ARRAY(
                     SELECT ctid FROM request_decisions
                     WHERE recorded_at < now() - make_interval(days => $1)
                     LIMIT $2 FOR UPDATE SKIP LOCKED))",
            )
            .bind(i32::try_from(self.retention_days.get()).unwrap_or(i32::MAX))
            .bind(self.batch)
            .execute(&self.pool)
            .await?
            .rows_affected();
            total += deleted;
            if let Some(metrics) = &self.metrics {
                metrics.decisions_expired(usize::try_from(deleted).unwrap_or(usize::MAX));
            }
            if i64::try_from(deleted).unwrap_or(i64::MAX) < self.batch {
                break;
            }
        }
        Ok(total)
    }

    /// Runs a pass every minute until the handle is dropped.
    #[must_use]
    pub fn spawn(self) -> DecisionExpiryHandle {
        let task = tokio::spawn(async move {
            let mut tick = tokio::time::interval(EXPIRY_EVERY);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if let Err(error) = self.once().await {
                    if let Some(metrics) = &self.metrics {
                        metrics.decision_expiry_failed();
                    }
                    if let Some(suppressed) = EXPIRY_FAILED.allow() {
                        tracing::warn!(%error, suppressed, "decision records expiry pass stopped short");
                    }
                }
            }
        });
        DecisionExpiryHandle { task }
    }
}

/// The running expiry pass. Dropping it stops the task.
#[derive(Debug)]
pub struct DecisionExpiryHandle {
    task: JoinHandle<()>,
}

impl Drop for DecisionExpiryHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ReasonCode;

    fn row(phase: &'static str) -> DecisionRow {
        DecisionRow {
            phase,
            outcome: "refused",
            provider: Some("openai".to_owned()),
            reason: Some(ReasonCode::BudgetExhausted),
            status: None,
            alias: Some("chat".to_owned()),
            callout: None,
            callout_reason: None,
            at: time::macros::utc_datetime!(2026-12-10 01:02:03.004),
        }
    }

    #[test]
    fn a_requests_decisions_become_one_json_array_in_order() {
        // Act
        let json = to_json(&[row("read"), row("admit")]);

        // Assert
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            value,
            serde_json::json!([
                {"phase": "read", "outcome": "refused", "provider": "openai",
                 "reason": "budget_exhausted", "upstream_status": null, "alias": "chat",
                 "at": "2026-12-10T01:02:03.004Z"},
                {"phase": "admit", "outcome": "refused", "provider": "openai",
                 "reason": "budget_exhausted", "upstream_status": null, "alias": "chat",
                 "at": "2026-12-10T01:02:03.004Z"},
            ])
        );
    }

    #[test]
    fn a_callout_s_row_names_the_entry_and_its_code_and_other_rows_leave_them_out() {
        // Arrange
        let callout = DecisionRow {
            outcome: "refused",
            reason: Some(ReasonCode::CalloutDenied),
            alias: None,
            callout: Some("office-hours".to_owned()),
            callout_reason: Some("outside_office_hours".to_owned()),
            ..row("admit")
        };

        // Act
        let json = to_json(&[callout, row("admit")]);

        // Assert
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value[0]["callout"], "office-hours");
        assert_eq!(value[0]["callout_reason"], "outside_office_hours");
        assert_eq!(value[0]["reason"], "callout_denied");
        assert!(value[1].get("callout").is_none(), "{value}");
        assert!(value[1].get("callout_reason").is_none(), "{value}");
    }

    #[test]
    fn a_request_with_too_many_decisions_keeps_the_first_ones() {
        // Arrange
        let rows = vec![row("read"); MAX_ROWS_PER_REQUEST + 5];

        // Act
        let json = to_json(&rows);

        // Assert
        let value: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(value.len(), MAX_ROWS_PER_REQUEST);
        assert!(json.len() < 16_384, "inside the table's bound");
    }

    #[tokio::test]
    async fn the_writer_s_session_commits_without_waiting_for_the_flush() {
        // Arrange: a lazy pool, never connected.
        let store = PgStore::from_pool(
            PgPoolOptions::new().connect_lazy_with(
                "postgres://garmr@127.0.0.1:9/garmr"
                    .parse::<sqlx::postgres::PgConnectOptions>()
                    .unwrap(),
            ),
        );

        // Act
        let options = writer_options(&store);

        // Assert: best-effort rows, so no WAL flush to wait for; and its
        // own statement timeout.
        let set = options.get_options().unwrap_or_default();
        assert!(set.contains("synchronous_commit=off"), "{set}");
        assert!(set.contains("statement_timeout=2000"), "{set}");
    }
}
