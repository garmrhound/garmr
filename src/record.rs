//! The usage record: one per authenticated `/v1/messages` or
//! `/v1/chat/completions` request, written exactly once whatever happens to
//! the request.
//!
//! [`UsageRecorder`] is a guard owned by the request handler:
//! - on an error response, [`UsageRecorder::fail`] writes the record;
//! - on success it moves into the metered response body, which writes the
//!   record when the body ends or is dropped;
//! - if the client leaves before any response (the handler future is
//!   dropped, or a panic unwinds it), the guard's `Drop` writes it.
//!
//! A client that disconnects while still uploading its body never reaches
//! the handler, so it gets no record; nothing was sent upstream either.
//!
//! The record never holds prompt content or keys: only identity labels, the
//! requested model name, statuses, counts and timing.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{http::StatusCode, response::Response};

use crate::{
    budget::{
        Admission,
        headers::{Cost, cost_headers},
        settle::budget_spend,
    },
    error::{ErrorShape, GatewayError, ReasonCode},
    identity::Identity,
    request_id::RequestId,
    usage::{StreamOutcome, Usage},
};

pub mod outbox;

use outbox::{Completed, Consumer, RequestKind};

/// One phase's decision as the record carries it (5a slice 5): owned, so
/// it outlives the request for `GET /admin/v1/requests/{id}`. Never request
/// or response text: the phase and outcome are fixed names, the provider
/// and alias are the operator's configured names, the reason a
/// [`ReasonCode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecisionRow {
    /// The phase's name (`proxy::context::Phase::as_str`).
    pub phase: &'static str,
    /// What it decided (`proxy::context::Outcome::as_str`).
    pub outcome: &'static str,
    /// The provider's slug, once the request had one.
    pub provider: Option<String>,
    /// Why the request ended here, or why a send failed.
    pub reason: Option<ReasonCode>,
    /// The provider's status, once it answered.
    pub status: Option<u16>,
    /// The `[aliases]` name the request used, on the route's row.
    pub alias: Option<String>,
    /// When the phase decided.
    pub at: time::UtcDateTime,
}

/// How a response body ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyEnd {
    /// Upstream sent the whole body.
    Complete,
    /// Upstream failed mid-body (reset, idle timeout).
    UpstreamFailed,
    /// The body was dropped first: client disconnect or server shutdown.
    ClientGone,
}

impl BodyEnd {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::UpstreamFailed => "upstream_failed",
            Self::ClientGone => "client_gone",
        }
    }
}

/// What metering saw of one response body; becomes part of the usage record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyReport {
    /// Status sent to the client; `None` if no response was sent.
    pub client_status: Option<StatusCode>,
    pub upstream_status: Option<StatusCode>,
    /// The response was an SSE stream.
    pub stream: bool,
    pub usage: Option<Usage>,
    /// The model Anthropic reports, as a [`crate::model_name::label`].
    pub response_model: Option<String>,
    pub outcome: Option<StreamOutcome>,
    pub body_end: BodyEnd,
    /// Usage may be too low (unreadable, compressed or oversized response).
    pub usage_uncertain: bool,
}

impl BodyReport {
    /// The client left before any response existed.
    pub(crate) fn client_gone_before_response() -> Self {
        Self {
            client_status: None,
            upstream_status: None,
            stream: false,
            usage: None,
            response_model: None,
            outcome: None,
            body_end: BodyEnd::ClientGone,
            usage_uncertain: false,
        }
    }
}

/// How a forwarded MCP `tools/call` answered, for settlement (ADR 0009
/// section 4).
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolCallOutcome {
    /// `resultType: "complete"` (with `isError: false` or omitted): 1 call + price.
    Complete,
    /// `resultType: "complete"` with `isError: true` (the tool ran and failed): 1 call + price.
    IsError,
    /// `resultType: "input_required"`: 0 calls, $0, flagged `input_required`.
    InputRequired,
    /// A JSON-RPC protocol error from the upstream server: 0 calls, $0, flagged `upstream_error`.
    ProtocolError,
    /// No answer, a cut connection, or an unreadable answer after sending: 1 call + price,
    /// flagged `usage_uncertain`.
    LostAnswer,
}

