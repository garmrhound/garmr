//! Settlement: after each response, what it really counts against its
//! budgets is written to the ledger and the spend counters.
//!
//! [`LedgerSink`] is the gateway's `UsageSink`. It logs the usage record,
//! works out the settlement (`budget::settle`), and hands it to a bounded
//! queue without blocking: it runs in `Drop` and stream polls. One
//! [`LedgerWriter`] task drains the queue. For each settlement, in one
//! transaction:
//! - a loose ticket gets its `reserve` entry now, with amount zero (the
//!   ledger requires one before a settle);
//! - the `settle` entry is inserted; a replay inserts nothing and stops;
//! - the nine counters are locked in key order (as admission locks them)
//!   and moved by the difference: `final − held` for strict (negative when
//!   the request cost less than its estimate), `final` for loose.
//!
//! Transient failures are retried; a permanent one is logged at once, so
//! one bad settlement can't stall the queue. A full queue, a failed write,
//! or a settlement arriving after shutdown leaves a strict hold at its
//! estimate (an overcount) and loses a loose request's spend (an
//! undercount); each is logged as an error with every field needed to
//! replay it by hand.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use sqlx::{Postgres, Transaction};
use time::UtcOffset;
use tokio::{
    sync::{
        mpsc::{self, error::TrySendError},
        oneshot,
    },
    task::JoinHandle,
};

use super::{PgStore, counters::Counters};
use crate::{
    budget::{
        Admission,
        settle::{Settlement, budget_spend},
    },
    period::PeriodStarts,
    policy::Enforcement,
    record::{LogUsageSink, UsageRecord, UsageSink},
    usage::{InferenceGeo, ServiceTier, Speed, Usage},
};

/// The ledger's cap on amounts and token counts (`migrations/0002`).
const LEDGER_MAX: i64 = 1_000_000_000_000_000;
/// Server-side limit on one settlement's statements and lock waits. Off
/// the request path, but short: one writer serves every settlement.
const WRITE_TIMEOUT: &str = "2s";
/// Waits before each retry of a transient failure.
const RETRY_WAITS: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(500)];
/// How much longer than its deadline `finish` waits for the writer: the
/// write under way when the deadline passes may take its own timeout.
const WRITE_GRACE: Duration = Duration::from_secs(1);
/// SQLSTATEs worth retrying: serialisation, deadlock, lock and statement
/// timeouts. Class 08 (connection) is matched by prefix.
const TRANSIENT_SQLSTATES: [&str; 4] = ["40001", "40P01", "55P03", "57014"];

/// One settlement waiting to be written.
struct Pending {
    record: UsageRecord,
    admission: Admission,
    settlement: Settlement,
}

/// The gateway's usage sink: logs every record and queues its settlement.
pub struct LedgerSink {
    queue: mpsc::Sender<Pending>,
    queued: Arc<AtomicUsize>,
}

/// The task that writes settlements; see [`LedgerWriter::finish`].
pub struct LedgerWriter {
    task: JoinHandle<()>,
    queued: Arc<AtomicUsize>,
    /// Tells the writer to stop taking settlements, and by when it must
    /// have written the queued ones.
    stop: oneshot::Sender<tokio::time::Instant>,
}

/// A sink and its writer, with room for `capacity` settlements in flight.
#[must_use]
pub fn ledger(store: PgStore, capacity: usize) -> (LedgerSink, LedgerWriter) {
    let (queue, receiver) = mpsc::channel(capacity.max(1));
    let (stop, stopped) = oneshot::channel();
    let queued = Arc::new(AtomicUsize::new(0));
    let task = tokio::spawn(write_all(store, receiver, stopped, Arc::clone(&queued)));
    (
        LedgerSink {
            queue,
            queued: Arc::clone(&queued),
        },
        LedgerWriter { task, queued, stop },
    )
}

impl UsageSink for LedgerSink {
    fn record(&self, record: UsageRecord) {
        // Never panic in `Drop`: a bug loses a settlement (logged), not a
        // stream; a strict hold then stays at its estimate.
        if catch_unwind(AssertUnwindSafe(|| LogUsageSink.record(record.clone()))).is_err() {
            tracing::error!(
                request_id = record.request_id.as_str(),
                "logging a usage record panicked"
            );
        }
        let settled = catch_unwind(AssertUnwindSafe(|| {
            let admission = record.admission.clone()?;
            budget_spend(&record).map(|settlement| (admission, settlement))
        }));
        let (admission, settlement) = match settled {
            Ok(Some(settled)) => settled,
            Ok(None) => return,
            Err(_) => {
                tracing::error!(
                    request_id = record.request_id.as_str(),
                    "settling a request panicked; its strict hold stays at the estimate"
                );
                return;
            }
        };
        self.queued.fetch_add(1, Ordering::SeqCst);
        if let Err(error) = self.queue.try_send(Pending {
            record,
            admission,
            settlement,
        }) {
            self.queued.fetch_sub(1, Ordering::SeqCst);
            let (TrySendError::Full(pending) | TrySendError::Closed(pending)) = error;
            lost(&pending, "the settlement queue is full or closed");
        }
    }
}

