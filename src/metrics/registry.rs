//! What Garmr counts as it runs: requests, spend and tokens by provider,
//! team and model (and member, if enabled), refusals by reason, failures, and two
//! timings. Recording never blocks for long and never panics: counters are
//! atomics, and the labelled maps take a short lock that recovers from
//! poisoning.
//!
//! **Bounded.** Each labelled family holds at most `max_series` label sets;
//! past that, new ones are counted under `other`, so a bug or a flood of
//! names can't grow memory without limit.

use std::{
    collections::BTreeMap,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use super::callout::{CalloutOutcome, CalloutSeries};
use super::exposition::{Exposition, HistogramSample, Kind, Value};
use crate::error::ReasonCode;

/// Label sets kept per labelled family before new ones become `other`.
pub const MAX_SERIES: usize = 10_000;
/// The label value for anything past [`MAX_SERIES`], or not worth naming.
pub const OTHER: &str = "other";

/// Admission takes milliseconds: buckets up to 2.5 s.
const ADMISSION_BOUNDS: &[f64] = &[
    0.001, 0.002_5, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5,
];
/// Requests, streams included, take up to minutes: buckets up to 10 min.
const REQUEST_BOUNDS: &[f64] = &[
    0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0,
];

/// Why admission turned a request away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// A budget is used up (or the estimate doesn't fit).
    Exhausted,
    ModelNotPriced,
    Unpriceable,
    /// Settlements are backed up: no room for one more.
    Backlog,
    /// The store is down and the outage policy is `block`.
    OutageBlock,
    /// The store is down and the outage buffer is full.
    BufferFull,
    /// The store is slow or out of connections (it may be down).
    StoreBusy,
    /// The store answered with an error a retry won't fix: a bug.
    StoreError,
    /// The key's org is missing from the snapshot.
    OrgMissing,
    /// The request's provider has no price book.
    NoPriceBook,
    /// A request-rate or token-rate limit refused the request.
    RateLimited,
    /// An untrusted key asserted an end user.
    EndUserNotAllowed,
}

impl Refusal {
    /// In declaration order, so a variant's index is `self as usize`.
    pub const ALL: [Self; 12] = [
        Self::Exhausted,
        Self::ModelNotPriced,
        Self::Unpriceable,
        Self::Backlog,
        Self::OutageBlock,
        Self::BufferFull,
        Self::StoreBusy,
        Self::StoreError,
        Self::OrgMissing,
        Self::NoPriceBook,
        Self::RateLimited,
        Self::EndUserNotAllowed,
    ];

    /// The `reason` label. A refusal a client is also told about is labelled
    /// with its [`ReasonCode`](crate::error::ReasonCode) (a unit test pins
    /// them); the operator-only ones have no code and keep their names.
    fn as_str(self) -> &'static str {
        match self {
            Self::Exhausted => "budget_exhausted",
            Self::ModelNotPriced => "model_not_priced",
            Self::Unpriceable => "cost_not_estimable",
            Self::Backlog => "backlog",
            Self::OutageBlock => "outage_block",
            Self::BufferFull => "buffer_full",
            Self::StoreBusy => "store_busy",
            Self::StoreError => "store_error",
            Self::OrgMissing => "org_missing",
            Self::NoPriceBook => "provider_not_priced",
            Self::RateLimited => "rate_limited",
            Self::EndUserNotAllowed => "end_user_not_allowed",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Something that went wrong, counted on its own family.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The store was marked down.
    StoreDown,
    /// A settlement was given up, so its spend is lost or stays at the hold.
    SettlementLost,
    /// A ledger write failed and is retried.
    WriteRetry,
    /// A batch of settlements failed and is written one by one.
    BatchFallback,
    /// A replayed entry failed as busy while the store answered probes.
    ReplayBusy,
    /// A control snapshot reload failed; the last one is kept.
    SnapshotReloadFailed,
    /// The change listener reconnected.
    ListenerReconnect,
}

impl Event {
    /// In declaration order, so a variant's index is `self as usize`.
    pub const ALL: [Self; 7] = [
        Self::StoreDown,
        Self::SettlementLost,
        Self::WriteRetry,
        Self::BatchFallback,
        Self::ReplayBusy,
        Self::SnapshotReloadFailed,
        Self::ListenerReconnect,
    ];