/// What one authenticated request used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRecord {
    pub request_id: String,
    pub identity: Arc<Identity>,
    /// The slug of the provider the request was routed to; `None` if it
    /// never got that far (an unreadable body, an unrouted model).
    pub provider: Option<String>,
    /// Model named in the request body (client-supplied, at most 128 bytes),
    /// or, when that name was an `[aliases]` entry, the target's model.
    pub model: Option<String>,
    /// The `[aliases]` name the request sent, as the operator configured
    /// it; `None` when the name sent was no alias.
    pub alias: Option<String>,
    /// Model Anthropic reports in its response; the one that is priced.
    pub response_model: Option<String>,
    /// Status sent to the client; `None` if it left before any response.
    pub status: Option<StatusCode>,
    /// Status Anthropic returned; `None` if it never answered.
    pub upstream_status: Option<StatusCode>,
    /// The response was an SSE stream.
    pub stream: bool,
    pub usage: Option<Usage>,
    /// What the usage parser saw; `None` when there was no upstream body.
    pub outcome: Option<StreamOutcome>,
    /// How the response body ended; `None` when there was no upstream body.
    pub body_end: Option<BodyEnd>,
    /// Usage may be too low: tokens may have been spent that we did not see.
    pub usage_uncertain: bool,
    /// From the start of the handler until the record was written.
    pub latency: Duration,
    /// The request's budget ticket; `None` if it was refused or never got
    /// as far as admission, so nothing is to be settled.
    pub admission: Option<Admission>,
    /// Anthropic's `request-id` for the request, to quote to its support;
    /// `invalid` if the header was malformed, `None` if Anthropic never
    /// answered.
    pub upstream_request_id: Option<String>,
    /// Each phase's decision, in the order the phases ran.
    pub decisions: Vec<DecisionRow>,
    /// How a counted MCP `tools/call` answered; `None` for model calls or
    /// uncounted MCP methods.
    #[cfg(feature = "mcp")]
    pub tool_call_outcome: Option<ToolCallOutcome>,
}

impl UsageRecord {
    /// What kind of request this record describes: [`RequestKind::ToolCall`]
    /// when it carries a tool-call ticket or outcome, otherwise
    /// [`RequestKind::ModelCall`].
    #[must_use]
    pub fn request_kind(&self) -> RequestKind {
        #[cfg(feature = "mcp")]
        if self.tool_call_outcome.is_some()
            || self
                .admission
                .as_ref()
                .is_some_and(|admission| admission.tool_call.is_some())
        {
            return RequestKind::ToolCall;
        }
        RequestKind::ModelCall
    }
}

/// Where usage records go: a log line today, budget accounting in M2.
/// Called from `Drop` and stream polls, so it must never block or panic.
pub trait UsageSink: Send + Sync {
    fn record(&self, record: UsageRecord);
}

/// Writes each record as a structured log event with target `usage`.
/// `main` keeps that target enabled whatever `RUST_LOG` says.
pub struct LogUsageSink;

#[cfg(feature = "mcp")]
macro_rules! log_usage_record {
    ($level:ident, $kind:expr, $record:expr) => {{
        let record = $record;
        let kind: RequestKind = $kind;
        let usage = record.usage.unwrap_or($crate::usage::Usage::ANTHROPIC_ZERO);
        // The Anthropic-only fields are 0 or absent for other formats.
        let anthropic = usage
            .anthropic()
            .copied()
            .unwrap_or($crate::usage::AnthropicUsage::ZERO);
        tracing::$level!(
            target: "usage",
            request_id = record.request_id.as_str(),
            kind = kind.as_str(),
            org = record.identity.org.as_str(),
            team = record.identity.team.as_str(),
            member = record.identity.developer.as_str(),
            key_id = %record.identity.key_id,
            key_label = record.identity.key_label.as_str(),
            provider = record.provider.as_deref(),
            model = record.model.as_deref(),
            alias = record.alias.as_deref(),
            response_model = record.response_model.as_deref(),
            status = record.status.map(|status| status.as_u16()),
            upstream_status = record.upstream_status.map(|status| status.as_u16()),
            stream = record.stream,
            outcome = record.outcome.map(StreamOutcome::as_str),
            body_end = record.body_end.map(BodyEnd::as_str),
            usage_known = record.usage.is_some(),
            usage_uncertain = record.usage_uncertain,
            input_tokens = usage.input_tokens,
            output_tokens = usage.output_tokens,
            cache_creation_input_tokens = usage.cache_write_tokens,
            cache_read_input_tokens = usage.cache_read_tokens,
            cache_creation_5m_input_tokens = anthropic.cache_creation_5m_input_tokens,
            cache_creation_1h_input_tokens = anthropic.cache_creation_1h_input_tokens,
            web_search_requests = anthropic.web_search_requests,
            web_fetch_requests = anthropic.web_fetch_requests,
            service_tier = anthropic.service_tier.map($crate::usage::ServiceTier::as_str),
            inference_geo = anthropic.inference_geo.map($crate::usage::InferenceGeo::as_str),
            speed = anthropic.speed.map($crate::usage::Speed::as_str),
            latency_ms = u64::try_from(record.latency.as_millis()).unwrap_or(u64::MAX),
            upstream_request_id = record.upstream_request_id.as_deref(),
            enforcement = record.admission.as_ref().map(|admission| admission.enforcement.as_str()),
            estimated_cost_micros = record.admission.as_ref().map(|admission| admission.estimated_cost.get()),
            held_micros = record.admission.as_ref().map(|admission| admission.held.get()),
            held_tool_calls = record.admission.as_ref().map(|admission| admission.held_tool_calls),
            "usage"
        )
    }};
}

