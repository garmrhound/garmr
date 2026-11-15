//! What Garmr counts as it runs: requests, spend and tokens by team and
//! model (and developer, if enabled), refusals by reason, failures, and two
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
    time::Duration,
};

use super::exposition::{Exposition, HistogramSample, Kind, Value};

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
}

impl Refusal {
    /// In declaration order, so a variant's index is `self as usize`.
    pub const ALL: [Self; 10] = [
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
    ];

    fn as_str(self) -> &'static str {
        match self {
            Self::Exhausted => "exhausted",
            Self::ModelNotPriced => "model_not_priced",
            Self::Unpriceable => "unpriceable",
            Self::Backlog => "backlog",
            Self::OutageBlock => "outage_block",
            Self::BufferFull => "buffer_full",
            Self::StoreBusy => "store_busy",
            Self::StoreError => "store_error",
            Self::OrgMissing => "org_missing",
            Self::NoPriceBook => "no_price_book",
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

/// Requests by status, team, model and (if enabled) developer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct RequestKey {
    /// The HTTP status as written, such as `200`.
    status: String,
    team: String,
    model: String,
    developer: Option<String>,
}

/// Spend and tokens by team, model and (if enabled) developer.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SpendKey {
    team: String,
    model: String,
    developer: Option<String>,
}

/// Every counter, gauge-free: the live gauges are read at scrape time.
pub struct Metrics {
    per_developer: bool,
    max_series: usize,
    requests: Mutex<BTreeMap<RequestKey, u64>>,
    spend_micros: Mutex<BTreeMap<SpendKey, u64>>,
    tokens: Mutex<BTreeMap<SpendKey, u64>>,
    refusals: [AtomicU64; Refusal::ALL.len()],
    events: [AtomicU64; Event::ALL.len()],
    admission: Histogram,
    request_duration: Histogram,
}

impl std::fmt::Debug for Metrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Metrics")
            .field("per_developer", &self.per_developer)
            .finish_non_exhaustive()
    }
}

impl Metrics {
    /// `per_developer` adds a `developer` label to requests and spend.
    #[must_use]
    pub fn new(per_developer: bool) -> Self {
        Self::bounded(per_developer, MAX_SERIES)
    }

    fn bounded(per_developer: bool, max_series: usize) -> Self {
        Self {
            per_developer,
            max_series,
            requests: Mutex::default(),
            spend_micros: Mutex::default(),
            tokens: Mutex::default(),
            refusals: Default::default(),
            events: Default::default(),
            admission: Histogram::new(ADMISSION_BOUNDS),
            request_duration: Histogram::new(REQUEST_BOUNDS),
        }
    }

    /// A finished request. `model` is already a safe, bounded label.
    /// `status` is `None` for a request that ended with no response.
    pub fn request(&self, status: Option<u16>, team: &str, developer: &str, model: &str) {
        let status = status.map_or_else(|| "none".to_owned(), |status| status.to_string());
        let key = RequestKey {
            status: status.clone(),
            team: team.to_owned(),
            model: model.to_owned(),
            developer: self.developer(developer),
        };
        let overflow = || RequestKey {
            status: status.clone(),
            team: OTHER.into(),
            model: OTHER.into(),
            developer: self.per_developer.then(|| OTHER.into()),
        };
        add(&self.requests, key, overflow, 1, self.max_series);
    }

    /// Spend settled against the budgets.
    pub fn spend(&self, team: &str, developer: &str, model: &str, micros: u64, tokens: u64) {
        let key = SpendKey {
            team: team.to_owned(),
            model: model.to_owned(),
            developer: self.developer(developer),
        };
        let overflow = || SpendKey {
            team: OTHER.into(),
            model: OTHER.into(),
            developer: self.per_developer.then(|| OTHER.into()),
        };
        add(
            &self.spend_micros,
            key.clone(),
            overflow,
            micros,
            self.max_series,
        );
        add(&self.tokens, key, overflow, tokens, self.max_series);
    }

