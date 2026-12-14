//! Settlement: after each response, what it really counts against its
//! budgets is written to the ledger and the spend counters.
//!
//! [`LedgerSink`] is the completed event's money consumer in durable mode
//! (`record::outbox`; the outbox's log consumer writes the usage line). It
//! works out the settlement (`budget::settle`), and hands it to a bounded
//! queue without blocking: it runs in `Drop` and stream polls. One writer
//! task (`writer`) drains the queue. For each settlement, in one
//! transaction ([`write`], bounded by the writer's timeouts):
//! - a loose ticket gets its `reserve` entry now, with amount zero (the
//!   ledger requires one before a settle), and so does a strict one
//!   admitted from memory in the far zone, with the amount it held there,
//!   flagged `far_zone` (Postgres held nothing for it);
//! - the `settle` entry is inserted; a replay inserts nothing and stops;
//! - the nine counters are locked in key order (as admission locks them)
//!   and moved by the difference: `final − held` for strict (negative when
//!   the request cost less than its estimate), `final` for loose and for
//!   the far zone. Once it commits, a far-zone hold leaves memory
//!   (`Outage::settlement_committed`); a lost one stays held there.
//!
//! While the store is down, settlements go to the outage buffer (`outage`)
//! and are replayed in order when it is back. A full queue, a full buffer,
//! a permanent write failure, or a settlement arriving after shutdown
//! leaves a strict hold at its estimate (an overcount) and loses a loose
//! request's spend (an undercount); each is logged as an error with every
//! field needed to replay it by hand.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

use sqlx::{AssertSqlSafe, Postgres, Transaction};
use time::UtcOffset;
use tokio::sync::mpsc::{self, error::TrySendError};

use super::{
    PgStore,
    counters::{Counters, Delta},
    detail::usage_detail,
    failpoint::{Failpoint, Failpoints},
    outage::Outage,
    timing::WriterTiming,
    writer::LedgerWriter,
};
use crate::{
    budget::{
        Admission,
        settle::{DURING_OUTAGE_FLAG, Settlement, budget_spend},
    },
    metrics::Event,
    period::PeriodStarts,
    policy::Enforcement,
    record::{
        UsageRecord, UsageSink,
        outbox::{Completed, Consumer},
    },
    usage::Usage,
};

/// The ledger's cap on amounts and token counts (`migrations/0002`).
pub(super) const LEDGER_MAX: i64 = 1_000_000_000_000_000;

/// The flag on a strict `reserve` admitted from memory in the far zone
/// (milestone 5a slice 3), written with its settle.
pub const FAR_ZONE_FLAG: &str = "far_zone";

/// A `reserve` entry written in the settlement's own transaction: for a
/// loose ticket, and for a strict one admitted in the far zone.
pub(super) struct OwnReserve {
    pub(super) micros: i64,
    pub(super) tokens: i64,
    #[cfg(feature = "mcp")]
    pub(super) tool_calls: i64,
    pub(super) enforcement: &'static str,
    pub(super) flags: Vec<&'static str>,
}

/// One settlement waiting to be written.
#[derive(Debug)]
pub(super) struct Pending {
    pub(super) record: UsageRecord,
    pub(super) admission: Admission,
    pub(super) settlement: Settlement,
}

impl Pending {
    /// The counters it moves.
    pub(super) fn counters(&self) -> Counters {
        Counters::of(
            &self.record.identity,
            PeriodStarts::at(self.admission.started_at),
        )
    }

    /// How far it moves them: `final − held` for strict held in Postgres,
    /// `final` for loose and the far zone.
    pub(super) fn delta(&self) -> Delta {
        let admission = &self.admission;
        let (held, held_tokens) = match admission.enforcement {
            Enforcement::Strict if admission.far_zone => (0, 0),
            Enforcement::Strict => (
                admission.held.get().min(LEDGER_MAX),
                capped(admission.held_tokens),
            ),
            Enforcement::Loose => (0, 0),
        };
        #[cfg(feature = "mcp")]
        let held_tool_calls = match admission.enforcement {
            Enforcement::Strict if !admission.far_zone => capped(admission.held_tool_calls),
            _ => 0,
        };
        Delta {
            micros: self.settlement.amount.get().min(LEDGER_MAX) - held,
            tokens: capped(self.settlement.tokens) - held_tokens,
            #[cfg(feature = "mcp")]
            tool_calls: capped(self.settlement.tool_calls) - held_tool_calls,
        }
    }

