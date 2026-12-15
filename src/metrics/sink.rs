//! [`MetricsSink`]: the completed event's metrics consumer
//! (`record::outbox`), which counts each finished request. Spend is the same pure
//! `budget_spend` the ledger settles with, so the two never disagree.

use std::sync::Arc;

use super::{Metrics, ModelLabels, Series};
#[cfg(feature = "mcp")]
use super::{ToolLabels, ToolSeries};
use crate::{
    budget::settle::budget_spend,
    record::{
        UsageRecord,
        outbox::{Completed, Consumer, RequestKind},
    },
};

/// Counts requests, latency, spend and tokens.
pub struct MetricsSink {
    metrics: Arc<Metrics>,
    /// Bounds the provider and model labels: a provider that isn't
    /// configured, or a model its catalog or config doesn't list, is `other`.
    labels: Arc<ModelLabels>,
    /// Bounds the MCP `server` and `tool` labels on `tool_call` events.
    #[cfg(feature = "mcp")]
    tool_labels: Arc<ToolLabels>,
}

impl MetricsSink {
    #[must_use]
    pub fn new(metrics: Arc<Metrics>, labels: Arc<ModelLabels>) -> Self {
        Self {
            metrics,
            labels,
            #[cfg(feature = "mcp")]
            tool_labels: Arc::new(ToolLabels::default()),
        }
    }

    /// Bounds the `server` and `tool` labels emitted for `RequestKind::ToolCall`
    /// events to the declared MCP servers.
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn with_tool_labels(mut self, tool_labels: Arc<ToolLabels>) -> Self {
        self.tool_labels = tool_labels;
        self
    }

    fn count(&self, record: &UsageRecord) {
        // The model the provider reported, or else the one requested.
        let raw = record.response_model.as_deref().or(record.model.as_deref());
        let provider = self.labels.provider(record.provider.as_deref());
        let identity = &record.identity;
        let series = Series {
            provider,
            team: &identity.team,
            developer: &identity.developer,
            model: self.labels.model(provider, raw),
        };
        self.metrics
            .request(record.status.map(|status| status.as_u16()), series);
        self.metrics.request_took(record.latency);
        if let Some(settlement) = budget_spend(record) {
            let micros = u64::try_from(settlement.amount.get()).unwrap_or(0);
            self.metrics.spend(series, micros, settlement.tokens);
            if settlement.notes.unpriced {
                self.metrics.unpriced(provider);
            }
        }
    }

    #[cfg(feature = "mcp")]
    fn count_tool_call(&self, record: &UsageRecord) {
        let server = self.tool_labels.server(record.provider.as_deref());
        // Any call refused before forwarding (`upstream_status` absent) emits
        // `tool="other"` so client-supplied names on refused calls cannot fill
        // `MAX_SERIES`. Forwarded calls keep their tool name only when named by
        // a concrete tool grant; wildcard-granted calls also emit
        // `tool="other"` because wildcards do not bound tool cardinality.
        let tool = if record.upstream_status.is_none() {
            super::OTHER
        } else {
            self.tool_labels
                .tool_for_identity(server, record.model.as_deref(), &record.identity)
        };
        let identity = &record.identity;
        let series = ToolSeries {
            server,
            tool,
            team: &identity.team,
            developer: &identity.developer,
        };
        self.metrics
            .tool_call(record.status.map(|status| status.as_u16()), series);
        self.metrics.request_took(record.latency);
    }
}

