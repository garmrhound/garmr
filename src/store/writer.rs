//! The one task that writes settlements, and during an outage buffers
//! them, probes Postgres, and replays the buffer in order.
//!
//! - **Up**: the writer takes whatever settlements are queued, up to
//!   `batch::MAX_BATCH`, never waiting for more. One is written in its own
//!   transaction (`ledger::write`); several in one (`batch::write_batch`),
//!   and if that fails, one by one, so a bad one can't stop the rest.
//!   Transient failures are retried. If they persist, a broken connection
//!   marks the store down; a busy one (a timeout) is
//!   probed on a fresh connection, and only a failed probe marks it down.
//!   Either way the settlement goes to the buffer: flagged `during_outage`
//!   if the store is down, unflagged if it answered the probe (the replay
//!   retries it). Only a full buffer loses it (logged). A permanent
//!   failure is logged at once, so one bad settlement can't stall the
//!   queue.
//! - **Down**: settlements go straight to the buffer; Postgres is probed
//!   every second (`WriterTiming::probe_every`).
//! - **Recovering**: buffered writes are replayed one by one, oldest first,
//!   each written exactly as it would have been (the ledger's unique
//!   request IDs make a repeat harmless), taking turns with new
//!   settlements. Those are written directly, except a request admitted
//!   during the outage, whose hold may still be in the buffer: its
//!   settlement goes behind it. A failure puts the entry back and marks
//!   the store down again.
//!
//! Every write has a client-side time limit too, so a connection lost
//! silently can't hold the writer past shutdown.

use std::{
    collections::HashSet,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
    time::Instant,
};

use super::{
    Fault, PgStore,
    batch::{MAX_BATCH, write_batch},
    failpoint::Failpoints,
    fault,
    gate::write_hold,
    ledger::{Pending, lost, write},
    outage::{Buffered, Health, Outage, ResyncMark},
    probe,
    timing::{CUT_MARGIN, WriterTiming},
};
use crate::{logging::LogThrottle, metrics::Event as Metric, policy::Enforcement};

/// At most one "replay keeps failing as busy" warning a second.
static REPLAY_BUSY_LOG: LogThrottle = LogThrottle::new();

/// Waits before each retry of a transient failure.
const RETRY_WAITS: [Duration; 2] = [Duration::from_millis(100), Duration::from_millis(500)];
/// How long a probe may take.
const PROBE_LIMIT: Duration = Duration::from_secs(1);
/// The pause after a busy replay that the probe found healthy.
const REPLAY_BACKOFF: Duration = Duration::from_millis(100);

/// When a write must give up at a shutdown that ends at `hard`.
fn cut_at(hard: Instant) -> Instant {
    hard.checked_sub(CUT_MARGIN).unwrap_or(hard)
}

/// The task that writes settlements; see [`LedgerWriter::finish`].
pub struct LedgerWriter {
    task: JoinHandle<()>,
    queued: Arc<AtomicUsize>,
    outage: Arc<Outage>,
    /// Tells the writer to stop taking settlements, and by when it must
    /// have written the queued and buffered ones.
    stop: oneshot::Sender<Instant>,
    /// When `finish` returns, set once before it wakes the writer, so a
    /// write or probe started after that sees it too.
    shutdown: Arc<OnceLock<Instant>>,
    /// Woken once `shutdown` is set, so a write already under way sees it.
    stopping: Arc<Notify>,
    /// How long before `finish` must return the writer stops starting
    /// writes.
    grace: Duration,
}

impl LedgerWriter {
    pub(super) fn spawn(
        store: PgStore,
        receiver: mpsc::Receiver<Box<Pending>>,
        outage: Arc<Outage>,
        queued: Arc<AtomicUsize>,
        timing: WriterTiming,
        failpoints: Failpoints,
    ) -> Self {
        let (stop, stopped) = oneshot::channel();
        let shutdown = Arc::new(OnceLock::new());
        let stopping = Arc::new(Notify::new());
        let grace = timing.finish_grace();
        let writer = Writer {
            store,
            begin: timing.write_begin(),
            timing,
            outage: Arc::clone(&outage),
            queued: Arc::clone(&queued),
            receiver,
            open: true,
            deadline: None,
            shutdown: Arc::clone(&shutdown),
            stopping: Arc::clone(&stopping),
            failpoints,
        };
        let task = tokio::spawn(writer.run(stopped));
        Self {
            task,
            queued,
            outage,
            stop,
            shutdown,
            stopping,
            grace,
        }
    }