    /// The `reserve` entry to write with the settle, if admission wrote
    /// none: a loose ticket's (zero) and a far-zone one's (what it held in
    /// memory, flagged `far_zone`). Both carry `during_outage` if the
    /// settlement does.
    pub(super) fn own_reserve(&self) -> Option<OwnReserve> {
        let admission = &self.admission;
        let mut flags = Vec::new();
        if self.settlement.flags.contains(&DURING_OUTAGE_FLAG) {
            flags.push(DURING_OUTAGE_FLAG);
        }
        match admission.enforcement {
            Enforcement::Loose => Some(OwnReserve {
                micros: 0,
                tokens: 0,
                #[cfg(feature = "mcp")]
                tool_calls: 0,
                enforcement: Enforcement::Loose.as_str(),
                flags,
            }),
            Enforcement::Strict if admission.far_zone => {
                flags.push(FAR_ZONE_FLAG);
                Some(OwnReserve {
                    micros: admission.held.get().min(LEDGER_MAX),
                    tokens: capped(admission.held_tokens),
                    #[cfg(feature = "mcp")]
                    tool_calls: capped(admission.held_tool_calls),
                    enforcement: Enforcement::Strict.as_str(),
                    flags,
                })
            }
            Enforcement::Strict => None,
        }
    }
}

/// The gateway's usage sink: logs every record and queues its settlement.
pub struct LedgerSink {
    queue: mpsc::Sender<Box<Pending>>,
    queued: Arc<AtomicUsize>,
    outage: Arc<Outage>,
}

/// A sink and its writer, with room for `capacity` settlements in flight.
/// `outage` is shared with the budget gate.
#[must_use]
pub fn ledger(store: PgStore, capacity: usize, outage: Arc<Outage>) -> (LedgerSink, LedgerWriter) {
    ledger_with_timing(store, capacity, outage, WriterTiming::default())
}

/// As [`ledger`], with the writer waiting as `timing` says (tests shorten
/// it; each wait is at least 1 ms).
#[doc(hidden)]
#[must_use]
pub fn ledger_with_timing(
    store: PgStore,
    capacity: usize,
    outage: Arc<Outage>,
    timing: WriterTiming,
) -> (LedgerSink, LedgerWriter) {
    spawn_ledger(store, capacity, outage, timing, Failpoints::default())
}

/// As [`ledger_with_timing`], with a writer that fails the points
/// `failpoints` plans (tests only).
#[cfg(feature = "failpoints")]
#[doc(hidden)]
#[must_use]
pub fn ledger_with_failpoints(
    store: PgStore,
    capacity: usize,
    outage: Arc<Outage>,
    timing: WriterTiming,
    failpoints: Failpoints,
) -> (LedgerSink, LedgerWriter) {
    spawn_ledger(store, capacity, outage, timing, failpoints)
}

fn spawn_ledger(
    store: PgStore,
    capacity: usize,
    outage: Arc<Outage>,
    timing: WriterTiming,
    failpoints: Failpoints,
) -> (LedgerSink, LedgerWriter) {
    let (queue, receiver) = mpsc::channel(capacity.max(1));
    let queued = Arc::new(AtomicUsize::new(0));
    outage.watch_settle_queue(Arc::clone(&queued), capacity.max(1));
    let writer = LedgerWriter::spawn(
        store.writer_store(),
        receiver,
        Arc::clone(&outage),
        Arc::clone(&queued),
        timing.floored(),
        failpoints,
    );
    (
        LedgerSink {
            queue,
            queued,
            outage,
        },
        writer,
    )
}

/// The completed event's money consumer in durable mode: settles the
/// request through the writer's bounded queue, never waiting.
impl Consumer for LedgerSink {
    fn name(&self) -> &'static str {
        "ledger"
    }

    fn consume(&self, event: &Completed) {
        self.settle(event.record());
    }
}

/// The money consumer alone, with no log line or metrics: for tests that
/// settle records directly. `main` wires the ledger through the outbox.
impl UsageSink for LedgerSink {
    fn record(&self, record: UsageRecord) {
        self.settle(&record);
    }
}