/// A panic here is caught by the outbox, which still hands the event to
/// the ledger.
impl Consumer for MetricsSink {
    fn name(&self) -> &'static str {
        "metrics"
    }

    fn consume(&self, event: &Completed) {
        match event.kind() {
            RequestKind::ModelCall => self.count(event.record()),
            #[cfg(feature = "mcp")]
            RequestKind::ToolCall => self.count_tool_call(event.record()),
        }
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
            BodyEnd, UsageSink,
            outbox::{Forward, Outbox},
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
            alias: None,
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
            decisions: Vec::new(),
        }
    }

    /// The metrics consumer, then a recorder standing in for the ledger,
    /// behind one outbox as `main` wires them.
    fn sink() -> (Outbox, Arc<Recorder>, Arc<Metrics>) {
        let inner = Arc::new(Recorder::default());
        let metrics = Arc::new(Metrics::new(false));
        let labels = ModelLabels::new([
            ("anthropic", vec!["claude-sonnet-5-5"]),
            ("ollama", vec!["llama3.1:latest"]),
        ]);
        let metrics_sink = MetricsSink::new(Arc::clone(&metrics), Arc::new(labels));
        let outbox = Outbox::new(vec![
            Arc::new(metrics_sink),
            Arc::new(Forward(inner.clone())),
        ]);
        (outbox, inner, metrics)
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
            "garmr_requests_total{{model=\"claude-sonnet-5-5\",provider=\"anthropic\",status=\"200\",team=\"{team}\"}} 1\n"
        )), "{text}");
        assert!(text.contains(&format!(
            "garmr_spend_usd_micros_total{{model=\"claude-sonnet-5-5\",provider=\"anthropic\",team=\"{team}\"}} {spent}\n"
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

    #[test]
    fn each_provider_s_models_are_labelled_by_its_own_list() {
        // Arrange
        let (sink, _, metrics) = sink();
        let ollama = |model: &str| UsageRecord {
            provider: Some("ollama".into()),
            ..record(model, false)
        };
        let team = &alice().team;

        // Act
        sink.record(ollama("llama3.1:latest"));
        sink.record(ollama("claude-sonnet-5-5"));
        sink.record(UsageRecord {
            provider: Some("vllm".into()),
            ..record("llama3.1:latest", false)
        });
        sink.record(UsageRecord {
            provider: None,
            ..record("gpt-6-astra", false)
        });

        // Assert
        let text = scrape(&metrics);
        for line in [
            format!(
                "garmr_requests_total{{model=\"llama3.1:latest\",provider=\"ollama\",status=\"200\",team=\"{team}\"}} 1\n"
            ),
            format!(
                "garmr_requests_total{{model=\"other\",provider=\"ollama\",status=\"200\",team=\"{team}\"}} 1\n"
            ),
            format!(
                "garmr_requests_total{{model=\"other\",provider=\"other\",status=\"200\",team=\"{team}\"}} 1\n"
            ),
            format!(
                "garmr_requests_total{{model=\"other\",provider=\"none\",status=\"200\",team=\"{team}\"}} 1\n"
            ),
        ] {
            assert!(text.contains(&line), "{line}in\n{text}");
        }
        assert!(!text.contains("vllm") && !text.contains("gpt-6"));
    }

    #[cfg(feature = "mcp")]
    fn alice_grant_cache(
        targets: impl IntoIterator<Item = crate::mcp::grants::McpTarget>,
    ) -> Arc<crate::control::ControlCache> {
        use crate::{
            control::{ControlCache, ControlSnapshot, GrantPrincipal, McpGrants},
            mcp::grants::Target,
        };
        let caller = alice();
        let mut grants = McpGrants::new();
        for target in targets {
            grants.push(
                GrantPrincipal::Org {
                    org_id: caller.org_id,
                },
                None,
                Target::Mcp(target),
            );
        }
        Arc::new(ControlCache::new(
            ControlSnapshot::default().with_mcp_grants(grants),
        ))
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn a_tool_call_event_is_counted_with_server_and_tool_labels_not_as_a_model_call() {
        // Arrange
        use crate::mcp::grants::McpTarget;
        let metrics = Arc::new(Metrics::new(false));
        let cache = alice_grant_cache([McpTarget::tool("search", "web")]);
        let sink = MetricsSink::new(Arc::clone(&metrics), Arc::new(ModelLabels::default()))
            .with_tool_labels(Arc::new(ToolLabels::new(["search"]).with_cache(cache)));
        let mut tool_record = record("web", false);
        tool_record.provider = Some("search".into());
        tool_record.model = Some("web".into());
        tool_record.response_model = None;
        let event = Completed::tool_call(tool_record);
        let team = &alice().team;

        // Act
        sink.consume(&event);

        // Assert
        let text = scrape(&metrics);
        assert!(
            text.contains(&format!(
                "garmr_tool_calls_total{{server=\"search\",status=\"200\",team=\"{team}\",tool=\"web\"}} 1\n"
            )),
            "{text}"
        );
        assert!(
            !text.contains("garmr_requests_total{"),
            "tool calls must not be counted under model requests:\n{text}"
        );
        assert!(text.contains("garmr_request_duration_seconds_count 1\n"));
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn a_tool_call_with_an_unknown_server_or_url_tool_name_is_counted_as_other() {
        // Arrange
        use crate::mcp::grants::McpTarget;
        let metrics = Arc::new(Metrics::new(false));
        let cache = alice_grant_cache([McpTarget::tool("search", "web")]);
        let sink = MetricsSink::new(Arc::clone(&metrics), Arc::new(ModelLabels::default()))
            .with_tool_labels(Arc::new(ToolLabels::new(["search"]).with_cache(cache)));
        let team = &alice().team;
        let make = |server: Option<&str>, tool: Option<&str>| {
            let mut rec = record("unused", false);
            rec.provider = server.map(str::to_owned);
            rec.model = tool.map(str::to_owned);
            rec.response_model = None;
            Completed::tool_call(rec)
        };

        // Act
        sink.consume(&make(Some("unknown-server"), Some("web")));
        sink.consume(&make(Some("search"), Some("https://secret.internal/path")));
        sink.consume(&make(Some("search"), Some(r#"{"arg":"secret"}"#)));
        sink.consume(&make(None, Some("web")));

        // Assert
        let text = scrape(&metrics);
        for line in [
            format!(
                "garmr_tool_calls_total{{server=\"other\",status=\"200\",team=\"{team}\",tool=\"other\"}} 1\n"
            ),
            format!(
                "garmr_tool_calls_total{{server=\"search\",status=\"200\",team=\"{team}\",tool=\"other\"}} 2\n"
            ),
            format!(
                "garmr_tool_calls_total{{server=\"none\",status=\"200\",team=\"{team}\",tool=\"other\"}} 1\n"
            ),
        ] {
            assert!(text.contains(&line), "missing {line:?} in\n{text}");
        }
        assert!(!text.contains("unknown-server"), "{text}");
        assert!(!text.contains("secret"), "{text}");
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn a_refused_tool_call_before_forwarding_emits_tool_other() {
        // Arrange: Alice even holds a concrete grant for `web`, but the call
        // was refused before forwarding (`upstream_status` is `None`).
        use crate::mcp::grants::McpTarget;
        let metrics = Arc::new(Metrics::new(false));
        let cache = alice_grant_cache([McpTarget::tool("search", "web")]);
        let sink = MetricsSink::new(Arc::clone(&metrics), Arc::new(ModelLabels::default()))
            .with_tool_labels(Arc::new(ToolLabels::new(["search"]).with_cache(cache)));
        let mut refused = record("web", false);
        refused.provider = Some("search".into());
        refused.model = Some("web".into());
        refused.response_model = None;
        refused.status = Some(StatusCode::FORBIDDEN);
        refused.upstream_status = None;
        let team = &alice().team;

        // Act
        sink.consume(&Completed::tool_call(refused));

        // Assert
        let text = scrape(&metrics);
        assert!(
            text.contains(&format!(
                "garmr_tool_calls_total{{server=\"search\",status=\"403\",team=\"{team}\",tool=\"other\"}} 1\n"
            )),
            "{text}"
        );
        assert!(!text.contains("tool=\"web\""), "{text}");
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn wildcard_granted_and_ungranted_forwarded_tool_calls_emit_tool_other() {
        // Arrange: `search` has concrete `web` + wildcard `tool:*`; `files` has `server:*`.
        use crate::mcp::grants::{McpTarget, TargetKind};
        let metrics = Arc::new(Metrics::new(false));
        let cache = alice_grant_cache([
            McpTarget::tool("search", "web"),
            McpTarget::kind_all("search", TargetKind::Tool),
            McpTarget::server_all("files"),
        ]);
        let sink = MetricsSink::new(Arc::clone(&metrics), Arc::new(ModelLabels::default()))
            .with_tool_labels(Arc::new(
                ToolLabels::new(["search", "files"]).with_cache(cache),
            ));
        let team = &alice().team;
        let forwarded = |server: &str, tool: &str| {
            let mut rec = record(tool, false);
            rec.provider = Some(server.into());
            rec.model = Some(tool.into());
            rec.response_model = None;
            rec.status = Some(StatusCode::OK);
            rec.upstream_status = Some(StatusCode::OK);
            Completed::tool_call(rec)
        };

        // Act
        sink.consume(&forwarded("search", "web"));
        sink.consume(&forwarded("search", "wildcard_only"));
        sink.consume(&forwarded("files", "read"));

        // Assert
        let text = scrape(&metrics);
        for line in [
            format!(
                "garmr_tool_calls_total{{server=\"search\",status=\"200\",team=\"{team}\",tool=\"web\"}} 1\n"
            ),
            format!(
                "garmr_tool_calls_total{{server=\"search\",status=\"200\",team=\"{team}\",tool=\"other\"}} 1\n"
            ),
            format!(
                "garmr_tool_calls_total{{server=\"files\",status=\"200\",team=\"{team}\",tool=\"other\"}} 1\n"
            ),
        ] {
            assert!(text.contains(&line), "missing {line:?} in\n{text}");
        }
        assert!(!text.contains("wildcard_only"), "{text}");
        assert!(!text.contains("tool=\"read\""), "{text}");
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn ten_thousand_and_one_distinct_refused_tool_names_leave_real_series_intact() {
        // Arrange
        use crate::mcp::grants::McpTarget;
        let metrics = Arc::new(Metrics::new(false));
        let cache = alice_grant_cache([McpTarget::tool("search", "web")]);
        let sink = MetricsSink::new(Arc::clone(&metrics), Arc::new(ModelLabels::default()))
            .with_tool_labels(Arc::new(ToolLabels::new(["search"]).with_cache(cache)));
        let team = &alice().team;

        // Act: flood with 10,001 distinct refused tool names, then a real call.
        for i in 0..10_001 {
            let mut refused = record("unused", false);
            refused.provider = Some("search".into());
            refused.model = Some(format!("refused_tool_{i}"));
            refused.response_model = None;
            refused.status = Some(StatusCode::FORBIDDEN);
            refused.upstream_status = None;
            sink.consume(&Completed::tool_call(refused));
        }
        let mut allowed = record("web", false);
        allowed.provider = Some("search".into());
        allowed.model = Some("web".into());
        allowed.response_model = None;
        allowed.status = Some(StatusCode::OK);
        allowed.upstream_status = Some(StatusCode::OK);
        sink.consume(&Completed::tool_call(allowed));

        // Assert
        let text = scrape(&metrics);
        assert!(
            text.contains(&format!(
                "garmr_tool_calls_total{{server=\"search\",status=\"403\",team=\"{team}\",tool=\"other\"}} 10001\n"
            )),
            "all refused calls must collapse into one tool=\"other\" series"
        );
        assert!(
            text.contains(&format!(
                "garmr_tool_calls_total{{server=\"search\",status=\"200\",team=\"{team}\",tool=\"web\"}} 1\n"
            )),
            "real tool series must remain intact after 10,001 refused names"
        );
        assert!(!text.contains("refused_tool_"));
    }
}
