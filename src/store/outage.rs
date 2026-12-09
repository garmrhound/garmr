//! The `allow` outage policy (ADR 0004): while Postgres is down, admit from
//! an in-memory copy of the spend counters and buffer every ledger write,
//! then replay the buffer in order when Postgres is back.
//!
//! **The in-memory counters.** Loaded for the current periods at startup,
//! then moved by every change this gateway makes: a strict hold once its
//! reservation commits, a settlement once it is written or buffered.
//! Garmr runs as one instance (milestone 4 adds more), so nothing else
//! writes the counters and the copy stays exact. Changes are added, never
//! overwritten, so their order doesn't matter.
//!
//! **Resync (milestone 5a).** Several gateways share one Postgres, so
//! each one's copy misses the others' spend. The resync task
//! ([`super::resync`]) reads every current counter about once a second and
//! replaces the copy with it; a change this gateway makes while the read is
//! under way is added again on top, so the copy may over-count until the
//! next resync, never under-count. It replaces nothing unless the store is
//! up: while down or recovering, the copy holds buffered spend Postgres
//! lacks. Loose admission judges by the copy while the last resync is
//! fresh, and by Postgres otherwise.
//!
//! **Health.** `Up`: Postgres serves every request. `Down`: a connection
//! failed (or a busy error was followed by a failed probe); admission uses
//! the in-memory counters (under `allow`) or refuses (under `block`), and
//! the writer probes every second. `Recovering`: the probe succeeded and
//! the writer is replaying the buffer; requests are written to Postgres
//! again but judged by the in-memory counters, which include the buffered
//! spend, so the buffer only shrinks. Up again once it is empty and its
//! last write is done.
//!
//! **The buffer.** Bounded. A request admitted during an outage takes a
//! slot for its later settlement, and a strict one another for its hold,
//! so its settlement always fits. When the slots run out, every request
//! under `allow` gets a 503 until the buffer drains. A settlement of a
//! request admitted before the outage needs a free slot, or is lost (and
//! logged). A settlement whose writes kept timing out while the store
//! answered probes goes to the buffer too, unflagged, and is replayed like
//! the rest; it also needs a free slot. The buffer is lost if Garmr stops
//! before Postgres is back; each entry is logged for replay by hand.

use std::{
    collections::{HashMap, VecDeque},
    fmt::Display,
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, atomic::AtomicUsize},
    time::{Duration, Instant},
};

use time::{Date, UtcDateTime};
use tokio::sync::Notify;
use uuid::Uuid;

use super::{
    PgStore,
    backlog::{Backlog, Slot},
    check::{Charge, Check, Judged},
    counters::{CounterKey, Counters, Spent, SpentBy},
    far_zone::FarZone,
    ledger::Pending,
    spend::SpendCounters,
};
use crate::{
    budget::{Admission, AdmitError, settle::DURING_OUTAGE_FLAG},
    control::AlreadySet,
    identity::Identity,
    metrics::{Event, Metrics, Refusal},
    period::{Period, PeriodStarts},
    policy::Enforcement,
};

/// The smallest buffer: one strict request's hold and settlement.
pub const MIN_OUTAGE_BUFFER: usize = 2;

/// Whether Postgres is serving budget checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Up,
    Down,
    Recovering,
}

/// A strict hold taken during an outage, to be written as its `reserve`.
pub(super) struct OutageHold {
    pub(super) request_id: String,
    pub(super) identity: Arc<Identity>,
    /// The model the request asked for, as a label.
    pub(super) model: Option<String>,
    pub(super) admission: Admission,
}

/// Whether a request's charge is already in the in-memory counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Counted {
    No,
    Yes,
}

/// Why a settlement goes to the buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// The store is down (or recovering, and its hold is buffered).
    ForOutage,
    /// The store is up, but its writes kept timing out.
    ToRetry,
}

/// A ledger write waiting for Postgres.
pub(super) enum Buffered {
    Hold(OutageHold),
    Settle(Box<Pending>),
}

impl Buffered {
    /// What it counts against the budgets, for the shutdown log.
    pub(super) fn micros(&self) -> i64 {
        match self {
            Self::Hold(hold) => hold.admission.held.get(),
            Self::Settle(pending) => pending.settlement.amount.get(),
        }
    }
}

/// Shared by the budget gate, the ledger sink and the writer.
pub struct Outage {
    inner: Mutex<Inner>,
    /// Wakes the writer: the store went down, a write was buffered while
    /// up, or a busy error needs a probe.
    wake: Notify,
    capacity: usize,
    /// The settlement queue's backlog, once the ledger has registered it.
    backlog: OnceLock<Backlog>,
    /// Where refusals and failures are counted, once `main` attaches it.
    /// Everything that shares this outage state (the gate, the ledger sink
    /// and the writer) counts through it.
    metrics: OnceLock<Arc<Metrics>>,
    /// Strict's far zone, once the gate has one: the writer settles a
    /// far-zone request's hold there after its settlement commits.
    far_zone: OnceLock<Arc<FarZone>>,
}

/// The outage state and the settlement backlog at one instant, for metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutageStats {
    pub health: Health,
    /// How long the store has been down or recovering; `None` while up.
    pub unhealthy_for: Option<Duration>,
    /// Ledger writes waiting for Postgres.
    pub buffered: usize,
    /// Buffer slots taken: buffered, being replayed, and kept for settlements.
    pub buffer_used: usize,
    pub buffer_capacity: usize,
    /// The buffer is refusing new requests.
    pub buffer_full: bool,
    /// Settlements queued for the writer.
    pub settle_queued: usize,
    /// Admitted requests whose settlement isn't queued yet.
    pub settle_in_flight: usize,
    /// Queued plus in flight at which admission pushes back.
    pub settle_high_water: usize,
    /// Since the last resync replaced the in-memory counters; `None`
    /// before the first, or with no resync task.
    pub resync_age: Option<Duration>,
}

struct Inner {
    health: Health,
    down_since: Option<Instant>,
    buffer: VecDeque<Buffered>,
    /// Buffered writes taken out for replay and not yet written; they keep
    /// their slots until then.
    in_flight: usize,
    /// Slots kept for the settlements of requests admitted during an
    /// outage and not yet settled.
    promised: usize,
    /// The buffer is full; logged once until it has room again.
    full: bool,
    /// A busy error asked the writer to probe the store.
    suspected: bool,
    mirror: SpendCounters,
    /// The resync, once its task has started.
    resync: Option<ResyncState>,
    /// Strict holds counted in memory whose reservation's commit isn't
    /// answered yet, by ticket: a resync's read may miss them, so each read
    /// adds them again on top.
    uncommitted: HashMap<u64, Uncommitted>,
    next_hold: u64,
}

/// A strict hold counted in memory before its commit is answered.
#[derive(Clone)]
struct Uncommitted {
    counters: Vec<CounterKey>,
    micros: i64,
    tokens: i64,
}