#[cfg(not(feature = "mcp"))]
macro_rules! log_usage_record {
    ($level:ident, $kind:expr, $record:expr) => {{
        let record = $record;
        let kind: RequestKind = $kind;
        let usage = record.usage.unwrap_or($crate::usage::Usage::ANTHROPIC_ZERO);
        // The Anthropic-only fields are 0 or absent for other formats.
        let anthropic = usage
            .anthropic()
            .copied()
            .unwrap_or($crate::usage::AnthropicUsage::ZERO);
        tracing::$level!(
            target: "usage",
            request_id = record.request_id.as_str(),
            kind = kind.as_str(),
            org = record.identity.org.as_str(),
            team = record.identity.team.as_str(),
            member = record.identity.developer.as_str(),
            key_id = %record.identity.key_id,
            key_label = record.identity.key_label.as_str(),
            provider = record.provider.as_deref(),
            model = record.model.as_deref(),
            alias = record.alias.as_deref(),
            response_model = record.response_model.as_deref(),
            status = record.status.map(|status| status.as_u16()),
            upstream_status = record.upstream_status.map(|status| status.as_u16()),
            stream = record.stream,
            outcome = record.outcome.map(StreamOutcome::as_str),
            body_end = record.body_end.map(BodyEnd::as_str),
            usage_known = record.usage.is_some(),
            usage_uncertain = record.usage_uncertain,
            input_tokens = usage.input_tokens,
            output_tokens = usage.output_tokens,
            cache_creation_input_tokens = usage.cache_write_tokens,
            cache_read_input_tokens = usage.cache_read_tokens,
            cache_creation_5m_input_tokens = anthropic.cache_creation_5m_input_tokens,
            cache_creation_1h_input_tokens = anthropic.cache_creation_1h_input_tokens,
            web_search_requests = anthropic.web_search_requests,
            web_fetch_requests = anthropic.web_fetch_requests,
            service_tier = anthropic.service_tier.map($crate::usage::ServiceTier::as_str),
            inference_geo = anthropic.inference_geo.map($crate::usage::InferenceGeo::as_str),
            speed = anthropic.speed.map($crate::usage::Speed::as_str),
            latency_ms = u64::try_from(record.latency.as_millis()).unwrap_or(u64::MAX),
            upstream_request_id = record.upstream_request_id.as_deref(),
            enforcement = record.admission.as_ref().map(|admission| admission.enforcement.as_str()),
            estimated_cost_micros = record.admission.as_ref().map(|admission| admission.estimated_cost.get()),
            held_micros = record.admission.as_ref().map(|admission| admission.held.get()),
            "usage"
        )
    }};
}

impl LogUsageSink {
    fn log(kind: RequestKind, record: &UsageRecord) {
        if record.usage_uncertain {
            log_usage_record!(warn, kind, record);
        } else {
            log_usage_record!(info, kind, record);
        }
    }
}

impl UsageSink for LogUsageSink {
    fn record(&self, record: UsageRecord) {
        Self::log(record.request_kind(), &record);
    }
}