    fn family(self) -> (&'static str, &'static str) {
        match self {
            Self::StoreDown => (
                "garmr_store_down_total",
                "Times the spend store was marked down.",
            ),
            Self::SettlementLost => (
                "garmr_settlements_lost_total",
                "Settlements given up (each also logged with its fields).",
            ),
            Self::WriteRetry => ("garmr_ledger_write_retries_total", "Ledger writes retried."),
            Self::BatchFallback => (
                "garmr_ledger_batch_fallbacks_total",
                "Settlement batches that failed and were written one by one.",
            ),
            Self::ReplayBusy => (
                "garmr_replay_busy_total",
                "Replayed outage entries that failed as busy while the store answered.",
            ),
            Self::SnapshotReloadFailed => (
                "garmr_snapshot_reload_failures_total",
                "Control snapshot reloads that failed (the last snapshot is kept).",
            ),
            Self::ListenerReconnect => (
                "garmr_control_listener_reconnects_total",
                "Reconnections of the control-change listener.",
            ),
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// How a pre-flight cost read (`POST /garmr/v1/estimate/…`) ended: the
/// `outcome` label of `garmr_estimates_total`. Estimates are counted here
/// only, never as requests, spend or admission refusals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EstimateOutcome {
    /// It would be admitted now.
    Admitted,
    /// A budget, or the model's or provider's lack of prices, would refuse
    /// it (still a 200: the estimate is the answer).
    Refused,
    /// No estimate: a bad body, an unrouted model, a busy or unavailable
    /// store.
    Failed,
}

impl EstimateOutcome {
    /// In declaration order, so a variant's index is `self as usize`.
    pub const ALL: [Self; 3] = [Self::Admitted, Self::Refused, Self::Failed];

    /// The `outcome` label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Admitted => "admitted",
            Self::Refused => "refused",
            Self::Failed => "failed",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Why a request's decision records were not stored: the `reason` label
/// of `garmr_decision_records_dropped_total` (5a slice 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionDrop {
    /// The decision writer's queue was full.
    QueueFull,
    /// The insert failed or timed out; it is never retried.
    WriteFailed,
    /// The writer task is gone (a bug): nothing is stored until restart.
    WriterStopped,
}

impl DecisionDrop {
    /// In declaration order, so a variant's index is `self as usize`.
    pub const ALL: [Self; 3] = [Self::QueueFull, Self::WriteFailed, Self::WriterStopped];

    /// The `reason` label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::QueueFull => "queue_full",
            Self::WriteFailed => "write_failed",
            Self::WriterStopped => "writer_stopped",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Why a hold reaper pass stopped short: the `reason` label of
/// `garmr_reaper_pass_failures_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReaperFailure {
    /// Its index couldn't be checked or built (a role that may not create
    /// it, a build Postgres cancelled). The index is checked first on an
    /// instance's first pass and on the pass after any failure, so a
    /// database that can't be reached reports this on a fresh instance, and
    /// on every pass after the first failure until the store is marked down.
    Index,
    /// A read timed out even at its smallest window.
    Timeout,
    /// A read or a settle failed for any other reason (a lost connection,
    /// a row the ledger refused).
    Read,
}

impl ReaperFailure {
    /// In declaration order, so a variant's index is `self as usize`.
    pub const ALL: [Self; 3] = [Self::Index, Self::Timeout, Self::Read];

    /// The `reason` label.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Index => "index",
            Self::Timeout => "timeout",
            Self::Read => "read",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// The labels of one request's series, already safe and bounded: the
/// provider and model from [`super::ModelLabels`], the team and member
/// (`developer` here, the schema's name for it) from the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Series<'a> {
    pub provider: &'a str,
    pub team: &'a str,
    pub developer: &'a str,
    pub model: &'a str,
}

/// The labels of one MCP `tool_call` series, already safe and bounded: the
/// server and tool from [`super::ToolLabels`], the team and member
/// (`developer` here, the schema's name for it) from the snapshot.
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSeries<'a> {
    pub server: &'a str,
    pub tool: &'a str,
    pub team: &'a str,
    pub developer: &'a str,
}

/// MCP `tool_call` requests by server, status, team, tool and (if enabled)
/// member.
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ToolCallKey {
    /// The HTTP status as written, such as `200`.
    status: String,
    server: String,
    tool: String,
    team: String,
    developer: Option<String>,
}

#[cfg(feature = "mcp")]
impl ToolCallKey {
    /// Every label set past the cap is counted here: server, tool, team and
    /// member become `other`; the HTTP status stays.
    fn overflow(&self) -> Self {
        Self {
            status: self.status.clone(),
            server: OTHER.into(),
            tool: OTHER.into(),
            team: OTHER.into(),
            developer: self.developer.as_ref().map(|_| OTHER.into()),
        }
    }

    /// Labels in the order they are written.
    fn labels(&self) -> Vec<(&'static str, &str)> {
        let mut labels = vec![
            ("server", self.server.as_str()),
            ("status", self.status.as_str()),
            ("team", self.team.as_str()),
            ("tool", self.tool.as_str()),
        ];
        if let Some(developer) = &self.developer {
            labels.push(("member", developer));
        }
        labels
    }
}

/// Requests by status, provider, team, model and (if enabled) member.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RequestKey {
    /// The HTTP status as written, such as `200`.
    status: String,
    spend: SpendKey,
}

/// Spend and tokens by provider, team, model and (if enabled) member.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SpendKey {
    provider: String,
    team: String,
    model: String,
    developer: Option<String>,
}

impl SpendKey {
    /// Every label set past the cap is counted here: team, model and
    /// member become `other`; the provider (one of a few configured
    /// slugs) stays.
    fn overflow(&self) -> Self {
        Self {
            provider: self.provider.clone(),
            team: OTHER.into(),
            model: OTHER.into(),
            developer: self.developer.as_ref().map(|_| OTHER.into()),
        }
    }

    /// Labels in the order they are written.
    fn labels(&self) -> Vec<(&'static str, &str)> {
        let mut labels = vec![
            ("model", self.model.as_str()),
            ("provider", self.provider.as_str()),
            ("team", self.team.as_str()),
        ];
        if let Some(developer) = &self.developer {
            labels.push(("member", developer));
        }
        labels
    }
}