    /// Settlements not yet written or buffered.
    #[must_use]
    pub fn queued(&self) -> usize {
        self.queued.load(Ordering::SeqCst)
    }

    /// Stops taking settlements and returns within `within`, however the
    /// writer is doing. It may start writing the queued settlements and
    /// replaying the outage buffer until `within` less one write's own
    /// limit (the grace), so the write under way then still ends in time;
    /// a write already under way when `finish` is called is cut short
    /// `CUT_MARGIN` before `within` ends, whatever its own limit has left.
    /// From then it logs each one left, for replay by hand, and stops. If it
    /// is still stuck at `within`, it is aborted: the settlements still
    /// queued are logged as lost, and a write it was in the middle of rolls
    /// back. Anything recorded afterwards (say, by a stream the drain cut
    /// short, still held by a connection task) is refused and logged the
    /// same way. `main` passes what is left of the shutdown deadline
    /// (`crate::shutdown`).
    pub async fn finish(self, within: Duration) {
        let Self {
            task,
            queued,
            outage,
            stop,
            shutdown,
            stopping,
            grace,
        } = self;
        let now = Instant::now();
        let hard = now + within;
        let write_by = now + within.saturating_sub(grace);
        let _ = shutdown.set(hard);
        // A write under way is cut at the shutdown too (`Writer::limited`).
        stopping.notify_waiters();
        // The writer may already have ended (every sink dropped).
        let _ = stop.send(write_by);
        let abort = task.abort_handle();
        match tokio::time::timeout_at(hard, task).await {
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
        // Anything buffered after the writer stopped is logged here.
        log_lost(&outage, Vec::new());
    }
}

struct Writer {
    store: PgStore,
    /// `BEGIN` for every write, with the timing's write timeout.
    begin: String,
    timing: WriterTiming,
    outage: Arc<Outage>,
    queued: Arc<AtomicUsize>,
    receiver: mpsc::Receiver<Box<Pending>>,
    /// The queue may still deliver settlements.
    open: bool,
    /// Set at shutdown: everything must be written by then.
    deadline: Option<Instant>,
    /// When `finish` returns, as soon as it says.
    shutdown: Arc<OnceLock<Instant>>,
    /// Woken when `shutdown` is set.
    stopping: Arc<Notify>,
    /// Test-only failure injection; empty, and always passing, in a
    /// release build.
    failpoints: Failpoints,
}

/// What woke the writer.
enum Event {
    Settle(Box<Pending>),
    Closed,
    Stop(Instant),
    Replay,
    Tick,
}

impl Writer {
    async fn run(mut self, mut stopped: oneshot::Receiver<Instant>) {
        loop {
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.give_up();
                return;
            }
            let health = self.outage.health();
            if health == Health::Up && !self.open {
                return;
            }
            let deadline = self.deadline;
            let event = tokio::select! {
                pending = self.receiver.recv(), if self.open => {
                    pending.map_or(Event::Closed, Event::Settle)
                }
                by = &mut stopped, if deadline.is_none() => {
                    Event::Stop(by.unwrap_or_else(|_| Instant::now()))
                }
                () = std::future::ready(()), if health == Health::Recovering => Event::Replay,
                () = self.outage.woken(), if health == Health::Up => Event::Tick,
                () = tokio::time::sleep(self.timing.probe_every), if health == Health::Down => {
                    Event::Tick
                }
                () = sleep_until(deadline), if deadline.is_some() => Event::Tick,
            };
            match event {
                Event::Settle(pending) => self.settle(pending).await,
                Event::Closed => self.open = false,
                Event::Stop(by) => {
                    // Refuse new settlements; write what is queued, in time.
                    self.deadline = Some(by);
                    self.receiver.close();
                }
                Event::Replay => self.replay_one().await,
                Event::Tick => self.check().await,
            }
        }
    }