/// A strict hold counted in memory ahead of its commit
/// ([`Outage::count_hold`]): settled by [`Outage::hold_committed`] or
/// [`Outage::hold_rolled_back`].
#[derive(Debug, PartialEq, Eq)]
#[must_use]
pub(super) struct HoldTicket(u64);

/// Where the resync stands.
struct ResyncState {
    /// Past this age, the copy is stale and loose admission asks Postgres.
    deadline: Duration,
    /// When the last resync replaced the copy.
    last: Option<Instant>,
    /// Changes made while a read is under way, by counter, added again
    /// once the read replaces the copy. `None` between reads, and dropped
    /// (spoiling the read) when the store leaves `Up` during one: memory
    /// then takes changes Postgres may not have yet, outside this record.
    during_read: Option<HashMap<CounterKey, Spent>>,
    /// When the read under way began: the copy it gives is as old as that.
    read_began: Option<Instant>,
    /// `read_began` on the wall clock, for the budget endpoint's `as_of`.
    read_began_at: Option<UtcDateTime>,
    /// `last` on the wall clock: when the copy's spend was read.
    last_at: Option<UtcDateTime>,
}

impl Inner {
    /// The store left `Up` while a read may be under way: that read must
    /// not replace the copy, which from now on takes outage admissions and
    /// buffered writes that Postgres may not have when it answers.
    fn spoil_resync_read(&mut self) {
        if let Some(resync) = self.resync.as_mut() {
            resync.during_read = None;
        }
    }

    /// During a resync's read, keeps a change to add again once the read
    /// replaces the copy. Only increases: the read may or may not include
    /// the change, and adding an increase twice over-counts, while adding a
    /// decrease twice would under-count. A decrease the read missed is
    /// over-counted until the next resync.
    fn keep_for_read(&mut self, keys: &[CounterKey], micros: i64, tokens: i64) {
        let Some(during) = self
            .resync
            .as_mut()
            .and_then(|resync| resync.during_read.as_mut())
        else {
            return;
        };
        let (micros, tokens) = (micros.max(0), tokens.max(0));
        if micros == 0 && tokens == 0 {
            return;
        }
        for key in keys {
            let change = during.entry(*key).or_default();
            change.micros = change.micros.saturating_add(micros);
            change.tokens = change.tokens.saturating_add(tokens);
        }
    }

    fn used(&self) -> usize {
        self.buffer.len() + self.in_flight + self.promised
    }
}

