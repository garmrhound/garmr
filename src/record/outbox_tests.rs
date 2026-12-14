use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::http::StatusCode;

use super::*;
use crate::record::test_support::{Recorder, alice};

fn record(request_id: &str) -> UsageRecord {
    UsageRecord {
        request_id: request_id.into(),
        identity: alice(),
        provider: Some("anthropic".into()),
        model: Some("claude-sonnet-5-5".into()),
        alias: None,
        response_model: None,
        status: Some(StatusCode::OK),
        upstream_status: None,
        stream: false,
        usage: None,
        outcome: None,
        body_end: None,
        usage_uncertain: false,
        latency: Duration::from_millis(1),
        admission: None,
        upstream_request_id: None,
        decisions: Vec::new(),
        #[cfg(feature = "mcp")]
        tool_call_outcome: None,
    }
}

/// Each delivery: which consumer, which request, what kind.
type Seen = Arc<Mutex<Vec<(&'static str, String, RequestKind)>>>;

/// Notes each event it gets, under its own name, in one shared list.
struct Noting {
    name: &'static str,
    seen: Seen,
}

impl Consumer for Noting {
    fn name(&self) -> &'static str {
        self.name
    }

    fn consume(&self, event: &Completed) {
        self.seen.lock().unwrap().push((
            self.name,
            event.record().request_id.clone(),
            event.kind(),
        ));
    }
}

struct Panics;

impl Consumer for Panics {
    fn name(&self) -> &'static str {
        "panics"
    }

    fn consume(&self, _event: &Completed) {
        panic!("a consumer bug");
    }
}