    /// Probes the store if it is down, or if a busy error asked for it.
    async fn check(&mut self) {
        match self.outage.health() {
            Health::Down => {
                if self.probe().await {
                    self.outage.recovering();
                }
            }
            Health::Up if self.outage.take_suspicion() => {
                if self.no_time_to_probe() {
                    // `probe` would answer false without asking Postgres.
                    self.outage
                        .mark_down(&"shutting down with no time left to probe");
                } else if !self.probe().await {
                    self.outage
                        .mark_down(&"a probe on a fresh connection failed");
                }
            }
            Health::Up | Health::Recovering => {}
        }
    }

    /// Always a real probe: a cached answer could hide a store that just
    /// died. Probes are already rare: one per suspicion (taken once), one
    /// per failed write, one a second while down.
    async fn probe(&self) -> bool {
        if self.no_time_to_probe() {
            // Shutting down, with no time left to wait on a probe. The
            // store counts as down, so what failed goes to the buffer,
            // and the buffer is logged for replay when the writer stops.
            return false;
        }
        probe(&self.store, PROBE_LIMIT).await
    }

    /// Shutting down, with too little time left to wait on a probe.
    fn no_time_to_probe(&self) -> bool {
        self.shutdown
            .get()
            .is_some_and(|&hard| Instant::now() + PROBE_LIMIT + CUT_MARGIN > hard)
    }

    /// Takes `first` and whatever else is already queued (up to
    /// [`MAX_BATCH`]) and writes them: one alone as before, several in one
    /// transaction. Never waits for a batch to fill.
    async fn settle(&mut self, first: Box<Pending>) {
        let mut batch = vec![first];
        while batch.len() < MAX_BATCH {
            match self.receiver.try_recv() {
                Ok(pending) => batch.push(pending),
                Err(_) => break,
            }
        }
        self.queued.fetch_sub(batch.len(), Ordering::SeqCst);
        if batch.len() == 1 {
            for pending in batch {
                self.settle_one(pending, None).await;
            }
            return;
        }
        let (held_back, direct): (Vec<_>, Vec<_>) = batch
            .into_iter()
            .partition(|pending| self.must_buffer(pending));
        for pending in held_back {
            self.buffer(pending, None);
        }
        if !direct.is_empty() {
            self.settle_batch(direct).await;
        }
    }

    /// Down, or (recovering) a strict outage ticket whose hold may still be
    /// buffered: the settlement goes to the buffer, behind its hold. A loose
    /// one's reserve is written with its settle.
    fn must_buffer(&self, pending: &Pending) -> bool {
        let health = self.outage.health();
        let behind_its_hold = health == Health::Recovering
            && pending.admission.during_outage
            && pending.admission.enforcement == Enforcement::Strict;
        health == Health::Down || behind_its_hold
    }