impl LedgerWriter {
    /// Settlements not yet written.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }

    /// Stops taking settlements and gives the writer `within` to write the
    /// queued ones; past that it logs each one left, for replay, and stops.
    /// Anything recorded afterwards (say, by a stream the drain cut short,
    /// still held by a connection task) is refused and logged the same way.
    pub async fn finish(self, within: Duration) {
        let Self { task, queued, stop } = self;
        // The writer may already have ended (every sink dropped).
        let _ = stop.send(tokio::time::Instant::now() + within);
        let abort = task.abort_handle();
        // A write already under way may take up to its own timeout.
        match tokio::time::timeout(within + WRITE_GRACE, task).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => tracing::error!(%error, "the settlement writer failed"),
            Err(_) => {
                abort.abort();
                tracing::error!(
                    unwritten = queued.load(Ordering::SeqCst),
                    "the settlement writer didn't stop in time; settlements still queued \
                     were not written"
                );
            }
        }
    }
}

async fn write_all(
    store: PgStore,
    mut receiver: mpsc::Receiver<Pending>,
    mut stopped: oneshot::Receiver<tokio::time::Instant>,
    queued: Arc<AtomicUsize>,
) {
    let mut deadline = None;
    loop {
        if deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline) {
            // Out of time: log every settlement left, for replay.
            while let Ok(pending) = receiver.try_recv() {
                lost(&pending, "shutdown came before the settlement was written");
                queued.fetch_sub(1, Ordering::SeqCst);
            }
            return;
        }
        let pending = tokio::select! {
            pending = receiver.recv() => pending,
            by = &mut stopped, if deadline.is_none() => {
                // Refuse new settlements; write what is queued, in time.
                deadline = Some(by.unwrap_or_else(|_| tokio::time::Instant::now()));
                receiver.close();
                continue;
            }
        };
        let Some(pending) = pending else { return };
        if let Err(error) = write_with_retries(&store, &pending).await {
            tracing::error!(%error, "cannot write a settlement");
            lost(&pending, "the settlement could not be written");
        }
        queued.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn write_with_retries(store: &PgStore, pending: &Pending) -> Result<(), sqlx::Error> {
    let mut result = write(store, pending).await;
    for wait in RETRY_WAITS {
        match &result {
            Err(error) if is_transient(error) => {
                tokio::time::sleep(wait).await;
                result = write(store, pending).await;
            }
            _ => break,
        }
    }
    result
}

/// Whether retrying might help: a dropped connection, a pool timeout, a
/// lock or statement timeout, a deadlock or a serialisation failure. A
/// constraint violation would fail the same way again.
fn is_transient(error: &sqlx::Error) -> bool {
    match error {
        sqlx::Error::Io(_) | sqlx::Error::PoolTimedOut => true,
        sqlx::Error::Database(error) => error.code().is_some_and(|code| {
            code.starts_with("08") || TRANSIENT_SQLSTATES.contains(&code.as_ref())
        }),
        _ => false,
    }
}

/// Logs a settlement that won't be written, with what is needed to apply
/// it by hand.
fn lost(pending: &Pending, why: &'static str) {
    let identity = &pending.record.identity;
    let admission = &pending.admission;
    tracing::error!(
        request_id = pending.record.request_id.as_str(),
        org_id = %identity.org_id,
        team_id = %identity.team_id,
        membership_id = %identity.membership_id,
        key_id = %identity.key_id,
        started_at = %admission.started_at,
        enforcement = admission.enforcement.as_str(),
        provider = admission.provider(),
        held_micros = admission.held.get(),
        held_tokens = admission.held_tokens,
        amount_micros = pending.settlement.amount.get(),
        tokens = pending.settlement.tokens,
        outcome = pending.settlement.outcome.as_str(),
        "{why}: a strict hold stays at its estimate, and a loose request's spend is \
         not counted"
    );
}

/// Writes one settlement in one transaction.
async fn write(store: &PgStore, pending: &Pending) -> Result<(), sqlx::Error> {
    let mut tx = store.pool().begin().await?;
    sqlx::query(
        "SELECT set_config('statement_timeout', $1, true), set_config('lock_timeout', $1, true)",
    )
    .bind(WRITE_TIMEOUT)
    .execute(&mut *tx)
    .await?;
    let admission = &pending.admission;
    if admission.enforcement == Enforcement::Loose {
        insert_loose_reserve(&mut tx, pending).await?;
    }
    if insert_settle(&mut tx, pending).await? == 0 {
        // Already settled: a replay changes nothing.
        tx.rollback().await?;
        return Ok(());
    }
    let (held, held_tokens) = match admission.enforcement {
        Enforcement::Strict => (
            admission.held.get().min(LEDGER_MAX),
            capped(admission.held_tokens),
        ),
        Enforcement::Loose => (0, 0),
    };
    let counters = Counters::of(
        &pending.record.identity,
        PeriodStarts::at(admission.started_at),
    );
    let spent = counters.lock(&mut tx).await?;
    let micros = pending.settlement.amount.get().min(LEDGER_MAX) - held;
    let tokens = capped(pending.settlement.tokens) - held_tokens;
    if spent.would_go_negative(micros, tokens) {
        tracing::error!(
            request_id = pending.record.request_id.as_str(),
            micros,
            tokens,
            "a settlement would take a spend counter below zero; stopping it at zero"
        );
    }
    counters.add(&mut tx, micros, tokens).await?;
    tx.commit().await
}

/// A loose ticket's `reserve`, written with its settle: amount zero, and
/// only the fields every ledger entry has.
async fn insert_loose_reserve(
    tx: &mut Transaction<'static, Postgres>,
    pending: &Pending,
) -> Result<(), sqlx::Error> {
    let record = &pending.record;
    let admission = &pending.admission;
    let identity = &record.identity;
    sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
             provider, enforcement)
         VALUES ($1, 'reserve', $2, $3, $4, $5, $6, 0, 0, $7, $8, $9, 'loose')
         ON CONFLICT (request_id, kind) DO NOTHING",
    )
    .bind(record.request_id.as_str())
    .bind(admission.started_at.to_offset(UtcOffset::UTC))
    .bind(identity.org_id)
    .bind(identity.team_id)
    .bind(identity.membership_id)
    .bind(identity.key_id)
    .bind(record.model.as_deref())
    .bind(admission.prices.catalog().version())
    .bind(admission.provider())
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// The `settle` entry; returns how many rows were written (0 on a replay).
async fn insert_settle(
    tx: &mut Transaction<'static, Postgres>,
    pending: &Pending,
) -> Result<u64, sqlx::Error> {
    let record = &pending.record;
    let admission = &pending.admission;
    let settlement = &pending.settlement;
    let identity = &record.identity;
    let usage = record.usage.as_ref();
    let count = |pick: fn(&Usage) -> u64| usage.map(|usage| capped(pick(usage)));
    let writes = usage.map(Usage::cache_writes);
    let written = sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
             provider, enforcement, override_version, flags, response_model, input_tokens,
             output_tokens, cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
             web_search_requests, web_fetch_requests, service_tier, inference_geo, speed,
             outcome, upstream_request_id)
         VALUES ($1, 'settle', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                 $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27)
         ON CONFLICT (request_id, kind) DO NOTHING",
    )
    .bind(record.request_id.as_str())
    .bind(admission.started_at.to_offset(UtcOffset::UTC))
    .bind(identity.org_id)
    .bind(identity.team_id)
    .bind(identity.membership_id)
    .bind(identity.key_id)
    .bind(settlement.amount.get().min(LEDGER_MAX))
    .bind(capped(settlement.tokens))
    .bind(record.model.as_deref())
    .bind(admission.prices.catalog().version())
    .bind(admission.provider())
    .bind(admission.enforcement.as_str())
    .bind(settlement.override_version)
    .bind(&settlement.flags[..])
    .bind(record.response_model.as_deref())
    .bind(count(|usage| usage.input_tokens))
    .bind(count(|usage| usage.output_tokens))
    .bind(writes.map(|writes| capped(writes.five_minute)))
    .bind(writes.map(|writes| capped(writes.one_hour)))
    .bind(count(|usage| usage.cache_read_input_tokens))
    .bind(count(|usage| usage.web_search_requests))
    .bind(count(|usage| usage.web_fetch_requests))
    .bind(
        usage
            .and_then(|usage| usage.service_tier)
            .map(ServiceTier::as_str),
    )
    .bind(
        usage
            .and_then(|usage| usage.inference_geo)
            .map(InferenceGeo::as_str),
    )
    .bind(usage.and_then(|usage| usage.speed).map(Speed::as_str))
    .bind(settlement.outcome.as_str())
    .bind(record.upstream_request_id.as_deref())
    .execute(&mut **tx)
    .await?;
    Ok(written.rows_affected())
}

/// A count as stored: at most the ledger's cap.
fn capped(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX).min(LEDGER_MAX)
}