/// The completed event's log consumer: the same `usage` line, with the
/// event's kind.
impl Consumer for LogUsageSink {
    fn name(&self) -> &'static str {
        "log"
    }

    fn consume(&self, event: &Completed) {
        Self::log(event.kind(), event.record());
    }
}

/// Guard that writes exactly one [`UsageRecord`]; see the module docs.
pub struct UsageRecorder {
    draft: Option<Draft>,
}

#[derive(Clone)]
struct Draft {
    sink: Arc<dyn UsageSink>,
    request_id: RequestId,
    identity: Arc<Identity>,
    provider: Option<String>,
    model: Option<String>,
    alias: Option<String>,
    /// How [`UsageRecorder::fail`] renders its error.
    shape: ErrorShape,
    start: Instant,
    /// The request has been handed to Anthropic, so tokens may be spent.
    sent_upstream: bool,
    admission: Option<Admission>,
    upstream_request_id: Option<String>,
    decisions: Vec<DecisionRow>,
    #[cfg(feature = "mcp")]
    tool_call_outcome: Option<ToolCallOutcome>,
}

impl UsageRecorder {
    #[must_use]
    pub fn start(sink: Arc<dyn UsageSink>, request_id: RequestId, identity: Arc<Identity>) -> Self {
        Self {
            draft: Some(Draft {
                sink,
                request_id,
                identity,
                provider: None,
                model: None,
                alias: None,
                shape: ErrorShape::Anthropic,
                start: Instant::now(),
                sent_upstream: false,
                admission: None,
                upstream_request_id: None,
                decisions: Vec::new(),
                #[cfg(feature = "mcp")]
                tool_call_outcome: None,
            }),
        }
    }

    /// Records how a forwarded MCP `tools/call` answered (ADR 0009 section 4).
    #[cfg(feature = "mcp")]
    #[must_use]
    pub fn with_tool_call_outcome(mut self, outcome: ToolCallOutcome) -> Self {
        if let Some(draft) = self.draft.as_mut() {
            draft.tool_call_outcome = Some(outcome);
        }
        self
    }

    /// Adds one phase's decision to the record, after the ones before it.
    pub fn decided(&mut self, row: DecisionRow) {
        if let Some(draft) = self.draft.as_mut() {
            draft.decisions.push(row);
        }
    }

    /// Errors from [`Self::fail`] in `shape` (Anthropic's by default).
    #[must_use]
    pub fn with_error_shape(mut self, shape: ErrorShape) -> Self {
        if let Some(draft) = self.draft.as_mut() {
            draft.shape = shape;
        }
        self
    }

    /// The provider the request was routed to.
    #[must_use]
    pub fn with_provider(mut self, slug: &str) -> Self {
        if let Some(draft) = self.draft.as_mut() {
            draft.provider = Some(slug.to_owned());
        }
        self
    }

    #[must_use]
    pub fn with_model(mut self, model: Option<String>) -> Self {
        if let Some(draft) = self.draft.as_mut() {
            draft.model = model;
        }
        self
    }

    /// The `[aliases]` name the request sent.
    #[must_use]
    pub fn with_alias(mut self, alias: &str) -> Self {
        if let Some(draft) = self.draft.as_mut() {
            draft.alias = Some(alias.to_owned());
        }
        self
    }

    /// The request's budget ticket, which the record carries to settlement.
    #[must_use]
    pub fn with_admission(mut self, admission: Admission) -> Self {
        if let Some(draft) = self.draft.as_mut() {
            debug_assert!(draft.admission.is_none(), "a request is admitted once");
            draft.admission = Some(admission);
        }
        self
    }

    /// Whether the ticket can settle the request if alias target `index`
    /// answers it ([`Self::fall_back`] would succeed).
    #[must_use]
    pub fn can_fall_back(&self, index: usize) -> bool {
        self.draft
            .as_ref()
            .and_then(|draft| draft.admission.as_ref())
            .is_some_and(|admission| admission.fallbacks.len() > index)
    }