impl LedgerSink {
    /// Takes the record by reference so the back-pressure guard below is
    /// the first thing built: nothing before it can fail.
    fn settle(&self, record: &UsageRecord) {
        // However this ends (queued, lost or no settlement at all), the
        // request no longer needs room kept in the queue: handed over last,
        // after `queued` is raised, so the backlog never looks emptier
        // than it is.
        let _handed_over = HandedOver(record.admission.is_some().then_some(&*self.outage));
        // Never panic in `Drop`: a bug loses a settlement (logged), not a
        // stream; a strict hold then stays at its estimate.
        let settled = catch_unwind(AssertUnwindSafe(|| {
            let admission = record.admission.clone()?;
            budget_spend(record).map(|settlement| (admission, settlement))
        }));
        let (admission, settlement) = match settled {
            Ok(Some(settled)) => settled,
            Ok(None) => return,
            Err(_) => {
                tracing::error!(
                    request_id = record.request_id.as_str(),
                    "settling a request panicked; its strict hold stays at the estimate"
                );
                if let Some(admission) = &record.admission {
                    self.outage.release(admission);
                }
                return;
            }
        };
        let mut record = record.clone();
        record.model = record.model.as_deref().map(crate::model_name::label);
        self.queued.fetch_add(1, Ordering::SeqCst);
        if let Err(error) = self.queue.try_send(Box::new(Pending {
            record,
            admission,
            settlement,
        })) {
            self.queued.fetch_sub(1, Ordering::SeqCst);
            let (TrySendError::Full(pending) | TrySendError::Closed(pending)) = error;
            self.outage.release(&pending.admission);
            lost(
                &self.outage,
                &pending,
                "the settlement queue is full or closed",
            );
        }
    }
}

/// Tells the backlog, when dropped, that a ticketed request's settlement
/// was handed over.
struct HandedOver<'a>(Option<&'a Outage>);

impl Drop for HandedOver<'_> {
    fn drop(&mut self) {
        if let Some(outage) = self.0 {
            outage.settlement_handed_over();
        }
    }
}

/// Logs a settlement that won't be written, with what is needed to apply
/// it by hand.
pub(super) fn lost(outage: &Outage, pending: &Pending, why: &'static str) {
    outage.event(Event::SettlementLost);
    let identity = &pending.record.identity;
    let admission = &pending.admission;
    #[cfg(feature = "mcp")]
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
        held_tool_calls = admission.held_tool_calls,
        far_zone = admission.far_zone,
        amount_micros = pending.settlement.amount.get(),
        tokens = pending.settlement.tokens,
        tool_calls = pending.settlement.tool_calls,
        outcome = pending.settlement.outcome.as_str(),
        "{why}: a strict hold stays at its estimate, and a loose request's spend is \
         not counted"
    );
    #[cfg(not(feature = "mcp"))]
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
        far_zone = admission.far_zone,
        amount_micros = pending.settlement.amount.get(),
        tokens = pending.settlement.tokens,
        outcome = pending.settlement.outcome.as_str(),
        "{why}: a strict hold stays at its estimate, and a loose request's spend is \
         not counted"
    );
}

/// Writes one settlement in one transaction, opened by `begin` (the
/// writer's, with its timeouts). Returns whether it was new (a replay
/// writes nothing and moves no counter). `failpoints` is empty outside
/// the settlement guarantee's tests.
pub(super) async fn write(
    store: &PgStore,
    begin: &str,
    pending: &Pending,
    failpoints: &Failpoints,
) -> Result<bool, sqlx::Error> {
    failpoints.hit(Failpoint::SettleBegin)?;
    let mut tx = store.pool().begin_with(AssertSqlSafe(begin)).await?;
    if let Some(reserve) = pending.own_reserve() {
        failpoints.hit(Failpoint::SettleLooseReserve)?;
        insert_own_reserve(&mut tx, pending, &reserve).await?;
    }
    failpoints.hit(Failpoint::SettleInsert)?;
    if insert_settle(&mut tx, pending).await? == 0 {
        // Already settled: a replay changes nothing.
        tx.rollback().await?;
        return Ok(false);
    }
    let counters = pending.counters();
    failpoints.hit(Failpoint::SettleLock)?;
    let spent = counters.lock(&mut tx).await?;
    let delta = pending.delta();
    if spent.would_go_negative(delta) {
        #[cfg(feature = "mcp")]
        tracing::error!(
            request_id = pending.record.request_id.as_str(),
            micros = delta.micros,
            tokens = delta.tokens,
            tool_calls = delta.tool_calls,
            "a settlement would take a spend counter below zero; stopping it at zero"
        );
        #[cfg(not(feature = "mcp"))]
        tracing::error!(
            request_id = pending.record.request_id.as_str(),
            micros = delta.micros,
            tokens = delta.tokens,
            "a settlement would take a spend counter below zero; stopping it at zero"
        );
    }
    failpoints.hit(Failpoint::SettleCount)?;
    counters.add(&mut tx, delta).await?;
    commit(
        tx,
        failpoints,
        Failpoint::SettleCommitUnsent,
        Failpoint::SettleCommitAnswerLost,
    )
    .await?;
    Ok(true)
}