impl Outage {
    /// An outage state with room for `capacity` buffered writes (at least
    /// [`MIN_OUTAGE_BUFFER`]) and no spend counted yet.
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        Self {
            inner: Mutex::new(Inner {
                health: Health::Up,
                down_since: None,
                buffer: VecDeque::new(),
                in_flight: 0,
                promised: 0,
                full: false,
                suspected: false,
                mirror: SpendCounters::default(),
                resync: None,
                uncommitted: HashMap::new(),
                next_hold: 0,
            }),
            wake: Notify::new(),
            capacity: capacity.max(MIN_OUTAGE_BUFFER),
            backlog: OnceLock::new(),
            metrics: OnceLock::new(),
            far_zone: OnceLock::new(),
        }
    }

    /// Settles far-zone holds in `zone` from now on: the gate admits from
    /// it, and the writer settles there. Called once.
    ///
    /// # Errors
    ///
    /// A far zone is already attached. The first stays: a second would
    /// admit holds the writer never releases, so startup must stop.
    pub fn attach_far_zone(&self, zone: Arc<FarZone>) -> Result<(), AlreadySet> {
        self.far_zone
            .set(zone)
            .map_err(|_| AlreadySet::new("a far zone on the outage state"))
    }

    /// A settlement is in Postgres (written now, or found already
    /// written): a far-zone request's hold leaves memory. Never call it for
    /// one that is lost or still buffered.
    pub(super) fn settlement_committed(&self, admission: &Admission, request_id: &str) {
        if admission.far_zone
            && let Some(zone) = self.far_zone.get()
        {
            zone.settle_request(request_id);
        }
    }

    /// Counts refusals and failures in `metrics` from now on. Called once.
    pub fn attach_metrics(&self, metrics: Arc<Metrics>) {
        if self.metrics.set(metrics).is_err() {
            tracing::error!("metrics were attached to the outage state twice; keeping the first");
        }
    }

    /// Counts a refusal, if metrics are attached.
    pub(super) fn refused(&self, reason: Refusal) {
        if let Some(metrics) = self.metrics.get() {
            metrics.refused(reason);
        }
    }

    /// Counts a failure, if metrics are attached.
    pub(super) fn event(&self, event: Event) {
        if let Some(metrics) = self.metrics.get() {
            metrics.event(event);
        }
    }

    /// The outage state now, read under one lock, and the backlog (atomics,
    /// read just before).
    #[must_use]
    pub fn stats(&self) -> OutageStats {
        let (settle_queued, settle_in_flight, settle_high_water) =
            self.backlog.get().map_or((0, 0, 0), Backlog::stats);
        let inner = self.lock();
        OutageStats {
            health: inner.health,
            unhealthy_for: inner.down_since.map(|since| since.elapsed()),
            buffered: inner.buffer.len(),
            buffer_used: inner.used(),
            buffer_capacity: self.capacity,
            buffer_full: inner.full,
            settle_queued,
            settle_in_flight,
            settle_high_water,
            resync_age: inner
                .resync
                .as_ref()
                .and_then(|resync| resync.last)
                .map(|last| last.elapsed()),
        }
    }

    /// An outage state whose in-memory counters start from the current
    /// periods' spend in Postgres. Called once, before serving.
    ///
    /// # Errors
    ///
    /// Any database error reading the counters.
    pub async fn load(store: &PgStore, capacity: usize) -> Result<Arc<Self>, sqlx::Error> {
        let starts = PeriodStarts::at(UtcDateTime::now());
        let (periods, dates): (Vec<&str>, Vec<Date>) = Period::ALL
            .iter()
            .map(|&period| (period.as_str(), starts.get(period)))
            .unzip();
        let rows: Vec<(Uuid, String, Date, i64, i64)> = sqlx::query_as(
            "SELECT subject_id, period, period_start, spent_micros, spent_tokens
             FROM spend_counters
             WHERE (period, period_start) IN (SELECT * FROM unnest($1::text[], $2::date[]))",
        )
        .bind(&periods)
        .bind(&dates)
        .fetch_all(store.pool())
        .await?;
        let outage = Self::new(capacity);
        outage.seed(
            rows.into_iter()
                .filter_map(|(subject, period, start, micros, tokens)| {
                    let period = Period::from_stored(&period)?;
                    Some(((subject, period, start), Spent { micros, tokens }))
                }),
        );
        Ok(Arc::new(outage))
    }

    /// Whether Postgres is serving budget checks.
    #[must_use]
    pub fn health(&self) -> Health {
        self.lock().health
    }

    /// Ledger writes waiting for Postgres.
    #[must_use]
    pub fn buffered(&self) -> usize {
        self.lock().buffer.len()
    }

    /// Slots kept for requests admitted during an outage and not yet
    /// settled.
    #[must_use]
    pub fn kept_slots(&self) -> usize {
        self.lock().promised
    }

    /// Watches the settlement queue (`queued` of `capacity`), so admission
    /// can push back before it fills. The ledger calls this once.
    pub(super) fn watch_settle_queue(&self, queued: Arc<AtomicUsize>, capacity: usize) {
        if self.backlog.set(Backlog::new(queued, capacity)).is_err() {
            tracing::error!("a second settlement queue was registered; ignoring it");
        }
    }

    /// Keeps room in the settlement queue for a request about to be
    /// admitted (`backlog`), or refuses (a retryable 503) when settlements
    /// are backing up: a settlement that might not fit in the queue would
    /// lose a loose request's spend. Never refused while the store is down:
    /// the writer pauses to probe, settlements wait for it, and the outage
    /// policy (and the buffer's own slots) decide.
    pub(super) fn reserve_settlement(&self) -> Option<Slot<'_>> {
        let Some(backlog) = self.backlog.get() else {
            return Some(Slot::NONE);
        };
        backlog.reserve(self.health() != Health::Down)
    }

    /// A request's settlement was queued, or given up on.
    pub(super) fn settlement_handed_over(&self) {
        if let Some(backlog) = self.backlog.get() {
            backlog.handed_over();
        }
    }

    /// Sets counters' spend outright (startup only).
    pub(super) fn seed(&self, spent: impl IntoIterator<Item = (CounterKey, Spent)>) {
        self.lock().mirror.extend(spent);
    }

    /// One in-memory counter's spend, as (micro-dollars, tokens): what
    /// admission judges by during an outage. Tests only, so the settlement
    /// guarantee's tests can check memory as well as Postgres.
    #[cfg(feature = "failpoints")]
    #[must_use]
    pub fn spent_in_memory(
        &self,
        subject: uuid::Uuid,
        period: crate::period::Period,
        start: time::Date,
    ) -> (i64, i64) {
        let spent = self.lock().mirror.get(&(subject, period, start));
        (spent.micros, spent.tokens)
    }

    /// The in-memory spend of the nine counters.
    pub(super) fn spent(&self, counters: &Counters) -> SpentBy {
        self.lock().mirror.spent(counters)
    }

    /// The connection to the store failed. Wakes the writer to probe it.
    pub(super) fn mark_down(&self, why: &dyn Display) {
        let mut inner = self.lock();
        if inner.health == Health::Down {
            return;
        }
        inner.health = Health::Down;
        inner.spoil_resync_read();
        inner.down_since.get_or_insert_with(Instant::now);
        let buffered = inner.buffer.len();
        drop(inner);
        self.event(Event::StoreDown);
        tracing::error!(
            error = %why,
            buffered,
            "budget store unavailable: admitting from memory where the outage policy is \
             allow (refusing where it is block) and buffering ledger writes until it is back"
        );
        self.wake.notify_one();
    }

    /// A busy error: the store may be down, or just slow. Asks the writer
    /// to probe it on a fresh connection.
    pub(super) fn suspect(&self) {
        let mut inner = self.lock();
        if inner.health == Health::Up && !inner.suspected {
            inner.suspected = true;
            drop(inner);
            self.wake.notify_one();
        }
    }

    /// Whether a probe was asked for since the last call.
    pub(super) fn take_suspicion(&self) -> bool {
        std::mem::take(&mut self.lock().suspected)
    }

    /// Moves the in-memory counters, for a change committed (or about to
    /// be) to Postgres. During a resync's read, also kept to add again.
    pub(super) fn counted(&self, counters: &Counters, micros: i64, tokens: i64) {
        let mut inner = self.lock();
        inner.mirror.add(counters, micros, tokens);
        inner.keep_for_read(counters.entries(), micros, tokens);
    }

    /// Counts a strict hold in memory before its reservation commits, so
    /// the next request on these counters sees it. Until its commit is
    /// answered, every resync read adds it again on top (the read may or
    /// may not include it: over, never under).
    pub(super) fn count_hold(&self, counters: &Counters, micros: i64, tokens: i64) -> HoldTicket {
        let mut inner = self.lock();
        inner.mirror.add(counters, micros, tokens);
        inner.keep_for_read(counters.entries(), micros, tokens);
        let ticket = inner.next_hold;
        inner.next_hold = inner.next_hold.wrapping_add(1);
        inner.uncommitted.insert(
            ticket,
            Uncommitted {
                counters: counters.entries().to_vec(),
                micros,
                tokens,
            },
        );
        HoldTicket(ticket)
    }

    /// Nobody can say whether the hold's reservation committed: it may
    /// still commit after any later read, so it stays among the unanswered
    /// holds every resync adds again, counted in memory until restart (as
    /// `docs/limitations.md` says of such a hold).
    pub(super) fn hold_unanswered(&self, ticket: HoldTicket) {
        let HoldTicket(_kept) = ticket;
    }

    /// The hold's reservation committed.
    pub(super) fn hold_committed(&self, ticket: HoldTicket) {
        self.lock().uncommitted.remove(&ticket.0);
    }

    /// The hold's reservation rolled back: it leaves memory.
    pub(super) fn hold_rolled_back(&self, ticket: HoldTicket, counters: &Counters) {
        let mut inner = self.lock();
        if let Some(hold) = inner.uncommitted.remove(&ticket.0) {
            inner.mirror.add(counters, -hold.micros, -hold.tokens);
        }
    }

    /// The resync task has started: from now on loose admission may judge
    /// by memory while the last resync is younger than `deadline`.
    pub(super) fn start_resync(&self, deadline: Duration) {
        self.lock().resync = Some(ResyncState {
            deadline,
            last: None,
            during_read: None,
            read_began: None,
            read_began_at: None,
            last_at: None,
        });
    }

    /// A resync's read is about to start: keep every change from now on.
    /// Returns whether a read may start: only while the store is up (the
    /// copy otherwise holds buffered spend Postgres lacks).
    pub(super) fn begin_resync_read(&self) -> bool {
        let mut inner = self.lock();
        if inner.health != Health::Up {
            return false;
        }
        let Some(resync) = inner.resync.as_mut() else {
            return false;
        };
        resync.during_read = Some(HashMap::new());
        resync.read_began = Some(Instant::now());
        resync.read_began_at = Some(UtcDateTime::now());
        // Holds counted before the read whose commit may land after it.
        let holds: Vec<Uncommitted> = inner.uncommitted.values().cloned().collect();
        for hold in holds {
            inner.keep_for_read(&hold.counters, hold.micros, hold.tokens);
        }
        true
    }

    /// The read failed: forget the changes kept for it.
    pub(super) fn abandon_resync_read(&self) {
        if let Some(resync) = self.lock().resync.as_mut() {
            resync.during_read = None;
        }
    }

    /// A resync's read came back with `spent`, every counter of the
    /// periods `starts` names: replaces the copy with it, plus the changes
    /// made since the read began. Only while the store is up, or the copy
    /// would lose buffered spend; returns whether it replaced the copy.
    pub(super) fn finish_resync_read(
        &self,
        starts: PeriodStarts,
        spent: impl IntoIterator<Item = (CounterKey, Spent)>,
    ) -> bool {
        let mut inner = self.lock();
        let health = inner.health;
        let Some(during) = inner
            .resync
            .as_mut()
            .and_then(|resync| resync.during_read.take())
        else {
            return false;
        };
        if health != Health::Up {
            return false;
        }
        inner.mirror.replace(starts, spent);
        for (key, change) in during {
            inner.mirror.add_to(key, change.micros, change.tokens);
        }
        if let Some(resync) = inner.resync.as_mut() {
            resync.last = resync.read_began.take().or_else(|| Some(Instant::now()));
            resync.last_at = resync
                .read_began_at
                .take()
                .or_else(|| Some(UtcDateTime::now()));
        }
        true
    }

    /// Whether the budget endpoint answers from memory, and as of when:
    /// `Some(when the copy's read began)` while the store is up and the copy
    /// is fresh (as [`Self::resync_fresh`]), `None` while it is up and the
    /// copy stale or never read (Postgres answers). While the store is down
    /// or recovering memory is the only answer: `Some` of the last resync's
    /// read, the others' spend being as old as that (this gateway's own
    /// since then is counted), or `Some(now)` with no resync yet.
    pub(super) fn memory_as_of(&self) -> Option<UtcDateTime> {
        let inner = self.lock();
        let resync = inner.resync.as_ref();
        if inner.health != Health::Up {
            return Some(
                resync
                    .and_then(|resync| resync.last_at)
                    .unwrap_or_else(UtcDateTime::now),
            );
        }
        let resync = resync?;
        let fresh = resync
            .last
            .is_some_and(|last| last.elapsed() <= resync.deadline);
        if fresh { resync.last_at } else { None }
    }

    /// Whether the copy is fresh enough to admit loose requests from: a
    /// resync replaced it within its deadline.
    pub(super) fn resync_fresh(&self) -> bool {
        self.lock().resync.as_ref().is_some_and(|resync| {
            resync
                .last
                .is_some_and(|last| last.elapsed() <= resync.deadline)
        })
    }

    /// Admits a request from memory: if the buffer has room for its writes
    /// (a strict `hold` and the later settlement), judges it against the
    /// in-memory counters and holds `charge` there. Returns whether an
    /// `alert` limit was passed and what is left once `charge` is held.
    pub(super) fn admit(
        &self,
        check: &Check,
        enforcement: Enforcement,
        charge: Charge,
        hold: Option<OutageHold>,
    ) -> Result<Judged, AdmitError> {
        self.admit_from_memory(check, enforcement, charge, hold, Counted::No)
    }

    /// As [`Self::admit`], for a request whose `charge` the in-memory
    /// counters already count: a reservation whose commit outcome is
    /// unknown, so Postgres may hold it. Judged as if not yet held and
    /// counted once; refused, it stays counted.
    pub(super) fn admit_counted(
        &self,
        check: &Check,
        enforcement: Enforcement,
        charge: Charge,
        hold: Option<OutageHold>,
    ) -> Result<Judged, AdmitError> {
        self.admit_from_memory(check, enforcement, charge, hold, Counted::Yes)
    }

    fn admit_from_memory(
        &self,
        check: &Check,
        enforcement: Enforcement,
        charge: Charge,
        hold: Option<OutageHold>,
        counted: Counted,
    ) -> Result<Judged, AdmitError> {
        let mut inner = self.lock();
        let slots = 1 + usize::from(hold.is_some());
        if inner.used() + slots > self.capacity {
            let first = !std::mem::replace(&mut inner.full, true);
            drop(inner);
            if first {
                tracing::error!(
                    capacity = self.capacity,
                    "the outage buffer is full: refusing requests until Postgres is back and \
                     the buffer drains"
                );
            }
            self.refused(Refusal::BufferFull);
            return Err(AdmitError::StoreUnavailable);
        }
        inner.full = false;
        let (micros, tokens) = (charge.micros.get(), charge.tokens_stored());
        let spent = inner.mirror.spent(&check.counters);
        let spent = match counted {
            Counted::Yes => spent.without(micros, tokens),
            Counted::No => spent,
        };
        let judged = check.assess(enforcement, charge, &spent)?;
        let over_limit = judged.over_limit;
        if counted == Counted::No {
            inner.mirror.add(&check.counters, micros, tokens);
        }
        inner.promised += 1;
        if let Some(hold) = hold {
            let admission = Admission {
                over_limit,
                ..hold.admission
            };
            self.push(&mut inner, Buffered::Hold(OutageHold { admission, ..hold }));
        }
        Ok(judged)
    }

    /// Buffers a settlement, flagged `during_outage`, and moves the
    /// in-memory counters by it. A request admitted during the outage uses
    /// its kept slot; any other needs a free one, or is handed back.
    pub(super) fn buffer(&self, pending: Box<Pending>) -> Result<(), Box<Pending>> {
        self.keep(pending, Kept::ForOutage)
    }

    /// Buffers a settlement whose writes kept timing out while the store
    /// answered probes, so the replay writes it rather than it being lost,
    /// and moves the in-memory counters by it. Not flagged: there was no
    /// outage. Needs a free slot (or one it kept), or is handed back.
    pub(super) fn retry_later(&self, pending: Box<Pending>) -> Result<(), Box<Pending>> {
        self.keep(pending, Kept::ToRetry)
    }

    fn keep(&self, mut pending: Box<Pending>, kept: Kept) -> Result<(), Box<Pending>> {
        let mut inner = self.lock();
        if pending.admission.during_outage {
            inner.promised = inner.promised.saturating_sub(1);
        } else if inner.used() >= self.capacity {
            return Err(pending);
        }
        if kept == Kept::ForOutage && !pending.settlement.flags.contains(&DURING_OUTAGE_FLAG) {
            pending.settlement.flags.push(DURING_OUTAGE_FLAG);
        }
        let (micros, tokens) = pending.delta();
        inner.mirror.add(&pending.counters(), micros, tokens);
        self.push(&mut inner, Buffered::Settle(pending));
        Ok(())
    }

    /// A request admitted during an outage settled (or was lost) without
    /// the buffer: free the slot it kept.
    pub(super) fn release(&self, admission: &Admission) {
        if admission.during_outage {
            let mut inner = self.lock();
            inner.promised = inner.promised.saturating_sub(1);
        }
    }

    /// The probe succeeded: replay the buffer.
    pub(super) fn recovering(&self) {
        let mut inner = self.lock();
        if inner.health != Health::Down {
            return;
        }
        inner.health = Health::Recovering;
        let buffered = inner.buffer.len();
        drop(inner);
        tracing::info!(
            buffered,
            "budget store reachable again; replaying buffered ledger writes"
        );
    }

    /// The oldest buffered write, taken out for replay. It keeps its slot
    /// until [`Self::replayed`] or [`Self::put_back`].
    pub(super) fn next(&self) -> Option<Buffered> {
        let mut inner = self.lock();
        let entry = inner.buffer.pop_front()?;
        inner.in_flight += 1;
        Some(entry)
    }

    /// The write taken by [`Self::next`] is done (written, or given up).
    pub(super) fn replayed(&self) {
        let mut inner = self.lock();
        inner.in_flight = inner.in_flight.saturating_sub(1);
    }

    /// A write that failed to replay goes back first in line.
    pub(super) fn put_back(&self, entry: Buffered) {
        let mut inner = self.lock();
        inner.in_flight = inner.in_flight.saturating_sub(1);
        inner.buffer.push_front(entry);
    }

    /// Back to `Up` if every buffered write is replayed. Returns whether
    /// it is up.
    pub(super) fn try_up(&self) -> bool {
        let mut inner = self.lock();
        let drained = inner.buffer.is_empty() && inner.in_flight == 0;
        if inner.health != Health::Recovering || !drained {
            return inner.health == Health::Up;
        }
        inner.health = Health::Up;
        let lasted = inner.down_since.take().map(|since| since.elapsed());
        drop(inner);
        tracing::warn!(
            outage = ?lasted,
            "budget store back and every buffered ledger write replayed"
        );
        true
    }

    /// Takes every buffered write, oldest first (shutdown).
    pub(super) fn abandon(&self) -> Vec<Buffered> {
        self.lock().buffer.drain(..).collect()
    }

    /// Resolves when the writer is woken.
    pub(super) async fn woken(&self) {
        self.wake.notified().await;
    }

    /// Appends to the buffer. Up means an empty buffer, so a write
    /// buffered while up starts a replay.
    fn push(&self, inner: &mut Inner, entry: Buffered) {
        inner.buffer.push_back(entry);
        if inner.health == Health::Up {
            inner.health = Health::Recovering;
            inner.spoil_resync_read();
            inner.down_since.get_or_insert_with(Instant::now);
            self.wake.notify_one();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::StatusCode;
    use time::macros::utc_datetime;

    use super::*;
    use crate::{
        budget::{
            BudgetScope,
            rules::Limit,
            settle::{SettleOutcome, Settlement},
            test_support::admission,
        },
        identity::test_support::alice,
        money::Micros,
        record::{BodyEnd, UsageRecord},
        usage::StreamOutcome,
    };

    const AT: UtcDateTime = utc_datetime!(2026-11-06 12:00);

    #[test]
    fn a_second_far_zone_is_refused_and_settlements_reach_the_first() {
        // Arrange
        let outage = Outage::new(16);
        let first = Arc::new(FarZone::new());
        let second = Arc::new(FarZone::new());
        outage
            .attach_far_zone(Arc::clone(&first))
            .expect("the first zone");

        // Act
        let refused = outage.attach_far_zone(Arc::clone(&second));

        // Assert: an error to stop startup, and the first zone kept.
        let error = refused.expect_err("a second zone");
        assert!(error.to_string().contains("far zone"), "{error}");
        assert!(
            outage
                .far_zone
                .get()
                .is_some_and(|zone| Arc::ptr_eq(zone, &first))
        );
    }

    fn counters() -> Counters {
        Counters::of(&alice(), PeriodStarts::at(AT))
    }

    /// Alice's daily developer budget of `dollars`, blocking.
    fn check(dollars: i64) -> Check {
        Check {
            counters: counters(),
            limits: vec![(
                Limit {
                    scope: BudgetScope::Developer,
                    period: Period::Daily,
                    micros: Some(Micros::new(dollars * 1_000_000)),
                    tokens: None,
                },
                false,
            )],
        }
    }

    fn charge(micros: i64) -> Charge {
        Charge {
            micros: Micros::new(micros),
            tokens: 0,
        }
    }

    /// A strict ticket holding `held` micros, admitted during the outage
    /// or not.
    fn ticket(held: i64, during_outage: bool) -> Admission {
        Admission {
            started_at: AT,
            estimated_cost: Micros::new(held),
            held: Micros::new(held),
            held_tokens: 0,
            during_outage,
            ..admission()
        }
    }

    fn hold(admission: Admission) -> OutageHold {
        OutageHold {
            request_id: "req_garmr_1".into(),
            identity: Arc::new(alice()),
            model: Some("claude-sonnet-5-5".into()),
            admission,
        }
    }

    /// A settlement of `admission` counting `amount` micros.
    fn pending(admission: Admission, amount: i64) -> Box<Pending> {
        Box::new(Pending {
            record: UsageRecord {
                request_id: "req_garmr_1".into(),
                identity: Arc::new(alice()),
                provider: Some("anthropic".into()),
                model: Some("claude-sonnet-5-5".into()),
                alias: None,
                response_model: Some("claude-sonnet-5-5".into()),
                status: Some(StatusCode::OK),
                upstream_status: Some(StatusCode::OK),
                stream: false,
                usage: None,
                outcome: Some(StreamOutcome::Completed),
                body_end: Some(BodyEnd::Complete),
                usage_uncertain: false,
                latency: Duration::from_millis(5),
                admission: Some(admission.clone()),
                upstream_request_id: None,
            },
            admission,
            settlement: Settlement {
                amount: Micros::new(amount),
                tokens: 0,
                outcome: SettleOutcome::Completed,
                flags: Vec::new(),
                override_version: None,
                notes: crate::pricing::PriceNotes::NONE,
            },
        })
    }

    fn daily_spent(outage: &Outage) -> i64 {
        let spent = outage.lock().mirror.spent(&counters());
        spent.of(alice().membership_id, Period::Daily).micros
    }

    fn daily_tokens(outage: &Outage) -> i64 {
        let spent = outage.lock().mirror.spent(&counters());
        spent.of(alice().membership_id, Period::Daily).tokens
    }

    #[test]
    fn starts_up_and_a_failure_marks_it_down() {
        // Arrange
        let outage = Outage::new(8);

        // Act
        let before = outage.health();
        outage.mark_down(&"connection refused");

        // Assert
        assert_eq!(before, Health::Up);
        assert_eq!(outage.health(), Health::Down);
    }

    #[test]
    fn strict_holds_in_memory_and_refuses_what_no_longer_fits() {
        // Arrange: $1 a day, $0.40 per request.
        let outage = Outage::new(16);
        outage.mark_down(&"down");
        let admit = || {
            outage.admit(
                &check(1),
                Enforcement::Strict,
                charge(400_000),
                Some(hold(ticket(400_000, true))),
            )
        };

        // Act
        let first = admit();
        let second = admit();
        let third = admit();

        // Assert
        assert_eq!(first.map(|judged| judged.over_limit), Ok(false));
        assert_eq!(second.map(|judged| judged.over_limit), Ok(false));
        assert!(matches!(third, Err(AdmitError::Exhausted { .. })));
        assert_eq!(daily_spent(&outage), 800_000);
        assert_eq!(outage.buffered(), 2, "one hold per admitted request");
    }

    #[test]
    fn a_hold_memory_already_counts_is_judged_without_itself_and_counted_once() {
        // Arrange: $1 a day; a $0.60 hold whose commit outcome is unknown,
        // already counted.
        let outage = Outage::new(16);
        outage.counted(&counters(), 600_000, 0);
        outage.mark_down(&"down");

        // Act
        let admitted = outage.admit_counted(
            &check(1),
            Enforcement::Strict,
            charge(600_000),
            Some(hold(ticket(600_000, true))),
        );

        // Assert
        assert_eq!(admitted.map(|judged| judged.over_limit), Ok(false));
        assert_eq!(daily_spent(&outage), 600_000, "counted once");
        assert_eq!(outage.buffered(), 1, "its hold is buffered for replay");
    }

    #[test]
    fn a_hold_memory_already_counts_stays_counted_when_refused() {
        // Arrange: $1 a day, $0.50 spent, and a $0.60 hold whose commit
        // outcome is unknown, already counted.
        let outage = Outage::new(16);
        outage.counted(&counters(), 500_000, 0);
        outage.counted(&counters(), 600_000, 0);
        outage.mark_down(&"down");

        // Act
        let refused = outage.admit_counted(
            &check(1),
            Enforcement::Strict,
            charge(600_000),
            Some(hold(ticket(600_000, true))),
        );

        // Assert: Postgres may hold it, so memory keeps counting it.
        assert!(matches!(refused, Err(AdmitError::Exhausted { .. })));
        assert_eq!(daily_spent(&outage), 1_100_000);
        assert_eq!(outage.buffered(), 0);
    }

    #[test]
    fn a_hold_memory_already_counts_is_judged_without_its_tokens_and_counted_once() {
        // Arrange: 1,000 tokens a day and no dollar budget; a hold of 600
        // tokens and $0.60 whose commit outcome is unknown, already counted.
        let outage = Outage::new(16);
        outage.counted(&counters(), 600_000, 600);
        outage.mark_down(&"down");
        let tokens_only = Check {
            counters: counters(),
            limits: vec![(
                Limit {
                    scope: BudgetScope::Developer,
                    period: Period::Daily,
                    micros: None,
                    tokens: Some(1_000),
                },
                false,
            )],
        };
        let held = Charge {
            micros: Micros::new(600_000),
            tokens: 600,
        };

        // Act
        let admitted = outage.admit_counted(
            &tokens_only,
            Enforcement::Strict,
            held,
            Some(hold(ticket(600_000, true))),
        );

        // Assert: judged against what was spent before it, counted once.
        assert_eq!(admitted.map(|judged| judged.over_limit), Ok(false));
        assert_eq!(daily_tokens(&outage), 600, "counted once");
        assert_eq!(daily_spent(&outage), 600_000);
    }

    #[test]
    fn a_hold_memory_already_counts_stays_counted_when_the_buffer_is_full() {
        // Arrange: room for one strict request's writes, taken; then a
        // $0.60 hold whose commit outcome is unknown, already counted.
        let outage = Outage::new(MIN_OUTAGE_BUFFER);
        outage.mark_down(&"down");
        outage
            .admit(
                &check(100),
                Enforcement::Strict,
                charge(400_000),
                Some(hold(ticket(400_000, true))),
            )
            .expect("fits");
        outage.counted(&counters(), 600_000, 0);

        // Act
        let refused = outage.admit_counted(
            &check(100),
            Enforcement::Strict,
            charge(600_000),
            Some(hold(ticket(600_000, true))),
        );

        // Assert
        assert_eq!(refused.err(), Some(AdmitError::StoreUnavailable));
        assert_eq!(daily_spent(&outage), 1_000_000);
    }

    #[test]
    fn loose_admits_until_the_seeded_spend_uses_the_budget_up() {
        // Arrange: $0.99 spent before the outage, then $0.01 more.
        let outage = Outage::new(16);
        let key = (
            alice().membership_id,
            Period::Daily,
            PeriodStarts::at(AT).get(Period::Daily),
        );
        outage.seed([(
            key,
            Spent {
                micros: 990_000,
                tokens: 0,
            },
        )]);
        outage.mark_down(&"down");
        let admit = || outage.admit(&check(1), Enforcement::Loose, Charge::NOTHING, None);

        // Act
        let before = admit();
        outage.counted(&counters(), 10_000, 0);
        let after = admit();

        // Assert
        assert_eq!(before.map(|judged| judged.over_limit), Ok(false));
        assert!(matches!(after, Err(AdmitError::Exhausted { .. })));
        assert_eq!(outage.buffered(), 0, "loose holds nothing");
    }

    #[test]
    fn a_strict_admission_needs_room_for_its_hold_and_its_settlement() {
        // Arrange: room for three writes.
        let outage = Outage::new(3);
        outage.mark_down(&"down");

        // Act
        let strict = |n| {
            outage.admit(
                &check(100),
                Enforcement::Strict,
                charge(n),
                Some(hold(ticket(n, true))),
            )
        };
        let first = strict(1);
        let second = strict(1);
        let loose = outage.admit(&check(100), Enforcement::Loose, Charge::NOTHING, None);
        let full = outage.admit(&check(100), Enforcement::Loose, Charge::NOTHING, None);

        // Assert
        assert_eq!(first.map(|judged| judged.over_limit), Ok(false));
        assert_eq!(second, Err(AdmitError::StoreUnavailable), "one slot left");
        assert_eq!(
            loose.map(|judged| judged.over_limit),
            Ok(false),
            "a loose request needs one slot"
        );
        assert_eq!(full, Err(AdmitError::StoreUnavailable));
    }

    #[test]
    fn an_outage_ticket_settles_into_its_kept_slot_and_moves_the_counters() {
        // Arrange: the buffer is full with one strict request's two slots.
        let outage = Outage::new(2);
        outage.mark_down(&"down");
        let admitted = ticket(400_000, true);
        outage
            .admit(
                &check(1),
                Enforcement::Strict,
                charge(400_000),
                Some(hold(admitted.clone())),
            )
            .unwrap();

        // Act: it cost $0.10 in the end.
        let buffered = outage.buffer(pending(admitted, 100_000));

        // Assert
        assert!(buffered.is_ok());
        assert_eq!(outage.buffered(), 2);
        assert_eq!(daily_spent(&outage), 100_000);
    }

    #[test]
    fn a_settlement_from_before_the_outage_needs_a_free_slot() {
        // Arrange: one slot, taken by a loose request's promise.
        let outage = Outage::new(MIN_OUTAGE_BUFFER);
        outage.mark_down(&"down");
        outage
            .admit(&check(1), Enforcement::Loose, Charge::NOTHING, None)
            .unwrap();
        outage.buffer(pending(ticket(0, false), 5)).unwrap();

        // Act
        let refused = outage.buffer(pending(ticket(0, false), 5));

        // Assert
        assert!(refused.is_err());
        assert_eq!(outage.buffered(), 1);
    }

    #[test]
    fn a_buffered_settlement_is_flagged_during_outage() {
        // Arrange
        let outage = Outage::new(8);
        outage.mark_down(&"down");

        // Act
        outage.buffer(pending(ticket(0, false), 5)).unwrap();

        // Assert
        let Some(Buffered::Settle(pending)) = outage.next() else {
            panic!("a settlement was buffered");
        };
        assert!(pending.settlement.flags.contains(&"during_outage"));
    }

    #[test]
    fn a_settlement_kept_to_retry_while_up_is_not_flagged_and_starts_a_replay() {
        // Arrange: the store is up, but this settlement's writes kept
        // timing out.
        let outage = Outage::new(8);

        // Act
        outage.retry_later(pending(ticket(0, false), 5)).unwrap();

        // Assert: counted in memory, written by the replay, no outage flag.
        assert_eq!(outage.health(), Health::Recovering);
        assert_eq!(daily_spent(&outage), 5);
        let Some(Buffered::Settle(pending)) = outage.next() else {
            panic!("a settlement was kept");
        };
        assert!(pending.settlement.flags.is_empty());
    }

    #[test]
    fn a_settlement_kept_to_retry_needs_a_free_slot() {
        // Arrange: room for two writes, both taken.
        let outage = Outage::new(MIN_OUTAGE_BUFFER);
        outage.retry_later(pending(ticket(0, false), 1)).unwrap();
        outage.retry_later(pending(ticket(0, false), 2)).unwrap();

        // Act
        let refused = outage.retry_later(pending(ticket(0, false), 3));

        // Assert: handed back, and not counted.
        assert!(refused.is_err());
        assert_eq!(daily_spent(&outage), 3);
    }

    #[test]
    fn counted_spend_never_goes_below_zero() {
        // Arrange
        let outage = Outage::new(8);

        // Act
        outage.counted(&counters(), 100, 0);
        outage.counted(&counters(), -500, 0);

        // Assert
        assert_eq!(daily_spent(&outage), 0);
    }

    #[test]
    fn it_is_up_again_only_once_the_buffer_is_replayed() {
        // Arrange: one buffered settlement.
        let outage = Outage::new(8);
        outage.mark_down(&"down");
        outage.buffer(pending(ticket(0, false), 5)).unwrap();

        // Act
        outage.recovering();
        let early = outage.try_up();
        let entry = outage.next();
        let writing = outage.try_up();
        outage.replayed();
        let late = outage.try_up();

        // Assert
        assert!(!early);
        assert!(entry.is_some());
        assert!(!writing, "not while its write is under way");
        assert!(late);
        assert_eq!(outage.health(), Health::Up);
    }

    #[test]
    fn a_write_being_replayed_keeps_its_slot() {
        // Arrange: room for two, both taken; one is being replayed.
        let outage = Outage::new(MIN_OUTAGE_BUFFER);
        outage.mark_down(&"down");
        outage.buffer(pending(ticket(0, false), 1)).unwrap();
        outage.buffer(pending(ticket(0, false), 2)).unwrap();
        outage.recovering();
        let first = outage.next().unwrap();

        // Act
        let refused = outage.buffer(pending(ticket(0, false), 3));
        outage.put_back(first);

        // Assert
        assert!(refused.is_err(), "the write under way still holds a slot");
        assert_eq!(outage.buffered(), 2);
    }

    #[test]
    fn a_settled_outage_request_gives_its_slot_back() {
        // Arrange
        let outage = Outage::new(8);
        outage.mark_down(&"down");
        let admitted = ticket(0, true);
        outage
            .admit(&check(1), Enforcement::Loose, Charge::NOTHING, None)
            .unwrap();
        let kept = outage.kept_slots();

        // Act
        outage.release(&admitted);

        // Assert
        assert_eq!(kept, 1);
        assert_eq!(outage.kept_slots(), 0);
    }

    #[test]
    fn a_suspicion_is_reported_once() {
        // Arrange
        let outage = Outage::new(8);

        // Act
        outage.suspect();
        let first = outage.take_suspicion();
        let second = outage.take_suspicion();

        // Assert
        assert!(first);
        assert!(!second);
        assert_eq!(
            outage.health(),
            Health::Up,
            "a suspicion alone changes nothing"
        );
    }

    #[test]
    fn checks_can_read_the_in_memory_counters() {
        // Arrange
        let outage = Outage::new(8);
        outage.counted(&counters(), 700, 7);

        // Act
        let spent = outage.spent(&counters());

        // Assert
        let daily = spent.of(alice().membership_id, Period::Daily);
        assert_eq!((daily.micros, daily.tokens), (700, 7));
    }

    #[test]
    fn a_failed_replay_puts_the_entry_back_first_in_line() {
        // Arrange: two buffered settlements, the first one 1 micro.
        let outage = Outage::new(8);
        outage.mark_down(&"down");
        outage.buffer(pending(ticket(0, false), 1)).unwrap();
        outage.buffer(pending(ticket(0, false), 2)).unwrap();
        outage.recovering();

        // Act
        let first = outage.next().unwrap();
        outage.put_back(first);
        outage.mark_down(&"down again");

        // Assert
        let Some(Buffered::Settle(again)) = outage.next() else {
            panic!("a settlement");
        };
        assert_eq!(again.settlement.amount, Micros::new(1));
        assert_eq!(outage.health(), Health::Down);
    }

    #[test]
    fn buffering_while_up_starts_a_replay() {
        // Arrange
        let outage = Outage::new(8);

        // Act
        outage.buffer(pending(ticket(0, false), 5)).unwrap();

        // Assert
        assert_eq!(outage.health(), Health::Recovering);
    }

    #[test]
    fn abandoning_hands_back_every_entry_in_order() {
        // Arrange
        let outage = Outage::new(8);
        outage.mark_down(&"down");
        outage.buffer(pending(ticket(0, false), 1)).unwrap();
        outage.buffer(pending(ticket(0, false), 2)).unwrap();

        // Act
        let left = outage.abandon();

        // Assert
        let amounts: Vec<i64> = left
            .iter()
            .map(|entry| match entry {
                Buffered::Settle(pending) => pending.settlement.amount.get(),
                Buffered::Hold(_) => 0,
            })
            .collect();
        assert_eq!(amounts, [1, 2]);
        assert_eq!(outage.buffered(), 0);
    }

    /// Alice's daily developer counter, as Postgres might report it.
    fn alice_daily(micros: i64) -> (CounterKey, Spent) {
        let starts = PeriodStarts::at(AT);
        (
            (
                alice().membership_id,
                Period::Daily,
                starts.get(Period::Daily),
            ),
            Spent { micros, tokens: 0 },
        )
    }

    #[test]
    fn loose_never_judges_by_memory_without_a_resync_task() {
        // Arrange
        let outage = Outage::new(8);

        // Act
        outage.begin_resync_read();
        let replaced = outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(9)]);

        // Assert
        assert!(!replaced);
        assert!(!outage.resync_fresh());
        assert_eq!(outage.stats().resync_age, None);
    }

    #[test]
    fn a_fresh_copy_is_as_of_when_its_read_began() {
        // Arrange
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_millis(300));
        let before_any = outage.memory_as_of();

        // Act
        let began = UtcDateTime::now();
        outage.begin_resync_read();
        std::thread::sleep(Duration::from_millis(20));
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);
        let finished = UtcDateTime::now();
        let fresh = outage.memory_as_of();

        // Assert
        assert_eq!(before_any, None, "up with no copy yet: Postgres answers");
        let as_of = fresh.expect("fresh while up");
        assert!(as_of >= began, "never before the read began");
        assert!(
            finished - as_of >= time::Duration::milliseconds(20),
            "the read's start, not its end: the others' spend is as old as that"
        );
    }

    #[test]
    fn up_with_a_stale_copy_the_budget_read_goes_to_postgres() {
        // Arrange
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_millis(50));
        outage.begin_resync_read();
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);

        // Act
        std::thread::sleep(Duration::from_millis(120));
        let stale = outage.memory_as_of();

        // Assert
        assert_eq!(stale, None);
    }

    #[test]
    fn down_or_recovering_the_budget_read_is_memory_as_of_the_last_resync_however_old() {
        // Arrange: one resync, then the copy goes stale before the outage.
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_millis(50));
        outage.begin_resync_read();
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);
        let read = outage.memory_as_of().expect("fresh");
        std::thread::sleep(Duration::from_millis(120));

        // Act
        outage.mark_down(&"down");
        let down = outage.memory_as_of();
        outage.recovering();
        let recovering = outage.memory_as_of();

        // Assert
        assert_eq!(outage.health(), Health::Recovering);
        assert_eq!(down, Some(read), "never now: the others' spend is that old");
        assert_eq!(recovering, Some(read));
    }

    #[test]
    fn down_with_no_resync_yet_the_budget_read_is_memory_as_of_now() {
        // Arrange
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_millis(300));
        let before = UtcDateTime::now();

        // Act
        outage.mark_down(&"down");
        let down = outage.memory_as_of();

        // Assert
        assert!(down.is_some_and(|as_of| as_of >= before));
    }

    #[test]
    fn a_resync_replaces_memory_with_postgres_and_is_fresh_until_its_deadline() {
        // Arrange: memory counted 7 of this gateway's; Postgres has 50 from
        // every gateway.
        let outage = Outage::new(8);
        outage.counted(&counters(), 7, 0);
        outage.start_resync(Duration::from_millis(300));
        let before = outage.resync_fresh();

        // Act
        outage.begin_resync_read();
        let replaced = outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);
        let fresh = outage.resync_fresh();
        std::thread::sleep(Duration::from_millis(350));
        let stale = outage.resync_fresh();

        // Assert
        assert!(!before, "not before the first resync");
        assert!(replaced);
        assert_eq!(daily_spent(&outage), 50);
        assert!(fresh);
        assert!(!stale, "past the deadline the copy is stale");
        assert!(outage.stats().resync_age.is_some());
    }

    #[test]
    fn a_change_made_during_the_read_is_added_on_top_of_it() {
        // Arrange
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_secs(60));
        outage.begin_resync_read();

        // Act: a settlement lands while the read is under way; the read may
        // or may not include it, so it is added again (over, never under).
        outage.counted(&counters(), 5, 0);
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);
        // The next read starts clean.
        outage.begin_resync_read();
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(55)]);

        // Assert
        assert_eq!(daily_spent(&outage), 55);
    }

    #[test]
    fn a_change_made_during_the_read_is_added_once_after_it() {
        // Arrange
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_secs(60));
        outage.begin_resync_read();
        outage.counted(&counters(), 5, 0);

        // Act
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);

        // Assert
        assert_eq!(daily_spent(&outage), 55);
    }

    #[test]
    fn a_resync_replaces_nothing_unless_the_store_is_up() {
        // Arrange: down, with a buffered hold of 7 that Postgres lacks.
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_secs(60));
        outage.counted(&counters(), 7, 0);
        outage.mark_down(&"down");

        // Act
        outage.begin_resync_read();
        let replaced = outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(0)]);

        // Assert
        assert!(!replaced);
        assert_eq!(daily_spent(&outage), 7);
        assert!(!outage.resync_fresh());
    }

    #[test]
    fn an_abandoned_read_keeps_no_changes() {
        // Arrange
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_secs(60));
        outage.begin_resync_read();
        outage.counted(&counters(), 5, 0);
        outage.abandon_resync_read();

        // Act: the next read starts after the change and includes it.
        outage.begin_resync_read();
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);

        // Assert
        assert_eq!(daily_spent(&outage), 50);
    }

    #[test]
    fn a_hold_counted_before_the_read_and_committed_after_it_is_kept() {
        // Arrange: a strict hold of 7 is counted, its commit not answered,
        // when the read starts; Postgres's answer doesn't include it.
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_secs(60));
        let hold = outage.count_hold(&counters(), 7, 0);
        outage.begin_resync_read();

        // Act: the commit lands after the read's snapshot.
        outage.hold_committed(hold);
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);

        // Assert
        assert_eq!(daily_spent(&outage), 57);
    }

    #[test]
    fn a_decrease_during_the_read_is_never_added_twice() {
        // Arrange: Postgres already shows a settlement that gave 5 back.
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_secs(60));
        outage.counted(&counters(), 50, 0);
        outage.begin_resync_read();

        // Act
        outage.counted(&counters(), -5, 0);
        outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(45)]);

        // Assert: 45, not 40.
        assert_eq!(daily_spent(&outage), 45);
    }

    #[test]
    fn a_rolled_back_hold_leaves_memory_once() {
        // Arrange
        let outage = Outage::new(8);
        let hold = outage.count_hold(&counters(), 7, 0);

        // Act
        outage.hold_rolled_back(hold, &counters());

        // Assert
        assert_eq!(daily_spent(&outage), 0);
        assert!(outage.lock().uncommitted.is_empty());
    }

    #[test]
    fn a_read_during_which_the_store_left_up_replaces_nothing() {
        // Arrange: a read starts; the store goes down, an outage hold of 7
        // is admitted from memory and buffered, the buffer replays and the
        // store is up again, all before the read answers without the hold.
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_secs(60));
        outage.counted(&counters(), 50, 0);
        assert!(outage.begin_resync_read());
        outage.mark_down(&"down");
        outage
            .admit(
                &check(1_000),
                Enforcement::Strict,
                charge(7),
                Some(hold(ticket(7, true))),
            )
            .expect("admitted from memory");
        outage.recovering();
        let entry = outage.next().expect("the buffered hold");
        outage.replayed();
        drop(entry);
        let up = outage.try_up();

        // Act
        let replaced = outage.finish_resync_read(PeriodStarts::at(AT), [alice_daily(50)]);

        // Assert
        assert!(up);
        assert!(!replaced, "the read is spoiled");
        assert_eq!(daily_spent(&outage), 57, "the hold stays counted");
    }

    #[test]
    fn a_read_never_starts_unless_the_store_is_up() {
        // Arrange
        let outage = Outage::new(8);
        outage.start_resync(Duration::from_secs(60));
        outage.mark_down(&"down");

        // Act
        let began = outage.begin_resync_read();

        // Assert
        assert!(!began);
    }
}