    #[allow(
        clippy::vec_box,
        reason = "the queue and the outage buffer carry boxed settlements"
    )]
    async fn settle_batch(&mut self, batch: Vec<Box<Pending>>) {
        // Taken before the batch's `COMMIT` is sent: a resync that replaces
        // the copy after it may already hold the batch's changes.
        let mark = self.outage.resync_mark();
        match self
            .limited(write_batch(
                &self.store,
                &self.begin,
                &batch,
                &self.failpoints,
            ))
            .await
        {
            Ok(new) => {
                for (pending, new) in batch.iter().zip(new) {
                    if new {
                        self.outage
                            .counted_since(mark, &pending.counters(), pending.delta());
                    }
                    self.outage
                        .settlement_committed(&pending.admission, &pending.record.request_id);
                    self.outage.release(&pending.admission);
                }
            }
            Err(failure) if failure.fault() == Fault::Other => {
                // A refused row (say, a settle whose reserve is missing)
                // rolled the batch back: write them one by one, so only
                // that one is refused.
                tracing::warn!(
                    error = %failure,
                    settlements = batch.len(),
                    "a batch of settlements was refused; writing them one by one"
                );
                self.outage.event(Metric::BatchFallback);
                self.settle_each(batch, None).await;
            }
            Err(failure) => {
                // A timeout or lost connection. If the store is down, the
                // whole batch waits in the outage buffer; if not, each is
                // written on its own, and one found already written is ours
                // (the batch may have committed before its answer was lost).
                if failure.fault() == Fault::Down || !self.probe().await {
                    self.outage.mark_down(&failure);
                    for pending in batch {
                        self.buffer(pending, Some(mark));
                    }
                } else {
                    tracing::warn!(
                        error = %failure,
                        settlements = batch.len(),
                        "a batch of settlements timed out; writing them one by one"
                    );
                    self.outage.event(Metric::BatchFallback);
                    self.settle_each(batch, Some(mark)).await;
                }
            }
        }
    }

    /// The batch's settlements one by one, each request once: a repeat
    /// within the batch (a bug upstream) is only released, so the
    /// in-memory counters can't count it twice.
    #[allow(
        clippy::vec_box,
        reason = "the queue and the outage buffer carry boxed settlements"
    )]
    async fn settle_each(&mut self, batch: Vec<Box<Pending>>, attempted: Option<ResyncMark>) {
        let mut seen = HashSet::new();
        for pending in batch {
            // Out of time at shutdown: log the rest for replay by hand, as
            // `give_up` does for those still queued.
            if self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.outage.release(&pending.admission);
                lost(
                    &self.outage,
                    &pending,
                    "shutdown came before the settlement was written",
                );
                continue;
            }
            if seen.insert(pending.record.request_id.clone()) {
                self.settle_one(pending, attempted).await;
            } else {
                self.outage.release(&pending.admission);
            }
        }
    }

    /// Writes one settlement, with retries. `attempted`: an earlier
    /// attempt (a batch) may have written it already, and this is the
    /// resync mark taken before that attempt's `COMMIT`.
    async fn settle_one(&mut self, pending: Box<Pending>, attempted: Option<ResyncMark>) {
        if self.must_buffer(&pending) {
            self.buffer(pending, attempted);
            return;
        }
        // Shutting down: one attempt, so the deadline holds.
        let retries = if self.shutdown.get().is_some() {
            &[][..]
        } else {
            &RETRY_WAITS[..]
        };
        // Taken before the first `COMMIT` is sent (see `settle_batch`): an
        // earlier attempt's, if there was one.
        let mark = attempted.unwrap_or_else(|| self.outage.resync_mark());
        match self
            .write_with_retries(&pending, retries, attempted.is_some())
            .await
        {
            Ok(counted) => {
                if counted {
                    self.outage
                        .counted_since(mark, &pending.counters(), pending.delta());
                }
                self.outage
                    .settlement_committed(&pending.admission, &pending.record.request_id);
                self.outage.release(&pending.admission);
            }
            Err(failure) if failure.fault() == Fault::Other => {
                tracing::error!(error = %failure, "cannot write a settlement");
                self.outage.release(&pending.admission);
                lost(
                    &self.outage,
                    &pending,
                    "the settlement could not be written",
                );
            }
            Err(failure) => {
                if failure.fault() == Fault::Down || !self.probe().await {
                    self.outage.mark_down(&failure);
                    self.buffer(pending, Some(mark));
                } else {
                    // The store answers, but this write keeps timing out
                    // (a long lock, say): the replay retries it, so it
                    // isn't lost.
                    tracing::warn!(
                        error = %failure,
                        "a settlement timed out repeatedly while the store answers; \
                         retrying it from the buffer"
                    );
                    self.retry_later(pending, mark);
                }
            }
        }
    }

    /// Buffers `pending`; `attempted`: an attempt may have written it,
    /// with the resync mark taken before its `COMMIT`.
    fn buffer(&self, pending: Box<Pending>, attempted: Option<ResyncMark>) {
        if let Err(pending) = self.outage.buffer(pending, attempted) {
            lost(&self.outage, &pending, "the outage buffer is full");
        }
    }

    /// Keeps `pending` for the replay after attempts that may have written
    /// it, the first after `mark`.
    fn retry_later(&self, pending: Box<Pending>, mark: ResyncMark) {
        if let Err(pending) = self.outage.retry_later(pending, mark) {
            lost(&self.outage, &pending, "the outage buffer is full");
        }
    }

    async fn replay_one(&mut self) {
        let Some(entry) = self.outage.next() else {
            self.outage.try_up();
            return;
        };
        let written = match &entry {
            Buffered::Hold(hold) => {
                self.limited(write_hold(&self.store, &self.begin, hold, &self.failpoints))
                    .await
            }
            Buffered::Settle(pending) => self
                .limited(write(&self.store, &self.begin, pending, &self.failpoints))
                .await
                .map(|_| ()),
        };
        match written {
            Ok(()) => {
                match &entry {
                    Buffered::Settle(pending) => self
                        .outage
                        .settlement_committed(&pending.admission, &pending.record.request_id),
                    Buffered::Hold(hold) => self.outage.hold_written(&hold.request_id),
                }
                self.outage.replayed();
                self.outage.try_up();
            }
            Err(failure) if failure.fault() == Fault::Other => {
                self.outage.replayed();
                tracing::error!(error = %failure, "cannot replay a buffered ledger write");
                abandoned(
                    &self.outage,
                    &entry,
                    "the buffered write could not be replayed",
                );
                self.outage.try_up();
            }
            Err(failure) => {
                self.outage.put_back(entry);
                if failure.fault() == Fault::Down || !self.probe().await {
                    self.outage.mark_down(&failure);
                } else {
                    // The store answers probes but this write keeps failing:
                    // replay is stuck. Counted and logged (throttled) so an
                    // operator can see it; the entry is retried.
                    self.outage.event(Metric::ReplayBusy);
                    if let Some(suppressed) = REPLAY_BUSY_LOG.allow() {
                        tracing::warn!(
                            error = %failure,
                            suppressed,
                            "a buffered ledger write keeps failing as busy while the store \
                             answers; retrying"
                        );
                    }
                    tokio::time::sleep(REPLAY_BACKOFF).await;
                }
            }
        }
    }

    /// `write`, bounded on the client side by the timing's write limit,
    /// and at shutdown by [`CUT_MARGIN`] before `finish` returns, so a
    /// write cut short is still logged for replay (it may have committed;
    /// the ledger's unique request IDs make a replay harmless). A shutdown
    /// that begins while the write is under way cuts it too: otherwise a
    /// write with more of its limit left than `finish` was given would be
    /// aborted with the task, and its settlement lost unlogged.
    async fn limited<T>(
        &self,
        write: impl Future<Output = Result<T, sqlx::Error>>,
    ) -> Result<T, WriteFailure> {
        // Registered before `shutdown` is read, so a `finish` between the
        // read and the wait still wakes it.
        let stopping = self.stopping.notified();
        tokio::pin!(stopping);
        stopping.as_mut().enable();
        let mut until = Instant::now() + self.timing.write_limit();
        let mut watching = true;
        if let Some(&hard) = self.shutdown.get() {
            until = until.min(cut_at(hard));
            watching = false;
        }
        tokio::pin!(write);
        loop {
            tokio::select! {
                biased;
                result = &mut write => return result.map_err(WriteFailure::Database),
                () = tokio::time::sleep_until(until) => return Err(WriteFailure::TimedOut),
                () = &mut stopping, if watching => {
                    watching = false;
                    if let Some(&hard) = self.shutdown.get() {
                        until = until.min(cut_at(hard));
                    }
                }
            }
        }
    }

    /// Writes with retries. Returns whether this writer's change reached
    /// the counters: a settlement found already written after a failed
    /// attempt counts as ours (that attempt committed but its answer was
    /// lost; a single instance settles each request once).
    async fn write_with_retries(
        &self,
        pending: &Pending,
        retries: &[Duration],
        mut failed_before: bool,
    ) -> Result<bool, WriteFailure> {
        let mut result = self
            .limited(write(&self.store, &self.begin, pending, &self.failpoints))
            .await;
        for &wait in retries {
            // A shutdown that began during the first attempt allows no more.
            if self.shutdown.get().is_some() {
                break;
            }
            match &result {
                Err(failure) if failure.fault() != Fault::Other => {
                    failed_before = true;
                    self.outage.event(Metric::WriteRetry);
                    tokio::time::sleep(wait).await;
                    result = self
                        .limited(write(&self.store, &self.begin, pending, &self.failpoints))
                        .await;
                }
                _ => break,
            }
        }
        result.map(|written| written || failed_before)
    }

    /// Out of time: logs every settlement queued or buffered, for replay
    /// by hand, with the total.
    fn give_up(&mut self) {
        let mut queued = Vec::new();
        while let Ok(pending) = self.receiver.try_recv() {
            self.queued.fetch_sub(1, Ordering::SeqCst);
            queued.push(*pending);
        }
        log_lost(&self.outage, queued);
    }
}

