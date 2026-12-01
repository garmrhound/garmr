//! Prometheus metrics: what Garmr counts as it runs (`registry`), the
//! sink that counts finished requests (`sink`), and the text format a
//! scrape reads (`exposition`). Served on their own listener, from memory
//! only, so a scrape works while Postgres is down.

pub mod exposition;
mod labels;
mod registry;
mod sink;

pub use exposition::{CONTENT_TYPE, Exposition};
pub use labels::{ModelLabels, UNROUTED};
pub use registry::{Event, MAX_SERIES, Metrics, OTHER, ReaperFailure, Refusal, Series};
pub use sink::MetricsSink;

use exposition::{Kind, Value};

use crate::store_mode::StoreMode;

/// What a scrape reads live: the store mode, the store's health, the
/// outage buffer, the settlement backlog and the snapshot's age. Plain
/// numbers, so this module doesn't depend on the store.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Gauges {
    /// Durable or ephemeral; `None` when the caller didn't say (tests).
    pub store_mode: Option<StoreMode>,
    /// 0 up, 1 recovering, 2 down; `None` when Garmr has no store.
    pub store_health: Option<u8>,
    /// Seconds the store has been down or recovering; 0 while up.
    pub store_unhealthy_seconds: f64,
    pub outage_buffered: u64,
    pub outage_buffer_used: u64,
    pub outage_buffer_capacity: u64,
    pub outage_buffer_full: bool,
    pub settle_queued: u64,
    pub settle_in_flight: u64,
    pub settle_high_water: u64,
    pub snapshot_age_seconds: f64,
    /// Seconds since the spend resync last replaced the in-memory
    /// counters; `None` before the first, or with no resync (ephemeral).
    pub spend_resync_age_seconds: Option<f64>,
}

/// The whole scrape: every counter, then the live gauges.
#[must_use]
pub fn render(metrics: &Metrics, gauges: &Gauges) -> String {
    let mut out = Exposition::new();
    metrics.write(&mut out);
    if let Some(mode) = gauges.store_mode {
        out.family(
            "garmr_store_mode",
            Kind::Gauge,
            "Where keys, budgets and spend live: 1 for the mode in force (durable: Postgres; \
             ephemeral: memory, lost on restart).",
            [(vec![("mode", mode.as_str())], Value::Int(1))],
        );
    }
    let gauge = |out: &mut Exposition, name, help, value| {
        out.family(name, Kind::Gauge, help, [(vec![], value)]);
    };
    if let Some(health) = gauges.store_health {
        gauge(
            &mut out,
            "garmr_store_health",
            "Spend store health: 0 up, 1 recovering (replaying the outage buffer), 2 down.",
            Value::Int(u64::from(health)),
        );
        gauge(
            &mut out,
            "garmr_store_unhealthy_seconds",
            "Seconds the spend store has been down or recovering; 0 while up.",
            Value::Float(gauges.store_unhealthy_seconds),
        );
        let counts = [
            (
                "garmr_outage_buffer_entries",
                "Ledger writes buffered while the store is down.",
                gauges.outage_buffered,
            ),
            (
                "garmr_outage_buffer_used_slots",
                "Outage buffer slots taken (buffered, replaying, kept for settlements).",
                gauges.outage_buffer_used,
            ),
            (
                "garmr_outage_buffer_capacity_slots",
                "Outage buffer slots in all.",
                gauges.outage_buffer_capacity,
            ),
            (
                "garmr_outage_buffer_full",
                "1 while the outage buffer is refusing requests.",
                u64::from(gauges.outage_buffer_full),
            ),
            (
                "garmr_settle_queue_entries",
                "Settlements queued for the ledger writer.",
                gauges.settle_queued,
            ),
            (
                "garmr_settle_in_flight",
                "Admitted requests whose settlement isn't queued yet.",
                gauges.settle_in_flight,
            ),
            (
                "garmr_settle_high_water",
                "Queued plus in-flight settlements at which admission pushes back (503).",
                gauges.settle_high_water,
            ),
        ];
        for (name, help, value) in counts {
            gauge(&mut out, name, help, Value::Int(value));
        }
    }
    if let Some(age) = gauges.spend_resync_age_seconds {
        gauge(
            &mut out,
            "garmr_spend_resync_age_seconds",
            "Seconds since this gateway last reread every gateway's spend from Postgres; \
             the soft cap asks Postgres per request once it passes three resync intervals.",
            Value::Float(age),
        );
    }
    gauge(
        &mut out,
        "garmr_snapshot_age_seconds",
        "Seconds since the control snapshot (keys, budgets, policies) was loaded.",
        Value::Float(gauges.snapshot_age_seconds),
    );
    out.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scrape_has_the_counters_and_every_live_gauge() {
        // Arrange
        let metrics = Metrics::new(false);
        let gauges = Gauges {
            store_mode: Some(StoreMode::Durable),
            store_health: Some(2),
            store_unhealthy_seconds: 12.5,
            outage_buffered: 3,
            outage_buffer_used: 5,
            outage_buffer_capacity: 100,
            outage_buffer_full: false,
            settle_queued: 7,
            settle_in_flight: 2,
            settle_high_water: 12_288,
            snapshot_age_seconds: 4.0,
            spend_resync_age_seconds: Some(0.5),
        };

        // Act
        let text = render(&metrics, &gauges);

        // Assert
        for line in [
            "garmr_store_health 2\n",
            "garmr_store_unhealthy_seconds 12.5\n",
            "garmr_outage_buffer_entries 3\n",
            "garmr_outage_buffer_used_slots 5\n",
            "garmr_outage_buffer_capacity_slots 100\n",
            "garmr_outage_buffer_full 0\n",
            "garmr_settle_queue_entries 7\n",
            "garmr_settle_in_flight 2\n",
            "garmr_settle_high_water 12288\n",
            "garmr_snapshot_age_seconds 4\n",
            "garmr_spend_resync_age_seconds 0.5\n",
            "garmr_store_mode{mode=\"durable\"} 1\n",
            "# TYPE garmr_requests_total counter\n",
        ] {
            assert!(text.contains(line), "missing {line:?} in\n{text}");
        }
        assert!(text.ends_with('\n'));
    }

    #[test]
    fn without_a_store_only_the_snapshot_age_is_a_gauge() {
        // Act
        let text = render(&Metrics::new(false), &Gauges::default());

        // Assert
        assert!(!text.contains("garmr_store_health"));
        assert!(!text.contains("garmr_store_mode"));
        assert!(!text.contains("garmr_spend_resync_age_seconds"));
        assert!(text.contains("garmr_snapshot_age_seconds 0\n"));
    }
}