/// Commits `tx`, unless the plan fails `unsent` (the connection dies before
/// the `COMMIT` leaves, so Postgres rolls it back) or `answer_lost` (it
/// commits, and its answer never arrives).
pub(super) async fn commit(
    tx: Transaction<'static, Postgres>,
    failpoints: &Failpoints,
    unsent: Failpoint,
    answer_lost: Failpoint,
) -> Result<(), sqlx::Error> {
    if let Err(injected) = failpoints.hit(unsent) {
        drop(tx);
        return Err(injected);
    }
    tx.commit().await?;
    failpoints.hit(answer_lost)
}

/// A `reserve` written with its settle ([`Pending::own_reserve`]): the
/// fields every ledger entry has, and the reserve's own amount, strategy
/// and flags.
async fn insert_own_reserve(
    tx: &mut Transaction<'static, Postgres>,
    pending: &Pending,
    reserve: &OwnReserve,
) -> Result<(), sqlx::Error> {
    let record = &pending.record;
    let admission = &pending.admission;
    let identity = &record.identity;
    #[cfg(feature = "mcp")]
    {
        sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                 membership_id, key_id, amount_micros, tokens, tool_calls, requested_model,
                 catalog_version, provider, enforcement, flags)
             VALUES ($1, 'reserve', $2, $3, $4, $5, $6, $11, $12, $14, $7, $8, $9, $13, $10)
             ON CONFLICT (request_id, kind) DO NOTHING",
        )
        .bind(record.request_id.as_str())
        .bind(admission.started_at.to_offset(UtcOffset::UTC))
        .bind(identity.org_id)
        .bind(identity.team_id)
        .bind(identity.membership_id)
        .bind(identity.key_id)
        .bind(record.model.as_deref())
        .bind(admission.catalog_version())
        .bind(admission.provider())
        .bind(&reserve.flags)
        .bind(reserve.micros)
        .bind(reserve.tokens)
        .bind(reserve.enforcement)
        .bind(reserve.tool_calls)
        .execute(&mut **tx)
        .await?;
    }
    #[cfg(not(feature = "mcp"))]
    {
        sqlx::query(
            "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
                 membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
                 provider, enforcement, flags)
             VALUES ($1, 'reserve', $2, $3, $4, $5, $6, $11, $12, $7, $8, $9, $13, $10)
             ON CONFLICT (request_id, kind) DO NOTHING",
        )
        .bind(record.request_id.as_str())
        .bind(admission.started_at.to_offset(UtcOffset::UTC))
        .bind(identity.org_id)
        .bind(identity.team_id)
        .bind(identity.membership_id)
        .bind(identity.key_id)
        .bind(record.model.as_deref())
        .bind(admission.catalog_version())
        .bind(admission.provider())
        .bind(&reserve.flags)
        .bind(reserve.micros)
        .bind(reserve.tokens)
        .bind(reserve.enforcement)
        .execute(&mut **tx)
        .await?;
    }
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
    let [
        input,
        output,
        write_5m,
        write_1h,
        read,
        web_searches,
        web_fetches,
    ] = super::batch::counts(usage);
    let anthropic = usage.and_then(Usage::anthropic);
    #[cfg(feature = "mcp")]
    let written = sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, tool_calls, requested_model,
             catalog_version, provider, enforcement, override_version, flags, response_model,
             input_tokens, output_tokens, cache_write_5m_tokens, cache_write_1h_tokens,
             cache_read_tokens, web_search_requests, web_fetch_requests, service_tier,
             inference_geo, speed, outcome, upstream_request_id, usage_detail)
         VALUES ($1, 'settle', $2, $3, $4, $5, $6, $7, $8, $29, $9, $10, $11, $12, $13, $14, $15,
                 $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28::jsonb)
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
    .bind(admission.catalog_version())
    .bind(admission.provider())
    .bind(admission.enforcement.as_str())
    .bind(settlement.override_version)
    .bind(&settlement.flags[..])
    .bind(record.response_model.as_deref())
    .bind(input)
    .bind(output)
    .bind(write_5m)
    .bind(write_1h)
    .bind(read)
    .bind(web_searches)
    .bind(web_fetches)
    .bind(super::batch::tier(anthropic))
    .bind(super::batch::geo(anthropic))
    .bind(super::batch::speed(anthropic))
    .bind(settlement.outcome.as_str())
    .bind(record.upstream_request_id.as_deref())
    .bind(usage_detail(usage, settlement.notes))
    .bind(capped(settlement.tool_calls))
    .execute(&mut **tx)
    .await?;
    #[cfg(not(feature = "mcp"))]
    let written = sqlx::query(
        "INSERT INTO ledger_entries (request_id, kind, started_at, org_id, team_id,
             membership_id, key_id, amount_micros, tokens, requested_model, catalog_version,
             provider, enforcement, override_version, flags, response_model, input_tokens,
             output_tokens, cache_write_5m_tokens, cache_write_1h_tokens, cache_read_tokens,
             web_search_requests, web_fetch_requests, service_tier, inference_geo, speed,
             outcome, upstream_request_id, usage_detail)
         VALUES ($1, 'settle', $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                 $16, $17, $18, $19, $20, $21, $22, $23, $24, $25, $26, $27, $28::jsonb)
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
    .bind(admission.catalog_version())
    .bind(admission.provider())
    .bind(admission.enforcement.as_str())
    .bind(settlement.override_version)
    .bind(&settlement.flags[..])
    .bind(record.response_model.as_deref())
    .bind(input)
    .bind(output)
    .bind(write_5m)
    .bind(write_1h)
    .bind(read)
    .bind(web_searches)
    .bind(web_fetches)
    .bind(super::batch::tier(anthropic))
    .bind(super::batch::geo(anthropic))
    .bind(super::batch::speed(anthropic))
    .bind(settlement.outcome.as_str())
    .bind(record.upstream_request_id.as_deref())
    .bind(usage_detail(usage, settlement.notes))
    .execute(&mut **tx)
    .await?;
    Ok(written.rows_affected())
}

