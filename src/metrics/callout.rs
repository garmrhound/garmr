//! Callout metrics (milestone 5c): calls per entry by outcome, and each
//! entry's call latency. The entries are the config's `[[extensions]]`,
//! registered once at startup ([`super::Metrics::register_callouts`]), so
//! the `name` label is bounded by the config and every series is written
//! from the first scrape, zeros included. A callout's own `reason` code is
//! never a label: a callout can't grow the label set.

use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use super::{
    exposition::{Exposition, Kind, Value},
    registry::Histogram,
};

/// A callout's time is bounded by `timeout_ms` (at most 1 s): buckets up to
/// 1 s, with the top one catching timeouts.
pub(super) const CALLOUT_BOUNDS: &[f64] = &[
    0.001, 0.002_5, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0,
];

/// How one callout call (or a call not made) ended: the `outcome` label of
/// `garmr_callout_calls_total`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CalloutOutcome {
    /// The callout allowed the request.
    Allowed,
    /// The callout denied it, a malformed denial included.
    Denied,
    /// The call failed and `on_failure = "deny"` refused the request.
    Failed,
    /// The call failed and `on_failure = "skip"` let the request on.
    Skipped,
    /// The request body was over the cap: refused, nothing sent.
    TooLarge,
    /// A call made for `POST /garmr/v1/estimate/…`, whatever it answered:
    /// estimates are never counted as requests.
    Estimate,
}

impl CalloutOutcome {
    /// In declaration order, so a variant's index is `self as usize`.
    pub const ALL: [Self; 6] = [
        Self::Allowed,
        Self::Denied,
        Self::Failed,
        Self::Skipped,
        Self::TooLarge,
        Self::Estimate,
    ];

    /// The `outcome` label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Denied => "denied",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
            Self::TooLarge => "too_large",
            Self::Estimate => "estimate",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// One registered entry's counters and latency.
pub(super) struct CalloutSeries {
    name: String,
    slot: &'static str,
    calls: [AtomicU64; CalloutOutcome::ALL.len()],
    duration: Histogram,
}

impl CalloutSeries {
    pub(super) fn new(name: String, slot: &'static str) -> Self {
        Self {
            name,
            slot,
            calls: Default::default(),
            duration: Histogram::new(CALLOUT_BOUNDS),
        }
    }

    /// One outcome, and the call's time when a call was made.
    pub(super) fn record(&self, outcome: CalloutOutcome, took: Option<Duration>) {
        self.calls[outcome.index()].fetch_add(1, Ordering::Relaxed);
        if let Some(took) = took {
            self.duration.observe(took);
        }
    }

    pub(super) fn name(&self) -> &str {
        &self.name
    }
}

/// Writes both families for `series`, every entry and outcome, zeros
/// included. With no callouts configured, nothing is written.
pub(super) fn write(series: &[CalloutSeries], out: &mut Exposition) {
    if series.is_empty() {
        return;
    }
    out.family(
        "garmr_callout_calls_total",
        Kind::Counter,
        "Callout calls by entry name, slot and outcome; estimate counts the calls made for \
         the estimate routes.",
        series.iter().flat_map(|entry| {
            CalloutOutcome::ALL.map(|outcome| {
                let count = entry.calls[outcome.index()].load(Ordering::Relaxed);
                (
                    vec![
                        ("name", entry.name.as_str()),
                        ("outcome", outcome.as_str()),
                        ("slot", entry.slot),
                    ],
                    Value::Int(count),
                )
            })
        }),
    );
    out.labelled_histograms(
        "garmr_callout_duration_seconds",
        "Time for one callout call, by entry name, to its answer, failure or timeout.",
        series
            .iter()
            .map(|entry| (vec![("name", entry.name.as_str())], entry.duration.sample())),
    );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::CalloutOutcome;
    use crate::metrics::{Exposition, Metrics};

    fn scrape(metrics: &Metrics) -> String {
        let mut out = Exposition::new();
        metrics.write(&mut out);
        out.finish()
    }

    #[test]
    fn with_no_callouts_neither_family_is_written() {
        // Act
        let text = scrape(&Metrics::new(false));

        // Assert
        assert!(!text.contains("garmr_callout"), "{text}");
    }

    #[test]
    fn every_registered_entry_and_outcome_is_written_from_the_first_scrape() {
        // Arrange
        let metrics = Metrics::new(false);
        metrics.register_callouts([("office-hours", "policy"), ("model-ban", "policy")]);

        // Act
        let text = scrape(&metrics);

        // Assert
        for name in ["office-hours", "model-ban"] {
            for outcome in CalloutOutcome::ALL {
                let line = format!(
                    "garmr_callout_calls_total{{name=\"{name}\",outcome=\"{}\",slot=\"policy\"}} 0\n",
                    outcome.as_str()
                );
                assert!(text.contains(&line), "missing {line:?} in\n{text}");
            }
            let count = format!("garmr_callout_duration_seconds_count{{name=\"{name}\"}} 0\n");
            assert!(text.contains(&count), "missing {count:?} in\n{text}");
        }
    }

    #[test]
    fn calls_count_by_outcome_and_only_made_calls_are_timed() {
        // Arrange
        let metrics = Metrics::new(false);
        metrics.register_callouts([("office-hours", "policy")]);

        // Act
        metrics.callout_called(
            "office-hours",
            CalloutOutcome::Allowed,
            Some(Duration::from_millis(3)),
        );
        metrics.callout_called(
            "office-hours",
            CalloutOutcome::Denied,
            Some(Duration::from_millis(40)),
        );
        metrics.callout_called("office-hours", CalloutOutcome::TooLarge, None);
        metrics.callout_called("never-registered", CalloutOutcome::Allowed, None);
        let text = scrape(&metrics);

        // Assert
        for line in [
            "garmr_callout_calls_total{name=\"office-hours\",outcome=\"allowed\",slot=\"policy\"} 1\n",
            "garmr_callout_calls_total{name=\"office-hours\",outcome=\"denied\",slot=\"policy\"} 1\n",
            "garmr_callout_calls_total{name=\"office-hours\",outcome=\"too_large\",slot=\"policy\"} 1\n",
            "garmr_callout_duration_seconds_bucket{name=\"office-hours\",le=\"0.005\"} 1\n",
            "garmr_callout_duration_seconds_bucket{name=\"office-hours\",le=\"0.05\"} 2\n",
            "garmr_callout_duration_seconds_bucket{name=\"office-hours\",le=\"+Inf\"} 2\n",
            "garmr_callout_duration_seconds_count{name=\"office-hours\"} 2\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        assert!(!text.contains("never-registered"), "{text}");
    }

    #[test]
    fn a_second_registration_changes_nothing() {
        // Arrange
        let metrics = Metrics::new(false);
        metrics.register_callouts([("first", "policy")]);

        // Act
        metrics.register_callouts([("second", "policy")]);
        let text = scrape(&metrics);

        // Assert
        assert!(text.contains("name=\"first\""), "{text}");
        assert!(!text.contains("name=\"second\""), "{text}");
    }
}