    /// The request goes to an alias's later target instead, the target
    /// before it having failed before the first byte (5a slice 5, part
    /// 3c): the record names `provider` and `model` from here on, and the
    /// ticket settles by that target's book ([`Admission::fall_back`],
    /// `index` 0 being the target after the first). Returns false, and
    /// changes nothing, when there is no ticket or it can't price that
    /// target: the request must then not be sent there.
    pub fn fall_back(&mut self, index: usize, provider: &str, model: Option<String>) -> bool {
        let Some(draft) = self.draft.as_mut() else {
            return false;
        };
        let Some(ticket) = draft
            .admission
            .as_ref()
            .and_then(|admission| admission.fall_back(index))
        else {
            return false;
        };
        draft.admission = Some(ticket);
        draft.provider = Some(provider.to_owned());
        draft.model = model;
        draft.upstream_request_id = None;
        // Every attempt that falls back was either never delivered or
        // answered with an error status (which settles at $0): until the
        // next is sent, nothing may have been generated, so a client who
        // leaves now owes nothing.
        draft.sent_upstream = false;
        true
    }

    /// Anthropic's `request-id`, once it has answered.
    #[must_use]
    pub fn with_upstream_request_id(mut self, upstream_request_id: Option<String>) -> Self {
        if let Some(draft) = self.draft.as_mut() {
            draft.upstream_request_id = upstream_request_id;
        }
        self
    }

    /// Call just before the request goes to Anthropic.
    #[must_use]
    pub fn sent_upstream(mut self) -> Self {
        if let Some(draft) = self.draft.as_mut() {
            draft.sent_upstream = true;
        }
        self
    }

    /// Writes the record for a request that ends in `error`, and returns the
    /// error response, in the recorder's [`ErrorShape`]. `upstream_status`
    /// is set if the provider answered; `usage_uncertain` when it may have
    /// spent tokens anyway (the request was delivered but no answer came
    /// back).
    pub fn fail(
        mut self,
        error: GatewayError,
        upstream_status: Option<StatusCode>,
        usage_uncertain: bool,
    ) -> Response {
        let shape = self.shape();
        let cost = self.draft.take().map_or(Cost::NOTHING, |draft| {
            draft.write_costed(Some(error.status()), upstream_status, None, usage_uncertain)
        });
        let mut response = error.into_response_as(shape);
        response.headers_mut().extend(cost_headers(cost));
        response
    }

    /// What the request's admission estimated, for a response whose usage
    /// comes after its headers; nothing without a ticket.
    #[must_use]
    pub(crate) fn estimated_cost(&self) -> Cost {
        self.draft
            .as_ref()
            .and_then(|draft| draft.admission.as_ref())
            .map_or(Cost::NOTHING, Cost::estimate)
    }

    /// What the request would settle at if its body ended as `report`
    /// says, without writing anything: for a response whose cost is known
    /// before its body (an upstream error status).
    #[must_use]
    pub(crate) fn cost_if(&self, report: &BodyReport) -> Cost {
        self.draft.as_ref().map_or(Cost::NOTHING, |draft| {
            let (_, record) = draft.clone().into_record(
                report.client_status,
                report.upstream_status,
                Some(report.clone()),
                report.usage_uncertain,
            );
            settled_cost(&record)
        })
    }

    /// Like [`Self::finish_body`], returning what the record settles at.
    pub(crate) fn finish_body_costed(mut self, report: BodyReport) -> Cost {
        self.draft
            .take()
            .map_or(Cost::NOTHING, |draft| draft.write_body_costed(report))
    }

    /// How errors are rendered for this request.
    #[must_use]
    pub fn shape(&self) -> ErrorShape {
        self.draft
            .as_ref()
            .map_or_else(ErrorShape::default, |draft| draft.shape)
    }

    /// The request ID, for log lines written outside the request span.
    #[must_use]
    pub fn request_id(&self) -> &str {
        self.draft
            .as_ref()
            .map_or("", |draft| draft.request_id.as_str())
    }

    /// Writes the record for a response whose body has ended.
    pub(crate) fn finish_body(mut self, report: BodyReport) {
        if let Some(draft) = self.draft.take() {
            draft.write_body(report);
        }
    }
}

impl Drop for UsageRecorder {
    /// The client left before any response was produced.
    fn drop(&mut self) {
        if let Some(draft) = self.draft.take() {
            let uncertain = draft.sent_upstream;
            let gone = BodyReport::client_gone_before_response();
            draft.write_body(BodyReport {
                usage_uncertain: uncertain,
                ..gone
            });
        }
    }
}