/// A count as stored: at most the ledger's cap.
pub(super) fn capped(count: u64) -> i64 {
    i64::try_from(count).unwrap_or(i64::MAX).min(LEDGER_MAX)
}

#[cfg(all(test, feature = "mcp"))]
mod tool_call_log_tests {
    use std::{
        sync::{Arc, Mutex},
        time::Duration,
    };

    use super::*;
    use crate::{
        budget::{BudgetView, ToolCallTicket, settle::SettleOutcome},
        money::Micros,
        pricing::Estimate,
        record::{ToolCallOutcome, test_support::alice},
    };

    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn lost_tool_call_settlement_logs_held_tool_calls_and_tool_calls() {
        // Arrange: an unpriced tool-call settlement (held 1 call, settled 1 call, $0).
        let outage = Outage::new(10);
        let admission = Admission {
            enforcement: Enforcement::Strict,
            started_at: time::UtcDateTime::UNIX_EPOCH,
            estimate: Estimate {
                input_tokens: 0,
                output_tokens: 0,
                web_searches: 0,
                web_fetches: 0,
            },
            estimated_cost: Micros::ZERO,
            held: Micros::ZERO,
            held_tokens: 0,
            held_tool_calls: 1,
            model_listed: false,
            unpriced: true,
            prices: None,
            tool_call: Some(ToolCallTicket {
                server: "search".into(),
                price: None,
            }),
            over_limit: false,
            during_outage: false,
            far_zone: false,
            view: BudgetView::default(),
            fallbacks: Vec::new(),
        };
        let record = UsageRecord {
            request_id: "req_lost_tool".into(),
            identity: alice(),
            provider: Some("search".into()),
            model: Some("web".into()),
            alias: None,
            response_model: None,
            status: None,
            upstream_status: None,
            stream: false,
            usage: None,
            outcome: None,
            body_end: None,
            usage_uncertain: false,
            latency: Duration::from_millis(1),
            admission: Some(admission.clone()),
            upstream_request_id: None,
            decisions: Vec::new(),
            tool_call_outcome: Some(ToolCallOutcome::Complete),
        };
        let pending = Pending {
            record,
            admission,
            settlement: Settlement {
                amount: Micros::ZERO,
                tokens: 0,
                tool_calls: 1,
                override_version: None,
                outcome: SettleOutcome::Completed,
                flags: Vec::new(),
                notes: crate::pricing::PriceNotes::default(),
            },
        };
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer = Arc::clone(&captured);
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || Captured(Arc::clone(&writer)))
            .finish();

        // Act
        tracing::subscriber::with_default(subscriber, || {
            lost(&outage, &pending, "test lost");
        });

        // Assert
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(text.contains(r#""held_tool_calls":1"#), "{text}");
        assert!(text.contains(r#""tool_calls":1"#), "{text}");
    }
}