/// Every counter. The live gauges are read at scrape time (`super::render`),
/// except the hold reaper's lag, kept here because the reaper task shares
/// nothing else with a scrape.
pub struct Metrics {
    per_developer: bool,
    max_series: usize,
    requests: Mutex<BTreeMap<RequestKey, u64>>,
    #[cfg(feature = "mcp")]
    tool_calls: Mutex<BTreeMap<ToolCallKey, u64>>,
    spend_micros: Mutex<BTreeMap<SpendKey, u64>>,
    tokens: Mutex<BTreeMap<SpendKey, u64>>,
    /// Requests settled at $0 flagged `unpriced`, by provider label.
    unpriced: Mutex<BTreeMap<String, u64>>,
    /// Alias attempts that failed before the first byte and handed the
    /// request to the next target, by the failed provider's label and the
    /// reason its send decision gives (5a slice 5, part 3c).
    alias_fallbacks: Mutex<BTreeMap<(String, &'static str), u64>>,
    refusals: [AtomicU64; Refusal::ALL.len()],
    events: [AtomicU64; Event::ALL.len()],
    /// Strict holds the reaper settled at their estimate (`hold_expired`).
    holds_expired: AtomicU64,
    reaper_failures: [AtomicU64; ReaperFailure::ALL.len()],
    decisions_dropped: [AtomicU64; DecisionDrop::ALL.len()],
    decisions_expired: AtomicU64,
    decision_expiry_failures: AtomicU64,
    estimates: [AtomicU64; EstimateOutcome::ALL.len()],
    /// When the hold reaper last read up to its cut-off, or started; `None`
    /// with no reaper (ephemeral mode, tests).
    reaper_caught_up: Mutex<Option<Instant>>,
    admission: Histogram,
    request_duration: Histogram,
    /// The configured callouts, registered once at startup.
    callouts: std::sync::OnceLock<Vec<CalloutSeries>>,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics")
            .field("per_developer", &self.per_developer)
            .finish_non_exhaustive()
    }
}

impl Metrics {
    /// `per_developer` (`[metrics] per_member` in the config) adds a
    /// `member` label to requests and spend.
    #[must_use]
    pub fn new(per_developer: bool) -> Self {
        Self::bounded(per_developer, MAX_SERIES)
    }

    fn bounded(per_developer: bool, max_series: usize) -> Self {
        Self {
            per_developer,
            max_series,
            requests: Mutex::default(),
            #[cfg(feature = "mcp")]
            tool_calls: Mutex::default(),
            spend_micros: Mutex::default(),
            tokens: Mutex::default(),
            unpriced: Mutex::default(),
            alias_fallbacks: Mutex::default(),
            refusals: Default::default(),
            events: Default::default(),
            holds_expired: AtomicU64::new(0),
            reaper_failures: Default::default(),
            decisions_dropped: Default::default(),
            decisions_expired: AtomicU64::new(0),
            decision_expiry_failures: AtomicU64::new(0),
            estimates: Default::default(),
            reaper_caught_up: Mutex::new(None),
            admission: Histogram::new(ADMISSION_BOUNDS),
            request_duration: Histogram::new(REQUEST_BOUNDS),
            callouts: std::sync::OnceLock::new(),
        }
    }