/// What `record` settles at, as the cost headers say it: the same
/// [`budget_spend`] the sinks apply, so the header equals the ledger.
fn settled_cost(record: &UsageRecord) -> Cost {
    // A bug here must not lose the record, which is written next.
    match catch_unwind(AssertUnwindSafe(|| budget_spend(record))) {
        Ok(settlement) => Cost::settled(settlement.as_ref()),
        Err(_) => {
            tracing::error!(
                request_id = record.request_id.as_str(),
                "costing a request panicked; its header shows the estimate"
            );
            record
                .admission
                .as_ref()
                .map_or(Cost::NOTHING, Cost::estimate)
        }
    }
}

impl Draft {
    fn write(
        self,
        status: Option<StatusCode>,
        upstream_status: Option<StatusCode>,
        body: Option<BodyReport>,
        usage_uncertain: bool,
    ) {
        let (sink, record) = self.into_record(status, upstream_status, body, usage_uncertain);
        sink.record(record);
    }

    /// Like [`Self::write`], returning what the record settles at.
    fn write_costed(
        self,
        status: Option<StatusCode>,
        upstream_status: Option<StatusCode>,
        body: Option<BodyReport>,
        usage_uncertain: bool,
    ) -> Cost {
        let (sink, record) = self.into_record(status, upstream_status, body, usage_uncertain);
        let cost = settled_cost(&record);
        sink.record(record);
        cost
    }

    fn into_record(
        self,
        status: Option<StatusCode>,
        upstream_status: Option<StatusCode>,
        body: Option<BodyReport>,
        usage_uncertain: bool,
    ) -> (Arc<dyn UsageSink>, UsageRecord) {
        let record = UsageRecord {
            request_id: self.request_id.as_str().to_string(),
            identity: self.identity,
            provider: self.provider,
            model: self.model,
            alias: self.alias,
            status,
            upstream_status,
            stream: body.as_ref().is_some_and(|body| body.stream),
            usage: body.as_ref().and_then(|body| body.usage),
            outcome: body.as_ref().and_then(|body| body.outcome),
            body_end: body.as_ref().map(|body| body.body_end),
            response_model: body.and_then(|body| body.response_model),
            usage_uncertain,
            latency: self.start.elapsed(),
            admission: self.admission,
            upstream_request_id: self.upstream_request_id,
            decisions: self.decisions,
            #[cfg(feature = "mcp")]
            tool_call_outcome: self.tool_call_outcome,
        };
        (self.sink, record)
    }

    fn write_body(self, body: BodyReport) {
        let uncertain = body.usage_uncertain;
        let status = body.client_status;
        let upstream_status = body.upstream_status;
        self.write(status, upstream_status, Some(body), uncertain);
    }