/// Logs each settlement in `queued` and each write left in the buffer,
/// for replay by hand, then the count and amount lost.
fn log_lost(outage: &Outage, queued: Vec<Pending>) {
    let mut count = 0_usize;
    let mut micros = 0_i64;
    for pending in queued {
        lost(
            outage,
            &pending,
            "shutdown came before the settlement was written",
        );
        count += 1;
        micros = micros.saturating_add(pending.settlement.amount.get());
    }
    for entry in outage.abandon() {
        abandoned(
            outage,
            &entry,
            "shutdown came before the buffered write was replayed",
        );
        count += 1;
        micros = micros.saturating_add(entry.micros());
    }
    if count > 0 {
        tracing::error!(
            entries = count,
            amount_micros = micros,
            "ledger writes lost at shutdown; each is logged above for replay by hand"
        );
    }
}

/// Logs a buffered write that won't be made, and counts it lost.
fn abandoned(outage: &Outage, entry: &Buffered, why: &'static str) {
    match entry {
        Buffered::Settle(pending) => lost(outage, pending, why),
        Buffered::Hold(hold) => {
            outage.event(Metric::SettlementLost);
            let identity = &hold.identity;
            let admission = &hold.admission;
            #[cfg(feature = "mcp")]
            tracing::error!(
                request_id = hold.request_id.as_str(),
                org_id = %identity.org_id,
                team_id = %identity.team_id,
                membership_id = %identity.membership_id,
                key_id = %identity.key_id,
                started_at = %admission.started_at,
                provider = admission.provider(),
                held_micros = admission.held.get(),
                held_tokens = admission.held_tokens,
                held_tool_calls = admission.held_tool_calls,
                "{why}: a strict hold taken during the outage is not counted, nor is its \
                 settlement (which needs the hold's reserve entry)"
            );
            #[cfg(not(feature = "mcp"))]
            tracing::error!(
                request_id = hold.request_id.as_str(),
                org_id = %identity.org_id,
                team_id = %identity.team_id,
                membership_id = %identity.membership_id,
                key_id = %identity.key_id,
                started_at = %admission.started_at,
                provider = admission.provider(),
                held_micros = admission.held.get(),
                held_tokens = admission.held_tokens,
                "{why}: a strict hold taken during the outage is not counted, nor is its \
                 settlement (which needs the hold's reserve entry)"
            );
        }
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// A write that failed, or ran past the timing's write limit.
enum WriteFailure {
    Database(sqlx::Error),
    TimedOut,
}

impl WriteFailure {
    fn fault(&self) -> Fault {
        match self {
            Self::Database(error) => fault(error),
            Self::TimedOut => Fault::Busy,
        }
    }
}

impl std::fmt::Display for WriteFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Database(error) => error.fmt(f),
            Self::TimedOut => f.write_str("the write timed out"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use super::*;
    use crate::shutdown::ShutdownClock;

    /// A writer whose task never ends, as one stuck in a write would be,
    /// and the receiver of the deadline `finish` sends it.
    fn stalled(grace: Duration) -> (LedgerWriter, oneshot::Receiver<Instant>) {
        let (stop, stopped) = oneshot::channel();
        let writer = LedgerWriter {
            task: tokio::spawn(pending()),
            queued: Arc::new(AtomicUsize::new(3)),
            outage: Arc::new(Outage::new(16)),
            stop,
            shutdown: Arc::new(OnceLock::new()),
            stopping: Arc::new(Notify::new()),
            grace,
        };
        (writer, stopped)
    }

    #[test]
    fn a_write_started_at_the_end_of_a_full_drain_gets_its_whole_limit() {
        // Arrange: production timing, and the flush a full drain leaves.
        let timing = WriterTiming::default();
        let flush = crate::shutdown::DEADLINE - crate::shutdown::DRAIN_LIMIT;

        // Act
        let needed = timing.write_limit() + CUT_MARGIN;

        // Assert: such a write is never cut by the shutdown, only by its
        // own limit (a write under way is cut either way: `limited`).
        assert!(needed <= flush, "{needed:?} > {flush:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn finish_returns_within_its_budget_even_when_the_writer_is_stuck() {
        // Arrange
        let (writer, _stopped) = stalled(Duration::from_secs(3));
        let started = Instant::now();

        // Act
        writer.finish(Duration::from_secs(5)).await;

        // Assert
        assert_eq!(started.elapsed(), Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn finish_keeps_the_grace_inside_its_budget() {
        // Arrange
        let (writer, stopped) = stalled(Duration::from_secs(3));
        let started = Instant::now();

        // Act
        writer.finish(Duration::from_secs(5)).await;

        // Assert: new writes stop 3 s before the budget ends, so the write
        // under way then can finish inside it.
        let write_by = stopped.await.expect("finish sends a deadline");
        assert_eq!(write_by - started, Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn a_budget_shorter_than_the_grace_stops_new_writes_at_once() {
        // Arrange
        let (writer, stopped) = stalled(Duration::from_secs(3));
        let started = Instant::now();

        // Act
        writer.finish(Duration::from_secs(1)).await;

        // Assert
        assert_eq!(stopped.await.expect("a deadline"), started);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn after_a_full_drain_the_writer_may_still_start_writes_for_two_and_a_half_seconds() {
        // Arrange
        let (writer, stopped) = stalled(WriterTiming::default().finish_grace());
        let started = Instant::now();

        // Act
        writer
            .finish(crate::shutdown::DEADLINE - crate::shutdown::DRAIN_LIMIT)
            .await;

        // Assert
        let write_by = stopped.await.expect("a deadline");
        assert_eq!(write_by - started, Duration::from_millis(2_500));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stuck_drain_and_a_stuck_writer_end_within_the_shutdown_deadline() {
        // Arrange: the production grace, and a drain that never finishes.
        let (writer, _stopped) = stalled(WriterTiming::default().finish_grace());
        let clock = ShutdownClock::start();
        let signalled = Instant::now();

        // Act
        let drained = tokio::time::timeout_at(clock.drain_ends(), pending::<()>()).await;
        writer.finish(clock.remaining()).await;

        // Assert
        assert!(drained.is_err(), "the drain was cut off");
        assert!(signalled.elapsed() <= Duration::from_millis(9_500));
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn abandoned_tool_call_hold_logs_held_tool_calls() {
        use std::sync::Mutex;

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

        // Arrange: a buffered outage hold for an unpriced tool call (1 call, $0).
        let outage = Outage::new(10);
        let admission = crate::budget::Admission {
            enforcement: crate::policy::Enforcement::Strict,
            started_at: time::UtcDateTime::UNIX_EPOCH,
            estimate: crate::pricing::Estimate {
                input_tokens: 0,
                output_tokens: 0,
                web_searches: 0,
                web_fetches: 0,
            },
            estimated_cost: crate::money::Micros::ZERO,
            held: crate::money::Micros::ZERO,
            held_tokens: 0,
            held_tool_calls: 1,
            model_listed: false,
            unpriced: true,
            prices: None,
            tool_call: Some(crate::budget::ToolCallTicket {
                server: "search".into(),
                price: None,
            }),
            over_limit: false,
            during_outage: true,
            far_zone: false,
            view: crate::budget::BudgetView::default(),
            fallbacks: Vec::new(),
        };
        let hold = super::super::outage::OutageHold {
            request_id: "req_abandoned_hold".into(),
            identity: crate::record::test_support::alice(),
            model: Some("web".into()),
            admission,
        };
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let writer = Arc::clone(&captured);
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || Captured(Arc::clone(&writer)))
            .finish();

        // Act
        tracing::subscriber::with_default(subscriber, || {
            abandoned(&outage, &Buffered::Hold(Box::new(hold)), "test abandoned");
        });

        // Assert
        let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
        assert!(text.contains(r#""held_tool_calls":1"#), "{text}");
    }
}