    /// Registers the configured callouts, `(name, slot)` in config order,
    /// so their series exist from the first scrape. Only the first call
    /// counts: the entries are fixed for the process.
    pub fn register_callouts<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a str, &'static str)>,
    ) {
        let _ = self.callouts.set(
            entries
                .into_iter()
                .map(|(name, slot)| CalloutSeries::new(name.to_owned(), slot))
                .collect(),
        );
    }

    /// One callout call by the entry `name` (registered), or a call not
    /// made, ended with `outcome`; `took` is the call's time when one was
    /// made. A name never registered is not counted.
    pub fn callout_called(&self, name: &str, outcome: CalloutOutcome, took: Option<Duration>) {
        if let Some(entry) = self
            .callouts
            .get()
            .and_then(|entries| entries.iter().find(|entry| entry.name() == name))
        {
            entry.record(outcome, took);
        }
    }

    /// A finished request. `status` is `None` for a request that ended
    /// with no response.
    pub fn request(&self, status: Option<u16>, series: Series<'_>) {
        let status = status.map_or_else(|| "none".to_owned(), |status| status.to_string());
        let key = RequestKey {
            status,
            spend: self.spend_key(series),
        };
        let overflow = |key: &RequestKey| RequestKey {
            status: key.status.clone(),
            spend: key.spend.overflow(),
        };
        add(&self.requests, key, overflow, 1, self.max_series);
    }

    /// A finished MCP `tool_call` request. `status` is `None` for a request
    /// that ended with no response.
    #[cfg(feature = "mcp")]
    pub fn tool_call(&self, status: Option<u16>, series: ToolSeries<'_>) {
        let status = status.map_or_else(|| "none".to_owned(), |status| status.to_string());
        let key = ToolCallKey {
            status,
            server: series.server.to_owned(),
            tool: series.tool.to_owned(),
            team: series.team.to_owned(),
            developer: self.per_developer.then(|| series.developer.to_owned()),
        };
        add(
            &self.tool_calls,
            key,
            ToolCallKey::overflow,
            1,
            self.max_series,
        );
    }

    /// Spend settled against the budgets.
    pub fn spend(&self, series: Series<'_>, micros: u64, tokens: u64) {
        let key = self.spend_key(series);
        add(
            &self.spend_micros,
            key.clone(),
            SpendKey::overflow,
            micros,
            self.max_series,
        );
        add(
            &self.tokens,
            key,
            SpendKey::overflow,
            tokens,
            self.max_series,
        );
    }

    fn spend_key(&self, series: Series<'_>) -> SpendKey {
        SpendKey {
            provider: series.provider.to_owned(),
            team: series.team.to_owned(),
            model: series.model.to_owned(),
            developer: self.per_developer.then(|| series.developer.to_owned()),
        }
    }

    /// A request settled at $0 flagged `unpriced` (a forwarded model
    /// nothing prices), under `provider`, an already bounded label.
    pub fn unpriced(&self, provider: &str) {
        add(
            &self.unpriced,
            provider.to_owned(),
            |_| OTHER.to_owned(),
            1,
            self.max_series,
        );
    }

    /// An alias attempt at `provider` (a configured slug, so already
    /// bounded) failed before the first byte for `reason`, and the next
    /// target was tried. Past the series cap the provider is `other`.
    pub fn alias_fell_back(&self, provider: &str, reason: ReasonCode) {
        add(
            &self.alias_fallbacks,
            (provider.to_owned(), reason.as_str()),
            |(_, reason)| (OTHER.to_owned(), reason),
            1,
            self.max_series,
        );
    }

    pub fn refused(&self, reason: Refusal) {
        self.refusals[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    pub fn event(&self, event: Event) {
        self.events[event.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// A pre-flight cost read ended with `outcome`.
    pub fn estimated(&self, outcome: EstimateOutcome) {
        self.estimates[outcome.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// `count` strict holds settled at their estimate by the reaper.
    pub fn holds_expired(&self, count: usize) {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        self.holds_expired.fetch_add(count, Ordering::Relaxed);
    }

    /// `count` requests' decision records not stored, for `reason`.
    pub fn decisions_dropped(&self, reason: DecisionDrop, count: usize) {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        self.decisions_dropped[reason.index()].fetch_add(count, Ordering::Relaxed);
    }

    /// `count` decision rows deleted past their retention.
    pub fn decisions_expired(&self, count: usize) {
        let count = u64::try_from(count).unwrap_or(u64::MAX);
        self.decisions_expired.fetch_add(count, Ordering::Relaxed);
    }

    /// A decision expiry pass that stopped short.
    pub fn decision_expiry_failed(&self) {
        self.decision_expiry_failures
            .fetch_add(1, Ordering::Relaxed);
    }

    /// A hold reaper pass that stopped short.
    pub fn reaper_failed(&self, failure: ReaperFailure) {
        self.reaper_failures[failure.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// A hold reaper exists: its lag counts from now until its first pass
    /// reads up to the cut-off. A second call changes nothing.
    pub fn reaper_started(&self) {
        lock(&self.reaper_caught_up).get_or_insert_with(Instant::now);
    }

    /// A hold reaper pass read the ledger up to its cut-off.
    pub fn reaper_caught_up(&self) {
        *lock(&self.reaper_caught_up) = Some(Instant::now());
    }

    pub fn admission_took(&self, took: Duration) {
        self.admission.observe(took);
    }

    pub fn request_took(&self, took: Duration) {
        self.request_duration.observe(took);
    }

    /// Writes every counter family, zeros included, so alerts on a rate
    /// work from the first scrape.
    pub fn write(&self, out: &mut Exposition) {
        let requests = lock(&self.requests).clone();
        out.family(
            "garmr_requests_total",
            Kind::Counter,
            "Finished requests by status, provider, team and model.",
            requests.iter().map(|(key, count)| {
                let mut labels = key.spend.labels();
                labels.insert(2, ("status", key.status.as_str()));
                (labels, Value::Int(*count))
            }),
        );
        #[cfg(feature = "mcp")]
        {
            let tool_calls = lock(&self.tool_calls).clone();
            out.family(
                "garmr_tool_calls_total",
                Kind::Counter,
                "Finished MCP tool_call requests by server, status, team and tool.",
                tool_calls
                    .iter()
                    .map(|(key, count)| (key.labels(), Value::Int(*count))),
            );
        }
        self.write_spend(out);
        let unpriced = lock(&self.unpriced).clone();
        out.family(
            "garmr_unpriced_requests_total",
            Kind::Counter,
            "Requests no price book priced (forwarded unlisted models), settled at $0 and \
             flagged unpriced, by provider: they count against token budgets only.",
            unpriced.iter().map(|(provider, count)| {
                (vec![("provider", provider.as_str())], Value::Int(*count))
            }),
        );
        let fallbacks = lock(&self.alias_fallbacks).clone();
        out.family(
            "garmr_alias_fallbacks_total",
            Kind::Counter,
            "Alias attempts that failed before the first byte and went to the next target, \
             by the provider that failed and the reason code; each cost $0.",
            fallbacks.iter().map(|((provider, reason), count)| {
                (
                    vec![("provider", provider.as_str()), ("reason", *reason)],
                    Value::Int(*count),
                )
            }),
        );
        out.family(
            "garmr_admission_refusals_total",
            Kind::Counter,
            "Requests turned away before reaching the provider, by reason.",
            Refusal::ALL.map(|reason| {
                let count = self.refusals[reason.index()].load(Ordering::Relaxed);
                (vec![("reason", reason.as_str())], Value::Int(count))
            }),
        );
        out.family(
            "garmr_estimates_total",
            Kind::Counter,
            "Pre-flight cost reads (POST /garmr/v1/estimate/...), by outcome; they hold, \
             send and record nothing.",
            EstimateOutcome::ALL.map(|outcome| {
                let count = self.estimates[outcome.index()].load(Ordering::Relaxed);
                (vec![("outcome", outcome.as_str())], Value::Int(count))
            }),
        );
        for event in Event::ALL {
            let (name, help) = event.family();
            let count = self.events[event.index()].load(Ordering::Relaxed);
            out.family(name, Kind::Counter, help, [(vec![], Value::Int(count))]);
        }
        self.write_reaper(out);
        self.write_decisions(out);
        out.histogram(
            "garmr_admission_duration_seconds",
            "Time to admit or refuse a request (the budget check).",
            &self.admission.sample(),
        );
        out.histogram(
            "garmr_request_duration_seconds",
            "Time from request to the end of the response, streams included.",
            &self.request_duration.sample(),
        );
        if let Some(callouts) = self.callouts.get() {
            super::callout::write(callouts, out);
        }
    }

    fn write_decisions(&self, out: &mut Exposition) {
        out.family(
            "garmr_decision_records_dropped_total",
            Kind::Counter,
            "Requests whose decision records were not stored for the admin lookup, by reason; \
             never retried.",
            DecisionDrop::ALL.map(|reason| {
                let count = self.decisions_dropped[reason.index()].load(Ordering::Relaxed);
                (vec![("reason", reason.as_str())], Value::Int(count))
            }),
        );
        out.family(
            "garmr_decision_records_expired_total",
            Kind::Counter,
            "Decision records deleted after database.decision_retention_days.",
            [(
                vec![],
                Value::Int(self.decisions_expired.load(Ordering::Relaxed)),
            )],
        );
        out.family(
            "garmr_decision_expiry_failures_total",
            Kind::Counter,
            "Decision expiry passes that stopped short; the rows wait for the next pass.",
            [(
                vec![],
                Value::Int(self.decision_expiry_failures.load(Ordering::Relaxed)),
            )],
        );
    }

    fn write_reaper(&self, out: &mut Exposition) {
        out.family(
            "garmr_holds_expired_total",
            Kind::Counter,
            "Strict holds the reaper settled at their estimate after they outlived their \
             lifetime with no settlement (hold_expired).",
            [(
                vec![],
                Value::Int(self.holds_expired.load(Ordering::Relaxed)),
            )],
        );
        out.family(
            "garmr_reaper_pass_failures_total",
            Kind::Counter,
            "Hold reaper passes that stopped short, by reason; the ledger they didn't read is \
             read again at the next pass.",
            ReaperFailure::ALL.map(|failure| {
                let count = self.reaper_failures[failure.index()].load(Ordering::Relaxed);
                (vec![("reason", failure.as_str())], Value::Int(count))
            }),
        );
        if let Some(since) = *lock(&self.reaper_caught_up) {
            out.family(
                "garmr_reaper_behind_seconds",
                Kind::Gauge,
                "Seconds since the hold reaper last read the ledger up to its cut-off (or \
                 started); a pass a minute keeps it under about a minute.",
                [(vec![], Value::Float(since.elapsed().as_secs_f64()))],
            );
        }
    }

    fn write_spend(&self, out: &mut Exposition) {
        let families = [
            (
                "garmr_spend_usd_micros_total",
                "Spend counted against budgets, in micro-dollars, by provider, team and model.",
                lock(&self.spend_micros).clone(),
            ),
            (
                "garmr_tokens_total",
                "Tokens counted against budgets, by provider, team and model.",
                lock(&self.tokens).clone(),
            ),
        ];
        for (name, help, values) in &families {
            out.family(
                name,
                Kind::Counter,
                help,
                values
                    .iter()
                    .map(|(key, count)| (key.labels(), Value::Int(*count))),
            );
        }
    }
}

/// Adds `amount` to `key`, or to the overflow key once the family is full.
fn add<K: Ord>(
    family: &Mutex<BTreeMap<K, u64>>,
    key: K,
    overflow: impl FnOnce(&K) -> K,
    amount: u64,
    max_series: usize,
) {
    let mut map = lock(family);
    let key = if map.contains_key(&key) || map.len() < max_series {
        key
    } else {
        overflow(&key)
    };
    let total = map.entry(key).or_insert(0);
    *total = total.saturating_add(amount);
}

/// A poisoned lock still holds valid counts: keep counting.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts per bucket (the last is `+Inf`), the sum in microseconds, and the
/// total.
pub(super) struct Histogram {
    bounds: &'static [f64],
    counts: Vec<AtomicU64>,
    sum_micros: AtomicU64,
    count: AtomicU64,
}

impl Histogram {
    pub(super) fn new(bounds: &'static [f64]) -> Self {
        Self {
            bounds,
            counts: (0..=bounds.len()).map(|_| AtomicU64::new(0)).collect(),
            sum_micros: AtomicU64::new(0),
            count: AtomicU64::new(0),
        }
    }

    pub(super) fn observe(&self, took: Duration) {
        let seconds = took.as_secs_f64();
        let bucket = self
            .bounds
            .iter()
            .position(|bound| seconds <= *bound)
            .unwrap_or(self.bounds.len());
        self.counts[bucket].fetch_add(1, Ordering::Relaxed);
        let micros = u64::try_from(took.as_micros()).unwrap_or(u64::MAX);
        self.sum_micros.fetch_add(micros, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    /// Cumulative counts at each bound, as the format wants.
    pub(super) fn sample(&self) -> HistogramSample {
        let mut cumulative = 0;
        let buckets = self
            .bounds
            .iter()
            .zip(&self.counts)
            .map(|(bound, count)| {
                cumulative += count.load(Ordering::Relaxed);
                (*bound, cumulative)
            })
            .collect();
        HistogramSample {
            buckets,
            sum: self.sum_micros.load(Ordering::Relaxed) as f64 / 1e6,
            count: self.count.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrape(metrics: &Metrics) -> String {
        let mut out = Exposition::new();
        metrics.write(&mut out);
        out.finish()
    }

    fn series<'a>(
        provider: &'a str,
        team: &'a str,
        developer: &'a str,
        model: &'a str,
    ) -> Series<'a> {
        Series {
            provider,
            team,
            developer,
            model,
        }
    }

    fn anthropic<'a>(team: &'a str, developer: &'a str, model: &'a str) -> Series<'a> {
        series("anthropic", team, developer, model)
    }

    #[test]
    fn requests_spend_and_tokens_are_counted_by_provider_team_and_model() {
        // Arrange
        let metrics = Metrics::new(false);

        // Act
        metrics.request(
            Some(200),
            anthropic("payments", "alice", "claude-sonnet-5-5"),
        );
        metrics.request(Some(200), anthropic("payments", "bob", "claude-sonnet-5-5"));
        metrics.request(Some(403), anthropic("search", "carol", "claude-haiku-5-5"));
        metrics.spend(
            anthropic("payments", "alice", "claude-sonnet-5-5"),
            1_500,
            30,
        );
        metrics.spend(anthropic("payments", "bob", "claude-sonnet-5-5"), 500, 10);

        // Assert
        let text = scrape(&metrics);
        assert!(text.contains(
            "garmr_requests_total{model=\"claude-sonnet-5-5\",provider=\"anthropic\",status=\"200\",team=\"payments\"} 2\n"
        ), "{text}");
        assert!(text.contains(
            "garmr_requests_total{model=\"claude-haiku-5-5\",provider=\"anthropic\",status=\"403\",team=\"search\"} 1\n"
        ));
        assert!(text.contains(
            "garmr_spend_usd_micros_total{model=\"claude-sonnet-5-5\",provider=\"anthropic\",team=\"payments\"} 2000\n"
        ));
        assert!(text.contains(
            "garmr_tokens_total{model=\"claude-sonnet-5-5\",provider=\"anthropic\",team=\"payments\"} 40\n"
        ));
        assert!(!text.contains("member"), "off by default");
    }

    #[test]
    fn alias_fallbacks_are_counted_by_provider_and_reason() {
        // Arrange
        let metrics = Metrics::new(false);

        // Act
        metrics.alias_fell_back("vllm", ReasonCode::UpstreamError);
        metrics.alias_fell_back("vllm", ReasonCode::UpstreamError);
        metrics.alias_fell_back("dead", ReasonCode::UpstreamUnavailable);

        // Assert
        let text = scrape(&metrics);
        assert!(
            text.contains(
                "garmr_alias_fallbacks_total{provider=\"vllm\",reason=\"upstream_error\"} 2\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "garmr_alias_fallbacks_total{provider=\"dead\",reason=\"upstream_unavailable\"} 1\n"
            ),
            "{text}"
        );
    }

    #[test]
    fn alias_fallbacks_past_the_series_cap_count_under_other() {
        // Arrange: room for one series.
        let metrics = Metrics::bounded(false, 1);
        metrics.alias_fell_back("vllm", ReasonCode::UpstreamError);

        // Act
        metrics.alias_fell_back("dead", ReasonCode::UpstreamUnavailable);
        metrics.alias_fell_back("vllm", ReasonCode::UpstreamError);

        // Assert: the reason is kept, the provider becomes `other`.
        let text = scrape(&metrics);
        assert!(
            text.contains(
                "garmr_alias_fallbacks_total{provider=\"vllm\",reason=\"upstream_error\"} 2\n"
            ),
            "{text}"
        );
        assert!(text.contains(
            "garmr_alias_fallbacks_total{provider=\"other\",reason=\"upstream_unavailable\"} 1\n"
        ), "{text}");
    }

    #[test]
    fn two_providers_are_counted_apart() {
        // Arrange
        let metrics = Metrics::new(false);

        // Act
        metrics.request(
            Some(200),
            anthropic("payments", "alice", "claude-sonnet-5-5"),
        );
        metrics.request(
            Some(200),
            series("ollama", "payments", "alice", "llama3.1:latest"),
        );
        metrics.request(Some(404), series("none", "payments", "alice", "other"));
        metrics.spend(
            series("ollama", "payments", "alice", "llama3.1:latest"),
            0,
            267,
        );

        // Assert
        let text = scrape(&metrics);
        for line in [
            "garmr_requests_total{model=\"claude-sonnet-5-5\",provider=\"anthropic\",status=\"200\",team=\"payments\"} 1\n",
            "garmr_requests_total{model=\"llama3.1:latest\",provider=\"ollama\",status=\"200\",team=\"payments\"} 1\n",
            "garmr_requests_total{model=\"other\",provider=\"none\",status=\"404\",team=\"payments\"} 1\n",
            "garmr_spend_usd_micros_total{model=\"llama3.1:latest\",provider=\"ollama\",team=\"payments\"} 0\n",
            "garmr_tokens_total{model=\"llama3.1:latest\",provider=\"ollama\",team=\"payments\"} 267\n",
        ] {
            assert!(text.contains(line), "{line}in\n{text}");
        }
    }

    #[test]
    fn per_member_labels_are_added_when_enabled() {
        // Arrange
        let metrics = Metrics::new(true);

        // Act
        metrics.request(
            Some(200),
            anthropic("payments", "alice", "claude-sonnet-5-5"),
        );

        // Assert
        let text = scrape(&metrics);
        assert!(text.contains(
            "garmr_requests_total{model=\"claude-sonnet-5-5\",provider=\"anthropic\",status=\"200\",team=\"payments\",member=\"alice\"} 1\n"
        ), "{text}");
        assert!(!text.contains("developer"), "the label is member: {text}");
    }

    #[test]
    fn label_sets_past_the_cap_are_counted_under_other_keeping_the_provider() {
        // Arrange: room for two label sets.
        let metrics = Metrics::bounded(false, 2);

        // Act
        for team in ["a", "b", "c", "d"] {
            metrics.spend(anthropic(team, "dev", "claude-sonnet-5-5"), 1, 1);
        }
        metrics.spend(anthropic("a", "dev", "claude-sonnet-5-5"), 1, 1);
        metrics.spend(series("ollama", "a", "dev", "llama3.1:latest"), 1, 1);

        // Assert
        let text = scrape(&metrics);
        assert!(text.contains(
            "garmr_spend_usd_micros_total{model=\"claude-sonnet-5-5\",provider=\"anthropic\",team=\"a\"} 2\n"
        ));
        assert!(text.contains(
            "garmr_spend_usd_micros_total{model=\"other\",provider=\"anthropic\",team=\"other\"} 2\n"
        ), "{text}");
        assert!(text.contains(
            "garmr_spend_usd_micros_total{model=\"other\",provider=\"ollama\",team=\"other\"} 1\n"
        ), "{text}");
        assert!(!text.contains("team=\"d\""));
        assert!(!text.contains("llama3"));
    }

    #[test]
    fn past_the_cap_members_are_other_too() {
        // Arrange
        let metrics = Metrics::bounded(true, 1);

        // Act
        metrics.request(Some(200), anthropic("a", "alice", "claude-sonnet-5-5"));
        metrics.request(Some(200), anthropic("b", "bob", "claude-sonnet-5-5"));

        // Assert
        assert!(scrape(&metrics).contains(
            "garmr_requests_total{model=\"other\",provider=\"anthropic\",status=\"200\",team=\"other\",member=\"other\"} 1\n"
        ));
    }

    #[test]
    fn every_refusal_reason_and_event_is_written_from_the_first_scrape() {
        // Arrange
        let metrics = Metrics::new(false);

        // Act
        metrics.refused(Refusal::Backlog);
        metrics.event(Event::StoreDown);
        let text = scrape(&metrics);

        // Assert
        assert!(text.contains("garmr_admission_refusals_total{reason=\"backlog\"} 1\n"));
        for reason in Refusal::ALL {
            assert!(
                text.contains(&format!("reason=\"{}\"", reason.as_str())),
                "{reason:?}"
            );
        }
        assert!(text.contains("garmr_store_down_total 1\n"));
        for event in Event::ALL {
            assert!(
                text.contains(&format!("# TYPE {} counter", event.family().0)),
                "{event:?}"
            );
        }
    }

    #[test]
    fn the_refusal_labels_a_client_also_sees_are_its_reason_codes() {
        // Arrange: the four refusals that have a code of their own. The other
        // six are operator-only (clients see `budget_unavailable` or
        // `gateway_busy`) and keep their names.
        let shared = [
            (Refusal::Exhausted, ReasonCode::BudgetExhausted),
            (Refusal::ModelNotPriced, ReasonCode::ModelNotPriced),
            (Refusal::Unpriceable, ReasonCode::CostNotEstimable),
            (Refusal::NoPriceBook, ReasonCode::ProviderNotPriced),
            (Refusal::RateLimited, ReasonCode::RateLimited),
        ];

        // Act + Assert
        for (refusal, code) in shared {
            assert_eq!(refusal.as_str(), code.as_str(), "{refusal:?}");
        }
    }

    #[test]
    fn the_reaper_s_counters_are_written_from_the_first_scrape() {
        // Arrange
        let metrics = Metrics::new(false);

        // Act
        let before = scrape(&metrics);
        metrics.holds_expired(3);
        metrics.holds_expired(0);
        metrics.reaper_failed(ReaperFailure::Timeout);
        let after = scrape(&metrics);

        // Assert
        assert!(before.contains("garmr_holds_expired_total 0\n"), "{before}");
        for failure in ReaperFailure::ALL {
            assert!(
                before.contains(&format!(
                    "garmr_reaper_pass_failures_total{{reason=\"{}\"}} 0\n",
                    failure.as_str()
                )),
                "{failure:?} in\n{before}"
            );
        }
        assert!(after.contains("garmr_holds_expired_total 3\n"), "{after}");
        assert!(after.contains("garmr_reaper_pass_failures_total{reason=\"timeout\"} 1\n"));
        assert!(after.contains("garmr_reaper_pass_failures_total{reason=\"read\"} 0\n"));
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn tool_calls_are_counted_by_server_tool_status_and_team() {
        // Arrange
        let metrics = Metrics::new(false);
        let call = |server, tool, team, developer| ToolSeries {
            server,
            tool,
            team,
            developer,
        };

        // Act
        metrics.tool_call(Some(200), call("search", "web", "payments", "alice"));
        metrics.tool_call(Some(200), call("search", "web", "payments", "bob"));
        metrics.tool_call(Some(403), call("files", "delete", "search", "carol"));
        metrics.tool_call(None, call("search", "web", "payments", "alice"));

        // Assert
        let text = scrape(&metrics);
        for line in [
            "garmr_tool_calls_total{server=\"search\",status=\"200\",team=\"payments\",tool=\"web\"} 2\n",
            "garmr_tool_calls_total{server=\"files\",status=\"403\",team=\"search\",tool=\"delete\"} 1\n",
            "garmr_tool_calls_total{server=\"search\",status=\"none\",team=\"payments\",tool=\"web\"} 1\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        assert!(!text.contains("member"), "off by default");
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn tool_calls_include_member_label_when_per_member_is_enabled() {
        // Arrange
        let metrics = Metrics::new(true);

        // Act
        metrics.tool_call(
            Some(200),
            ToolSeries {
                server: "search",
                tool: "web",
                team: "payments",
                developer: "alice",
            },
        );

        // Assert
        let text = scrape(&metrics);
        assert!(
            text.contains(
                "garmr_tool_calls_total{server=\"search\",status=\"200\",team=\"payments\",tool=\"web\",member=\"alice\"} 1\n"
            ),
            "{text}"
        );
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn tool_calls_past_the_series_cap_count_under_other() {
        // Arrange: room for two label sets.
        let metrics = Metrics::bounded(true, 2);
        let call = |server, tool, team, developer| ToolSeries {
            server,
            tool,
            team,
            developer,
        };

        // Act: two series fill the cap; new server/tool/team/member overflow to `other`.
        metrics.tool_call(Some(200), call("search", "web", "a", "alice"));
        metrics.tool_call(Some(200), call("files", "read", "b", "bob"));
        metrics.tool_call(Some(200), call("extra", "write", "c", "carol"));
        metrics.tool_call(Some(200), call("search", "fetch", "d", "dave"));
        // Existing series still increments its own bucket.
        metrics.tool_call(Some(200), call("search", "web", "a", "alice"));

        // Assert
        let text = scrape(&metrics);
        assert!(
            text.contains(
                "garmr_tool_calls_total{server=\"search\",status=\"200\",team=\"a\",tool=\"web\",member=\"alice\"} 2\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "garmr_tool_calls_total{server=\"other\",status=\"200\",team=\"other\",tool=\"other\",member=\"other\"} 2\n"
            ),
            "{text}"
        );
        assert!(!text.contains("server=\"extra\""), "{text}");
        assert!(!text.contains("tool=\"write\""), "{text}");
        assert!(!text.contains("tool=\"fetch\""), "{text}");
    }

    #[test]
    fn dropped_decision_records_are_counted_by_reason_from_the_first_scrape() {
        // Arrange
        let metrics = Metrics::new(false);

        // Act
        let before = scrape(&metrics);
        metrics.decisions_dropped(DecisionDrop::WriteFailed, 3);
        let after = scrape(&metrics);

        // Assert
        for reason in DecisionDrop::ALL {
            assert!(
                before.contains(&format!(
                    "garmr_decision_records_dropped_total{{reason=\"{}\"}} 0\n",
                    reason.as_str()
                )),
                "{reason:?} in\n{before}"
            );
        }
        assert!(
            after.contains("garmr_decision_records_dropped_total{reason=\"write_failed\"} 3\n")
        );
        assert!(after.contains("garmr_decision_records_dropped_total{reason=\"queue_full\"} 0\n"));
        assert!(
            before.contains("garmr_decision_records_expired_total 0\n"),
            "{before}"
        );
        metrics.decisions_expired(4);
        assert!(scrape(&metrics).contains("garmr_decision_records_expired_total 4\n"));
        assert!(
            before.contains("garmr_decision_expiry_failures_total 0\n"),
            "{before}"
        );
        metrics.decision_expiry_failed();
        assert!(scrape(&metrics).contains("garmr_decision_expiry_failures_total 1\n"));
    }

    /// The value of the reaper's lag gauge in `text`, if written.
    fn behind(text: &str) -> Option<f64> {
        text.lines()
            .find_map(|line| line.strip_prefix("garmr_reaper_behind_seconds "))
            .map(|value| value.parse().expect("a number"))
    }

    #[test]
    fn the_reaper_s_lag_is_written_only_once_a_reaper_starts_and_resets_when_it_catches_up() {
        // Arrange
        let metrics = Metrics::new(false);
        assert_eq!(behind(&scrape(&metrics)), None, "no reaper, no gauge");

        // Act: started, then a while with no complete pass.
        metrics.reaper_started();
        std::thread::sleep(Duration::from_millis(30));
        metrics.reaper_started();
        let lagging = behind(&scrape(&metrics)).expect("written once started");
        metrics.reaper_caught_up();
        let caught_up = behind(&scrape(&metrics)).expect("still written");

        // Assert: a second start doesn't reset it; catching up does.
        assert!(lagging >= 0.03, "{lagging}");
        assert!(caught_up < lagging, "{caught_up} < {lagging}");
    }

    #[test]
    fn every_variant_s_index_is_its_place_in_all() {
        for (place, reason) in Refusal::ALL.iter().enumerate() {
            assert_eq!(reason.index(), place, "{reason:?}");
        }
        for (place, event) in Event::ALL.iter().enumerate() {
            assert_eq!(event.index(), place, "{event:?}");
        }
        for (place, failure) in ReaperFailure::ALL.iter().enumerate() {
            assert_eq!(failure.index(), place, "{failure:?}");
        }
    }

    #[test]
    fn timings_land_in_cumulative_buckets() {
        // Arrange
        let metrics = Metrics::new(false);

        // Act
        metrics.admission_took(Duration::from_micros(800));
        metrics.admission_took(Duration::from_millis(3));
        metrics.admission_took(Duration::from_secs(9));

        // Assert
        let text = scrape(&metrics);
        assert!(text.contains("garmr_admission_duration_seconds_bucket{le=\"0.001\"} 1\n"));
        assert!(text.contains("garmr_admission_duration_seconds_bucket{le=\"0.005\"} 2\n"));
        assert!(text.contains("garmr_admission_duration_seconds_bucket{le=\"2.5\"} 2\n"));
        assert!(text.contains("garmr_admission_duration_seconds_bucket{le=\"+Inf\"} 3\n"));
        assert!(text.contains("garmr_admission_duration_seconds_count 3\n"));
    }
}