    fn write_body_costed(self, body: BodyReport) -> Cost {
        let uncertain = body.usage_uncertain;
        let status = body.client_status;
        let upstream_status = body.upstream_status;
        self.write_costed(status, upstream_status, Some(body), uncertain)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Mutex;

    use super::*;

    /// Keeps every record so tests can inspect them.
    #[derive(Default)]
    pub struct Recorder(pub Mutex<Vec<UsageRecord>>);

    impl UsageSink for Recorder {
        fn record(&self, record: UsageRecord) {
            self.0.lock().unwrap().push(record);
        }
    }

    pub fn alice() -> Arc<Identity> {
        Arc::new(crate::identity::test_support::alice())
    }

    pub fn recorder_into(sink: &Arc<Recorder>) -> UsageRecorder {
        UsageRecorder::start(sink.clone(), RequestId::generate(), alice())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        sync::{Arc, Mutex},
    };

    use super::{test_support::*, *};
    use crate::usage::{AnthropicUsage, InferenceGeo, ServiceTier, Speed, UsageDetail};

    #[test]
    fn dropped_recorder_writes_one_client_gone_record() {
        let sink = Arc::new(Recorder::default());

        drop(
            recorder_into(&sink)
                .with_model(Some("m".into()))
                .sent_upstream(),
        );

        let records = sink.0.lock().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].status, None);
        assert_eq!(records[0].body_end, Some(BodyEnd::ClientGone));
        assert!(records[0].usage_uncertain);
        assert_eq!(records[0].model.as_deref(), Some("m"));
    }

    #[tokio::test]
    async fn the_provider_reaches_the_record_and_errors_take_the_recorder_s_shape() {
        // Arrange
        let sink = Arc::new(Recorder::default());

        // Act
        let response = recorder_into(&sink)
            .with_error_shape(ErrorShape::OpenAi)
            .with_provider("ollama")
            .fail(GatewayError::ModelNotFound, None, false);

        // Assert
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "model_not_found");
        let records = sink.0.lock().unwrap();
        assert_eq!(records[0].provider.as_deref(), Some("ollama"));
    }

    #[test]
    fn dropped_before_sending_upstream_is_not_uncertain() {
        let sink = Arc::new(Recorder::default());

        drop(recorder_into(&sink));

        assert!(!sink.0.lock().unwrap()[0].usage_uncertain);
    }

    #[test]
    fn a_request_moved_to_a_later_alias_target_names_it_and_owes_nothing_until_sent_again() {
        // Arrange: a ticket with one later target, sent to the first.
        let sink = Arc::new(Recorder::default());
        let later = crate::budget::Fallback {
            estimate: crate::budget::test_support::admission().estimate,
            estimated_cost: crate::money::Micros::new(7),
            model_listed: true,
            prices: crate::budget::test_support::admission()
                .prices
                .expect("book"),
        };
        let ticket = Admission {
            fallbacks: vec![later],
            ..crate::budget::test_support::admission()
        };
        let mut recorder = recorder_into(&sink)
            .with_provider("vllm")
            .with_admission(ticket)
            .sent_upstream();

        // Act: it falls back, then the client leaves before the next send.
        let beyond = recorder.can_fall_back(1);
        let moved = recorder.fall_back(0, "openai", Some("gpt-6-astra".to_owned()));
        drop(recorder);

        // Assert
        assert!(moved && !beyond);
        let record = sink.0.lock().unwrap().remove(0);
        assert_eq!(record.provider.as_deref(), Some("openai"));
        assert_eq!(record.model.as_deref(), Some("gpt-6-astra"));
        assert!(!record.usage_uncertain, "nothing delivered was pending");
        assert_eq!(
            record.admission.map(|ticket| ticket.estimated_cost),
            Some(crate::money::Micros::new(7))
        );
    }

    #[test]
    fn fail_writes_one_record_with_the_error_status() {
        let sink = Arc::new(Recorder::default());

        let response = recorder_into(&sink).fail(GatewayError::UpstreamUnavailable, None, false);

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let records = sink.0.lock().unwrap();
        assert_eq!(records.len(), 1, "fail then drop must not write twice");
        assert_eq!(records[0].status, Some(StatusCode::BAD_GATEWAY));
        assert_eq!(records[0].body_end, None);
    }

    #[test]
    fn the_ticket_and_upstream_request_id_reach_the_record_on_failure_and_drop() {
        // Arrange
        let sink = Arc::new(Recorder::default());
        let ticket = || crate::budget::test_support::admission();

        // Act
        let response = recorder_into(&sink)
            .with_admission(ticket())
            .with_upstream_request_id(Some("req_up".into()))
            .fail(GatewayError::UpstreamUnavailable, None, false);
        drop(
            recorder_into(&sink)
                .with_admission(ticket())
                .sent_upstream(),
        );

        // Assert
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let records = sink.0.lock().unwrap();
        assert_eq!(records.len(), 2);
        assert_eq!(
            records[0].admission.as_ref().map(|a| a.held),
            Some(ticket().held)
        );
        assert_eq!(records[0].upstream_request_id.as_deref(), Some("req_up"));
        assert!(
            records[1].admission.is_some(),
            "a dropped request keeps its ticket"
        );
        assert_eq!(records[1].upstream_request_id, None);
    }

    /// Captures what the JSON log formatter writes.
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Logs `record` through [`LogUsageSink`] and returns the JSON event.
    fn log_as_json(record: UsageRecord) -> (serde_json::Value, String) {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_writer(move || writer.clone())
            .finish();

        tracing::subscriber::with_default(subscriber, || LogUsageSink.record(record));

        let line = String::from_utf8(captured.0.lock().unwrap().clone()).unwrap();
        (serde_json::from_str(line.trim()).unwrap(), line)
    }

    fn complete_record() -> UsageRecord {
        UsageRecord {
            request_id: "req_garmr_1".to_string(),
            identity: alice(),
            provider: Some("anthropic".to_string()),
            model: Some("claude-sonnet-5-5".to_string()),
            alias: None,
            response_model: Some("claude-sonnet-5-5-20261001".to_string()),
            status: Some(StatusCode::OK),
            upstream_status: Some(StatusCode::OK),
            stream: true,
            usage: Some(Usage {
                input_tokens: 25,
                output_tokens: 15,
                cache_write_tokens: 7,
                cache_read_tokens: 10,
                detail: UsageDetail::Anthropic(AnthropicUsage {
                    cache_creation_5m_input_tokens: 2,
                    cache_creation_1h_input_tokens: 5,
                    web_search_requests: 3,
                    web_fetch_requests: 1,
                    service_tier: Some(ServiceTier::Priority),
                    inference_geo: Some(InferenceGeo::Us),
                    speed: Some(Speed::Fast),
                }),
            }),
            outcome: Some(StreamOutcome::Completed),
            body_end: Some(BodyEnd::Complete),
            usage_uncertain: false,
            latency: Duration::from_millis(1234),
            admission: None,
            upstream_request_id: Some("req_011CUpstream".to_string()),
            decisions: Vec::new(),
            #[cfg(feature = "mcp")]
            tool_call_outcome: None,
        }
    }

    #[test]
    fn the_log_line_names_the_alias_sent_and_leaves_it_out_otherwise() {
        // Arrange
        let aliased = UsageRecord {
            alias: Some("chat".to_string()),
            ..complete_record()
        };

        // Act
        let (with_alias, _) = log_as_json(aliased);
        let (without, _) = log_as_json(complete_record());

        // Assert
        assert_eq!(with_alias["fields"]["alias"], "chat");
        assert_eq!(with_alias["fields"]["model"], "claude-sonnet-5-5");
        assert!(without["fields"].get("alias").is_none());
    }

    #[test]
    fn log_record_has_the_documented_fields_and_nothing_secret() {
        let (event, line) = log_as_json(complete_record());

        assert_eq!(event["target"], "usage");
        assert_eq!(event["level"], "INFO");
        let fields = &event["fields"];
        for (name, expected) in [
            ("request_id", serde_json::json!("req_garmr_1")),
            ("org", serde_json::json!("acme")),
            ("team", serde_json::json!("payments")),
            ("member", serde_json::json!("alice")),
            (
                "key_id",
                serde_json::json!("00000000-0000-0000-0000-0000000000a1"),
            ),
            ("key_label", serde_json::json!("laptop")),
            ("provider", serde_json::json!("anthropic")),
            ("model", serde_json::json!("claude-sonnet-5-5")),
            ("status", serde_json::json!(200)),
            ("stream", serde_json::json!(true)),
            ("outcome", serde_json::json!("completed")),
            ("body_end", serde_json::json!("complete")),
            ("input_tokens", serde_json::json!(25)),
            ("upstream_request_id", serde_json::json!("req_011CUpstream")),
            ("output_tokens", serde_json::json!(15)),
            (
                "response_model",
                serde_json::json!("claude-sonnet-5-5-20261001"),
            ),
            ("cache_creation_input_tokens", serde_json::json!(7)),
            ("cache_read_input_tokens", serde_json::json!(10)),
            ("cache_creation_5m_input_tokens", serde_json::json!(2)),
            ("cache_creation_1h_input_tokens", serde_json::json!(5)),
            ("web_search_requests", serde_json::json!(3)),
            ("web_fetch_requests", serde_json::json!(1)),
            ("service_tier", serde_json::json!("priority")),
            ("inference_geo", serde_json::json!("us")),
            ("speed", serde_json::json!("fast")),
            ("latency_ms", serde_json::json!(1234)),
            ("upstream_status", serde_json::json!(200)),
            ("usage_known", serde_json::json!(true)),
            ("usage_uncertain", serde_json::json!(false)),
        ] {
            assert_eq!(fields[name], expected, "field {name}");
        }
        assert!(fields.get("developer").is_none(), "renamed to member");
        for forbidden in ["sk-", "key_sha256", "messages", "content", "api_key"] {
            assert!(
                !line.contains(forbidden),
                "log line must not contain {forbidden}"
            );
        }
    }

    #[test]
    fn uncertain_usage_is_logged_at_warn_with_unknown_counts() {
        let record = UsageRecord {
            usage: None,
            usage_uncertain: true,
            ..complete_record()
        };

        let (event, _) = log_as_json(record);

        assert_eq!(event["level"], "WARN");
        assert_eq!(event["fields"]["usage_known"], false);
        assert_eq!(event["fields"]["usage_uncertain"], true);
    }
}
