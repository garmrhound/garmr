//! [`MetricsSink`]: counts each finished request, then hands its record to
//! the next sink (the ledger, in `main`). Spend is the same pure
//! `budget_spend` the ledger settles with, so the two never disagree.

use std::sync::Arc;

use time::OffsetDateTime;

use super::{Metrics, OTHER};
use crate::{
    budget::settle::budget_spend,
    model_name,
    pricing::Catalog,
    record::{UsageRecord, UsageSink},
};

/// Counts requests, latency, spend and tokens, then passes each record on.
pub struct MetricsSink {
    inner: Arc<dyn UsageSink>,
    metrics: Arc<Metrics>,
    /// Bounds the model label: a model not in the catalog is `other`.
    catalog: Arc<Catalog>,
}

impl MetricsSink {
    #[must_use]
    pub fn new(inner: Arc<dyn UsageSink>, metrics: Arc<Metrics>, catalog: Arc<Catalog>) -> Self {
        Self {
            inner,
            metrics,
            catalog,
        }
    }

    /// The model the provider reported, or else the one requested, as a
    /// label; `other` unless the catalog lists it, so the label set stays
    /// small whatever clients send.
    fn model_label(&self, record: &UsageRecord) -> String {
        let raw = record.response_model.as_deref().or(record.model.as_deref());
        let today = OffsetDateTime::now_utc().date();
        raw.map(model_name::label)
            .filter(|label| self.catalog.model(label, today).is_some())
            .unwrap_or_else(|| OTHER.to_owned())
    }
}

impl UsageSink for MetricsSink {
    fn record(&self, record: UsageRecord) {
        // Counting must never stop the record reaching the ledger.
        let counted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let model = self.model_label(&record);
            let identity = &record.identity;
            self.metrics.request(
                record.status.map(|status| status.as_u16()),
                &identity.team,
                &identity.developer,
                &model,
            );
            self.metrics.request_took(record.latency);
            if let Some(settlement) = budget_spend(&record) {
                let micros = u64::try_from(settlement.amount.get()).unwrap_or(0);
                self.metrics.spend(
                    &identity.team,
                    &identity.developer,
                    &model,
                    micros,
                    settlement.tokens,
                );
            }
        }));
        if counted.is_err() {
            tracing::error!("counting a request's metrics panicked; the record is kept");
        }
        self.inner.record(record);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use axum::http::StatusCode;

    use super::*;
    use crate::{
        budget::test_support::admission,
        metrics::{Gauges, render},
        record::{
            BodyEnd,
            test_support::{Recorder, alice},
        },
        usage::{StreamOutcome, Usage},
    };

    fn record(response_model: &str, admitted: bool) -> UsageRecord {
        UsageRecord {
            request_id: "req_garmr_1".into(),
            identity: alice(),
            provider: Some("anthropic".into()),
            model: Some(response_model.into()),
            response_model: Some(response_model.into()),
            status: Some(StatusCode::OK),
            upstream_status: Some(StatusCode::OK),
            stream: false,
            usage: Some(Usage {
                input_tokens: 100,
                output_tokens: 20,
                ..Usage::ANTHROPIC_ZERO
            }),
            outcome: Some(StreamOutcome::Completed),
            body_end: Some(BodyEnd::Complete),
            usage_uncertain: false,
            latency: Duration::from_millis(40),
            admission: admitted.then(admission),
            upstream_request_id: Some("req_011CUpstream".into()),
        }
    }

    fn sink() -> (MetricsSink, Arc<Recorder>, Arc<Metrics>) {
        let inner = Arc::new(Recorder::default());
        let metrics = Arc::new(Metrics::new(false));
        let catalog = Arc::new(Catalog::built_in().expect("catalog"));
        let sink = MetricsSink::new(inner.clone(), Arc::clone(&metrics), catalog);
        (sink, inner, metrics)
    }

    fn scrape(metrics: &Metrics) -> String {
        render(metrics, &Gauges::default())
    }

    #[test]
    fn a_finished_request_is_counted_with_its_spend_and_passed_on() {
        // Arrange
        let (sink, inner, metrics) = sink();
        let finished = record("claude-sonnet-5-5", true);
        let spent = budget_spend(&finished).expect("ticketed").amount.get();

        // Act
        sink.record(finished);

        // Assert
        let text = scrape(&metrics);
        let team = &alice().team;
        assert!(text.contains(&format!(
            "garmr_requests_total{{model=\"claude-sonnet-5-5\",status=\"200\",team=\"{team}\"}} 1\n"
        )), "{text}");
        assert!(text.contains(&format!(
            "garmr_spend_usd_micros_total{{model=\"claude-sonnet-5-5\",team=\"{team}\"}} {spent}\n"
        )), "{text}");
        assert!(text.contains("garmr_request_duration_seconds_count 1\n"));
        assert_eq!(inner.0.lock().unwrap().len(), 1, "the ledger still gets it");
    }

    #[test]
    fn a_model_not_in_the_catalog_is_counted_as_other() {
        // Arrange
        let (sink, _, metrics) = sink();

        // Act
        sink.record(record("made-up-model\nwith-a-newline", false));

        // Assert
        let text = scrape(&metrics);
        assert!(text.contains("model=\"other\""), "{text}");
        assert!(!text.contains("made-up"));
        assert!(
            !text.contains("garmr_spend_usd_micros_total{"),
            "no ticket, no spend"
        );
    }
}