    pub fn refused(&self, reason: Refusal) {
        self.refusals[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    pub fn event(&self, event: Event) {
        self.events[event.index()].fetch_add(1, Ordering::Relaxed);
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
            "Finished requests by status, team and model.",
            requests.iter().map(|(key, count)| {
                let mut labels = vec![
                    ("model", key.model.as_str()),
                    ("status", key.status.as_str()),
                    ("team", key.team.as_str()),
                ];
                if let Some(developer) = &key.developer {
                    labels.push(("developer", developer));
                }
                (labels, Value::Int(*count))
            }),
        );
        self.write_spend(out);
        out.family(
            "garmr_admission_refusals_total",
            Kind::Counter,
            "Requests turned away before reaching the provider, by reason.",
            Refusal::ALL.map(|reason| {
                let count = self.refusals[reason.index()].load(Ordering::Relaxed);
                (vec![("reason", reason.as_str())], Value::Int(count))
            }),
        );
        for event in Event::ALL {
            let (name, help) = event.family();
            let count = self.events[event.index()].load(Ordering::Relaxed);
            out.family(name, Kind::Counter, help, [(vec![], Value::Int(count))]);
        }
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
    }

    fn write_spend(&self, out: &mut Exposition) {
        let families = [
            (
                "garmr_spend_usd_micros_total",
                "Spend counted against budgets, in micro-dollars, by team and model.",
                lock(&self.spend_micros).clone(),
            ),
            (
                "garmr_tokens_total",
                "Tokens counted against budgets, by team and model.",
                lock(&self.tokens).clone(),
            ),
        ];
        for (name, help, values) in &families {
            out.family(
                name,
                Kind::Counter,
                help,
                values.iter().map(|(key, count)| {
                    let mut labels =
                        vec![("model", key.model.as_str()), ("team", key.team.as_str())];
                    if let Some(developer) = &key.developer {
                        labels.push(("developer", developer));
                    }
                    (labels, Value::Int(*count))
                }),
            );
        }
    }

    fn developer(&self, developer: &str) -> Option<String> {
        self.per_developer.then(|| developer.to_owned())
    }
}

/// Adds `amount` to `key`, or to the overflow key once the family is full.
fn add<K: Ord>(
    family: &Mutex<BTreeMap<K, u64>>,
    key: K,
    overflow: impl FnOnce() -> K,
    amount: u64,
    max_series: usize,
) {
    let mut map = lock(family);
    let key = if map.contains_key(&key) || map.len() < max_series {
        key
    } else {
        overflow()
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
struct Histogram {
    bounds: &'static [f64],
    counts: Vec<AtomicU64>,
    sum_micros: AtomicU64,
    count: AtomicU64,
}

impl Histogram {
    fn new(bounds: &'static [f64]) -> Self {
        Self {
            bounds,
            counts: (0..=bounds.len()).map(|_| AtomicU64::new(0)).collect(),
            sum_micros: AtomicU64::new(0),
            count: AtomicU64::new(0),
        }
    }

    fn observe(&self, took: Duration) {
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
    fn sample(&self) -> HistogramSample {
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

    #[test]
    fn requests_spend_and_tokens_are_counted_by_team_and_model() {
        // Arrange
        let metrics = Metrics::new(false);

        // Act
        metrics.request(Some(200), "payments", "alice", "claude-sonnet-5-5");
        metrics.request(Some(200), "payments", "bob", "claude-sonnet-5-5");
        metrics.request(Some(403), "search", "carol", "claude-haiku-5-5");
        metrics.spend("payments", "alice", "claude-sonnet-5-5", 1_500, 30);
        metrics.spend("payments", "bob", "claude-sonnet-5-5", 500, 10);

        // Assert
        let text = scrape(&metrics);
        assert!(text.contains(
            "garmr_requests_total{model=\"claude-sonnet-5-5\",status=\"200\",team=\"payments\"} 2\n"
        ));
        assert!(text.contains(
            "garmr_requests_total{model=\"claude-haiku-5-5\",status=\"403\",team=\"search\"} 1\n"
        ));
        assert!(text.contains(
            "garmr_spend_usd_micros_total{model=\"claude-sonnet-5-5\",team=\"payments\"} 2000\n"
        ));
        assert!(
            text.contains("garmr_tokens_total{model=\"claude-sonnet-5-5\",team=\"payments\"} 40\n")
        );
        assert!(!text.contains("developer"), "off by default");
    }

    #[test]
    fn per_developer_labels_are_added_when_enabled() {
        // Arrange
        let metrics = Metrics::new(true);

        // Act
        metrics.request(Some(200), "payments", "alice", "claude-sonnet-5-5");

        // Assert
        assert!(scrape(&metrics).contains(
            "garmr_requests_total{model=\"claude-sonnet-5-5\",status=\"200\",team=\"payments\",developer=\"alice\"} 1\n"
        ));
    }

    #[test]
    fn label_sets_past_the_cap_are_counted_under_other() {
        // Arrange: room for two label sets.
        let metrics = Metrics::bounded(false, 2);

        // Act
        for team in ["a", "b", "c", "d"] {
            metrics.spend(team, "dev", "claude-sonnet-5-5", 1, 1);
        }
        metrics.spend("a", "dev", "claude-sonnet-5-5", 1, 1);

        // Assert
        let text = scrape(&metrics);
        assert!(
            text.contains(
                "garmr_spend_usd_micros_total{model=\"claude-sonnet-5-5\",team=\"a\"} 2\n"
            )
        );
        assert!(text.contains("garmr_spend_usd_micros_total{model=\"other\",team=\"other\"} 2\n"));
        assert!(!text.contains("team=\"d\""));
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
    fn every_variant_s_index_is_its_place_in_all() {
        for (place, reason) in Refusal::ALL.iter().enumerate() {
            assert_eq!(reason.index(), place, "{reason:?}");
        }
        for (place, event) in Event::ALL.iter().enumerate() {
            assert_eq!(event.index(), place, "{event:?}");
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