fn noting(names: &[&'static str]) -> (Vec<Arc<dyn Consumer>>, Seen) {
    let seen = Arc::default();
    let consumers = names
        .iter()
        .map(|&name| {
            Arc::new(Noting {
                name,
                seen: Arc::clone(&seen),
            }) as Arc<dyn Consumer>
        })
        .collect();
    (consumers, seen)
}

#[test]
fn every_consumer_gets_each_event_once_in_the_order_given() {
    // Arrange
    let (consumers, seen) = noting(&["metrics", "log", "money"]);
    let outbox = Outbox::new(consumers);

    // Act
    outbox.record(record("req_a"));
    outbox.record(record("req_b"));

    // Assert
    let seen = seen.lock().unwrap();
    let order: Vec<_> = seen
        .iter()
        .map(|(name, id, _)| format!("{name}:{id}"))
        .collect();
    assert_eq!(
        order,
        [
            "metrics:req_a",
            "log:req_a",
            "money:req_a",
            "metrics:req_b",
            "log:req_b",
            "money:req_b"
        ]
    );
}

#[test]
fn a_recorded_request_is_a_model_call() {
    // Arrange
    let (consumers, seen) = noting(&["only"]);

    // Act
    Outbox::new(consumers).record(record("req_a"));

    // Assert
    assert_eq!(seen.lock().unwrap()[0].2, RequestKind::ModelCall);
    assert_eq!(RequestKind::ModelCall.as_str(), "model_call");
}

#[test]
fn an_outbox_with_no_consumers_drops_the_event_quietly() {
    // Arrange, Act, Assert: nothing to deliver to, nothing panics.
    Outbox::new(Vec::new()).record(record("req_a"));
}

#[test]
fn forward_hands_the_record_to_a_usage_sink_unchanged() {
    // Arrange
    let sink = Arc::new(Recorder::default());
    let outbox = Outbox::new(vec![Arc::new(Forward(sink.clone()))]);
    let sent = record("req_a");

    // Act
    outbox.record(sent.clone());

    // Assert
    assert_eq!(*sink.0.lock().unwrap(), [sent]);
}

#[test]
fn the_gateway_outbox_counts_then_logs_then_settles() {
    // Arrange
    let (mut named, _) = noting(&["metrics", "ledger"]);
    let money = named.pop().unwrap();
    let metrics = named.pop().unwrap();

    // Act
    let with_metrics = Outbox::gateway(Some(metrics), Arc::clone(&money));
    let without = Outbox::gateway(None, money);

    // Assert
    assert_eq!(with_metrics.names(), ["metrics", "log", "ledger"]);
    assert_eq!(without.names(), ["log", "ledger"]);
}

/// The only test that reaches the outbox's panic line, so no other test's
/// thread races it for that callsite's interest.
#[test]
fn a_panicking_consumer_is_logged_by_name_and_the_later_ones_still_run() {
    // Arrange
    let (consumers, seen) = noting(&["money"]);
    let outbox = Outbox::new(vec![Arc::new(Panics), consumers[0].clone()]);
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = Arc::clone(&captured);
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || Captured(Arc::clone(&writer)))
        .finish();

    // Act
    tracing::subscriber::with_default(subscriber, || outbox.record(record("req_a")));

    // Assert
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1, "the money consumer still got the event");
    assert_eq!(seen[0].1, "req_a");
    let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(text.contains(r#""consumer":"panics""#), "{text}");
    assert!(text.contains(r#""request_id":"req_a""#), "{text}");
    assert!(text.contains(r#""kind":"model_call""#), "{text}");
}

#[cfg(feature = "mcp")]
#[test]
fn a_tool_call_event_is_delivered_with_kind_tool_call() {
    // Arrange
    let (consumers, seen) = noting(&["metrics", "log", "money"]);
    let outbox = Outbox::new(consumers);
    let event = Completed::tool_call(record("req_tool"));

    // Act
    outbox.deliver(&event);

    // Assert
    assert_eq!(event.kind(), RequestKind::ToolCall);
    assert_eq!(RequestKind::ToolCall.as_str(), "tool_call");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 3);
    assert_eq!(
        seen.iter()
            .map(|(name, id, kind)| (*name, id.as_str(), *kind))
            .collect::<Vec<_>>(),
        [
            ("metrics", "req_tool", RequestKind::ToolCall),
            ("log", "req_tool", RequestKind::ToolCall),
            ("money", "req_tool", RequestKind::ToolCall),
        ]
    );
}

#[cfg(feature = "mcp")]
#[test]
fn log_usage_sink_logs_a_tool_call_with_kind_tool_call() {
    // Arrange
    let outbox = Outbox::new(vec![Arc::new(LogUsageSink)]);
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = Arc::clone(&captured);
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || Captured(Arc::clone(&writer)))
        .finish();

    // Act
    tracing::subscriber::with_default(subscriber, || {
        outbox.deliver(&Completed::tool_call(record("req_tool")));
    });

    // Assert
    let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(text.contains(r#""request_id":"req_tool""#), "{text}");
    assert!(text.contains(r#""kind":"tool_call""#), "{text}");
}

#[cfg(feature = "mcp")]
#[test]
fn a_usage_recorder_tool_call_is_delivered_as_tool_call_and_logs_held_tool_calls() {
    // Arrange
    let (mut consumers, seen) = noting(&["money"]);
    let money = consumers.pop().unwrap();
    let outbox = Arc::new(Outbox::new(vec![Arc::new(LogUsageSink), money]));
    let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
    let writer = Arc::clone(&captured);
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(move || Captured(Arc::clone(&writer)))
        .finish();
    let ticket = crate::budget::Admission {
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
        during_outage: false,
        far_zone: false,
        view: crate::budget::BudgetView::default(),
        fallbacks: Vec::new(),
    };

    // Act: drop a UsageRecorder carrying a tool-call ticket + outcome.
    tracing::subscriber::with_default(subscriber, || {
        let recorder = crate::record::UsageRecorder::start(
            outbox,
            crate::request_id::RequestId::generate(),
            alice(),
        )
        .with_provider("search")
        .with_model(Some("web".into()))
        .with_admission(ticket)
        .with_tool_call_outcome(crate::record::ToolCallOutcome::Complete);
        drop(recorder);
    });

    // Assert
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(
        seen[0].2,
        RequestKind::ToolCall,
        "UsageRecorder tool_call must deliver as RequestKind::ToolCall"
    );
    let text = String::from_utf8(captured.lock().unwrap().clone()).unwrap();
    assert!(text.contains(r#""kind":"tool_call""#), "{text}");
    assert!(text.contains(r#""held_tool_calls":1"#), "{text}");
}

#[cfg(feature = "mcp")]
#[test]
fn a_usage_recorder_tool_call_counts_under_garmr_tool_calls_total_not_requests_total() {
    // Arrange
    let metrics = Arc::new(crate::metrics::Metrics::new(false));
    let metrics_sink = Arc::new(
        crate::metrics::MetricsSink::new(
            Arc::clone(&metrics),
            Arc::new(crate::metrics::ModelLabels::default()),
        )
        .with_tool_labels(Arc::new(crate::metrics::ToolLabels::new(["search"]))),
    );
    let (mut consumers, _) = noting(&["money"]);
    let money = consumers.pop().unwrap();
    let outbox = Arc::new(Outbox::gateway(Some(metrics_sink), money));
    let ticket = crate::budget::Admission {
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
        during_outage: false,
        far_zone: false,
        view: crate::budget::BudgetView::default(),
        fallbacks: Vec::new(),
    };

    // Act
    let recorder = crate::record::UsageRecorder::start(
        outbox,
        crate::request_id::RequestId::generate(),
        alice(),
    )
    .with_provider("search")
    .with_model(Some("web".into()))
    .with_admission(ticket)
    .with_tool_call_outcome(crate::record::ToolCallOutcome::Complete);
    drop(recorder);

    // Assert
    let rendered = crate::metrics::render(&metrics, &crate::metrics::Gauges::default());
    assert!(
        rendered.contains(r#"garmr_tool_calls_total{server="search","#),
        "{rendered}"
    );
    assert!(
        !rendered.contains("garmr_requests_total{"),
        "tool calls must not increment garmr_requests_total:\n{rendered}"
    );
}

/// Collects what a tracing subscriber writes.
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
