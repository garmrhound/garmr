//! The "request completed" event and the outbox that delivers it.
//!
//! Every finished request produces exactly one [`Completed`] event: the
//! [`UsageRecorder`](super::UsageRecorder) guard hands its one
//! [`UsageRecord`] to the gateway's sink, which is an [`Outbox`] in `main`,
//! and the outbox wraps it with the request's [`RequestKind`] and delivers
//! it to each [`Consumer`] in a fixed order: metrics (when configured), the
//! usage log line, then the money consumer (the ledger in durable mode, the
//! memory counters in ephemeral mode; model calls only — MCP `tool_call`
//! events never reach the money consumer).
//!
//! Delivery is synchronous, in the thread that finished the request (a
//! `Drop` or a stream poll), so a consumer must never block or panic, as
//! [`UsageSink`] already requires. The outbox is bounded because every
//! consumer is: metrics and the log line are fixed-size work done in place,
//! and the ledger hands its write to the writer task through its bounded
//! queue (`try_send`, with the backlog's back-pressure at 75%), never
//! waiting. The log line is written by the process's log writer, so it
//! waits only if that writer does (a stalled stdout pipe would stall it, as
//! it did before the outbox). A consumer that panics is logged by name and the rest still
//! run, so a metrics bug never loses a settlement. No queue of the outbox's
//! own sits in front of them: it would add a hop to every request and
//! protect no consumer that waits.
//!
//! Money consumers apply an event at most once per request: the recorder
//! writes one record per request and the outbox delivers each event once
//! per consumer. The ledger's settle write is also keyed by the request, so
//! its own replay after an outage settles it once; the memory counters have
//! no replay.
//!
//! The event never holds prompt content, keys or URLs; it is the usage
//! record plus its kind.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

use super::{LogUsageSink, UsageRecord, UsageSink};

/// What kind of request finished. Consumers that handle each kind
/// differently match on it, so a new kind (milestone 17's `tool_call`)
/// arrives as a new variant, not a new event type (ADR 0009, section 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum RequestKind {
    /// A call to a model: `/v1/messages` or `/v1/chat/completions`.
    ModelCall,
    /// A call to a declared MCP server (milestone 17, ADR 0009).
    #[cfg(feature = "mcp")]
    ToolCall,
}

impl RequestKind {
    /// The kind as logs show it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ModelCall => "model_call",
            #[cfg(feature = "mcp")]
            Self::ToolCall => "tool_call",
        }
    }
}

/// One finished request: what it used, and what kind of request it was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completed {
    kind: RequestKind,
    record: UsageRecord,
}

impl Completed {
    /// A finished model call. Every [`UsageRecorder`](super::UsageRecorder)
    /// today records one.
    #[must_use]
    pub fn model_call(record: UsageRecord) -> Self {
        Self {
            kind: RequestKind::ModelCall,
            record,
        }
    }

    /// A finished MCP server request (milestone 17, ADR 0009).
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn tool_call(record: UsageRecord) -> Self {
        Self {
            kind: RequestKind::ToolCall,
            record,
        }
    }

    #[must_use]
    pub fn kind(&self) -> RequestKind {
        self.kind
    }

    #[must_use]
    pub fn record(&self) -> &UsageRecord {
        &self.record
    }
}

/// Receives every [`Completed`] event. Called from `Drop` and stream polls,
/// so it must never block or panic.
pub trait Consumer: Send + Sync {
    /// Names the consumer in the log line if it panics.
    fn name(&self) -> &'static str;

    fn consume(&self, event: &Completed);
}

struct Entry {
    consumer: Arc<dyn Consumer>,
    model_calls_only: bool,
}

/// Delivers each request's [`Completed`] event to its consumers, in order.
pub struct Outbox {
    consumers: Vec<Entry>,
}

impl Outbox {
    /// An outbox delivering to `consumers` in the order given.
    #[must_use]
    pub fn new(consumers: Vec<Arc<dyn Consumer>>) -> Self {
        Self {
            consumers: consumers
                .into_iter()
                .map(|consumer| Entry {
                    consumer,
                    model_calls_only: false,
                })
                .collect(),
        }
    }

    /// The gateway's outbox, as `main` builds it in both modes: `metrics`
    /// when the metrics listener is configured, then the usage log line,
    /// then `money` (the ledger, or the memory counters), the order the
    /// sinks ran in before the outbox.
    ///
    /// `money` receives [`RequestKind::ModelCall`] events only: MCP
    /// `tool_call` events carry no price or cost (ADR 0009) and are delivered
    /// only to the non-money consumers.
    #[must_use]
    pub fn gateway(metrics: Option<Arc<dyn Consumer>>, money: Arc<dyn Consumer>) -> Self {
        let mut consumers = Vec::with_capacity(3);
        if let Some(metrics) = metrics {
            consumers.push(Entry {
                consumer: metrics,
                model_calls_only: false,
            });
        }
        consumers.push(Entry {
            consumer: Arc::new(LogUsageSink),
            model_calls_only: false,
        });
        consumers.push(Entry {
            consumer: money,
            model_calls_only: true,
        });
        Self { consumers }
    }

    /// The same outbox with `consumer` delivered to last: durable mode's
    /// decision store, after the money consumer, so a request's settlement
    /// is always queued before its decisions.
    #[must_use]
    pub fn then(mut self, consumer: Arc<dyn Consumer>) -> Self {
        self.consumers.push(Entry {
            consumer,
            model_calls_only: false,
        });
        self
    }

    /// The consumers' names, in delivery order.
    #[must_use]
    pub fn names(&self) -> Vec<&'static str> {
        self.consumers
            .iter()
            .map(|entry| entry.consumer.name())
            .collect()
    }

    /// Delivers `event` to every eligible consumer (skipping model-call-only
    /// consumers for non-model events). One that panics is logged and
    /// skipped; the later ones still get the event.
    pub fn deliver(&self, event: &Completed) {
        for entry in &self.consumers {
            if entry.model_calls_only && event.kind() != RequestKind::ModelCall {
                continue;
            }
            if catch_unwind(AssertUnwindSafe(|| entry.consumer.consume(event))).is_err() {
                tracing::error!(
                    consumer = entry.consumer.name(),
                    request_id = event.record.request_id.as_str(),
                    kind = event.kind.as_str(),
                    "a completed-event consumer panicked; the others still got the event"
                );
            }
        }
    }
}

impl UsageSink for Outbox {
    fn record(&self, record: UsageRecord) {
        self.deliver(&Completed::model_call(record));
    }
}

/// Hands each event's record to a [`UsageSink`], for sinks that predate the
/// outbox (tests' recorders among them).
pub struct Forward(pub Arc<dyn UsageSink>);

impl Consumer for Forward {
    fn name(&self) -> &'static str {
        "forward"
    }

    fn consume(&self, event: &Completed) {
        self.0.record(event.record.clone());
    }
}

#[cfg(test)]
#[path = "outbox_tests.rs"]
mod tests;
