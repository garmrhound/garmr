//! Metering: counts the usage of each proxied response as it streams through
//! and reports it exactly once (through the request's [`UsageRecorder`]), when the body ends or is dropped (client
//! disconnect, upstream failure, shutdown).
//!
//! The parser is chosen from the provider's wire format and what *upstream*
//! sent (`Content-Type`), never from what the client asked for, so a client
//! cannot steer how it is metered.

use std::{
    fmt::Debug,
    pin::Pin,
    task::{Context, Poll},
};

use axum::http::{HeaderMap, StatusCode, header};
use bytes::Bytes;
use futures_util::Stream;

use crate::{
    budget::headers::Cost,
    provider::{
        WireFormat,
        anthropic::{self, SseUsageParser},
        openai::{self, ChatSseParser},
    },
    record::{BodyEnd, BodyReport, UsageRecorder},
    usage::{MessageSummary, StreamOutcome, StreamSummary, Usage},
};

/// Largest non-streaming response body kept for reading usage. Larger bodies
/// still pass through, but their usage is reported as uncertain.
pub const MAX_METERED_JSON_BYTES: usize = 8 * 1024 * 1024;

/// How a response body is metered, chosen from the provider's wire format
/// and upstream's status and headers.
#[derive(Debug)]
pub enum Meter {
    /// An Anthropic Messages stream.
    Sse(SseUsageParser),
    /// An OpenAI Chat Completions stream.
    ChatSse(ChatSseParser),
    /// A JSON body in `format`, kept whole to read at the end.
    Json {
        format: WireFormat,
        body: Vec<u8>,
        overflowed: bool,
    },
    /// Nothing to read. `uncertain` when tokens may still have been used.
    Unmetered { uncertain: bool },
}

impl Meter {
    #[must_use]
    pub fn for_response(format: WireFormat, status: StatusCode, headers: &HeaderMap) -> Self {
        if !status.is_success() {
            // Not metered: an error response carries no usage. Settlement
            // counts it as 0, flagged `upstream_error`, by decision: whether
            // providers bill error statuses isn't documented, and milestone
            // 13's reconciliation checks (see `budget::settle`).
            return Self::Unmetered { uncertain: false };
        }
        if is_encoded(headers) {
            return Self::Unmetered { uncertain: true };
        }
        match (format, media_type(headers).as_deref()) {
            (WireFormat::AnthropicMessages, Some("text/event-stream")) => {
                Self::Sse(SseUsageParser::new())
            }
            (WireFormat::OpenAiChat, Some("text/event-stream")) => {
                Self::ChatSse(ChatSseParser::new())
            }
            (_, Some("application/json")) => Self::Json {
                format,
                body: Vec::new(),
                overflowed: false,
            },
            _ => Self::Unmetered { uncertain: true },
        }
    }

    fn observe(&mut self, chunk: &[u8]) {
        match self {
            Self::Sse(parser) => parser.feed(chunk),
            Self::ChatSse(parser) => parser.feed(chunk),
            Self::Json {
                body, overflowed, ..
            } => {
                if *overflowed {
                    return;
                }
                if body.len() + chunk.len() > MAX_METERED_JSON_BYTES {
                    *body = Vec::new();
                    *overflowed = true;
                } else {
                    body.extend_from_slice(chunk);
                }
            }
            Self::Unmetered { .. } => {}
        }
    }

    /// Gives up on a JSON body, as past [`MAX_METERED_JSON_BYTES`].
    fn overflow(&mut self) {
        if let Self::Json {
            body, overflowed, ..
        } = self
        {
            *body = Vec::new();
            *overflowed = true;
        }
    }

    fn finish(self, status: StatusCode, body_end: BodyEnd) -> BodyReport {
        self.finish_read(status, body_end, None)
    }

    /// Like [`Self::finish`]; a JSON meter reads `whole`, a body read in
    /// full elsewhere ([`MeteredBody::read_whole`]), in place of a copy of
    /// its own.
    fn finish_read(
        self,
        status: StatusCode,
        body_end: BodyEnd,
        whole: Option<&[u8]>,
    ) -> BodyReport {
        let body_complete = body_end == BodyEnd::Complete;
        let ended = if body_complete {
            StreamOutcome::Completed
        } else {
            StreamOutcome::Truncated
        };
        let (stream, usage, response_model, outcome, usage_uncertain): Report = match self {
            Self::Sse(parser) => stream_report(parser.finish()),
            Self::ChatSse(parser) => stream_report(parser.finish()),
            Self::Json {
                format,
                body,
                overflowed,
            } => {
                let body = whole.unwrap_or(body.as_slice());
                let summary = (!overflowed && body_complete).then(|| json_summary(format, body));
                let usage = summary.as_ref().and_then(|summary| summary.usage);
                let uncertain = summary
                    .as_ref()
                    .is_none_or(|summary| summary.usage_uncertain || summary.usage.is_none());
                let response_model = summary.and_then(|summary| summary.response_model);
                (false, usage, response_model, ended, uncertain)
            }
            Self::Unmetered { uncertain } => (false, None, None, ended, uncertain),
        };
        BodyReport {
            // A metered body is relayed with upstream's status unchanged.
            client_status: Some(status),
            upstream_status: Some(status),
            stream,
            usage,
            response_model,
            outcome: Some(outcome),
            body_end,
            usage_uncertain,
        }
    }
}

type Report = (bool, Option<Usage>, Option<String>, StreamOutcome, bool);

fn stream_report(summary: StreamSummary) -> Report {
    (
        true,
        summary.usage,
        summary.response_model,
        summary.outcome,
        summary.usage_uncertain,
    )
}

/// Reads a whole JSON body with its format's parser.
fn json_summary(format: WireFormat, body: &[u8]) -> MessageSummary {
    match format {
        WireFormat::AnthropicMessages => anthropic::message_summary(body),
        WireFormat::OpenAiChat => openai::chat_summary(body),
    }
}

fn is_encoded(headers: &HeaderMap) -> bool {
    headers
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
}

/// `text/event-stream; charset=utf-8` → `text/event-stream`.
fn media_type(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    let essence = value.split(';').next().unwrap_or_default();
    Some(essence.trim().to_ascii_lowercase())
}

/// A response body that meters every chunk on its way to the client.
pub struct MeteredBody<S> {
    inner: S,
    pending: Option<PendingReport>,
}

struct PendingReport {
    meter: Meter,
    status: StatusCode,
    recorder: UsageRecorder,
}

impl<S> MeteredBody<S> {
    pub fn new(inner: S, meter: Meter, status: StatusCode, recorder: UsageRecorder) -> Self {
        Self {
            inner,
            pending: Some(PendingReport {
                meter,
                status,
                recorder,
            }),
        }
    }

    /// Sends the report the first time it is called; later calls do nothing.
    fn report(&mut self, body_end: BodyEnd) {
        if let Some(pending) = self.pending.take() {
            let report = pending.meter.finish(pending.status, body_end);
            pending.recorder.finish_body(report);
        }
    }

    /// The body's cost when it is known before the body is read: an error
    /// status, which carries no usage, settles the same however its body
    /// ends.
    #[must_use]
    pub fn cost_before_body(&self) -> Option<Cost> {
        let pending = self.pending.as_ref()?;
        let Meter::Unmetered { uncertain: false } = pending.meter else {
            return None;
        };
        let report =
            Meter::Unmetered { uncertain: false }.finish(pending.status, BodyEnd::Complete);
        Some(pending.recorder.cost_if(&report))
    }

    /// The admission's estimate, for a body whose usage comes after its
    /// headers.
    #[must_use]
    pub fn estimated_cost(&self) -> Cost {
        self.pending
            .as_ref()
            .map_or(Cost::NOTHING, |pending| pending.recorder.estimated_cost())
    }

    /// A whole JSON body, read before any of it is sent, so its headers
    /// can carry what it settles at. Other bodies aren't read first.
    #[must_use]
    pub fn reads_whole(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.meter, Meter::Json { .. }))
    }

    /// Writes the record for a body read to its end, returning its cost.
    fn report_whole(&mut self, body: &[u8]) -> Cost {
        self.pending.take().map_or(Cost::NOTHING, |pending| {
            let report = pending
                .meter
                .finish_read(pending.status, BodyEnd::Complete, Some(body));
            pending.recorder.finish_body_costed(report)
        })
    }
}

/// What reading a body before sending it gave ([`MeteredBody::read_whole`]).
pub enum ReadBody<S, E> {
    /// The whole body, metered and recorded, and what it settles at.
    Whole { body: Bytes, cost: Cost },
    /// The body passed [`MAX_METERED_JSON_BYTES`] or upstream failed: what
    /// was read, to send first, then the rest, still metered.
    Partial {
        read: Vec<Result<Bytes, E>>,
        rest: Box<MeteredBody<S>>,
    },
}

impl<S, E> MeteredBody<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Debug,
{
    /// Reads the body to its end, up to [`MAX_METERED_JSON_BYTES`], before
    /// any of it is sent. The chunks are kept (refcounted, not copied) and
    /// the meter reads the joined body once at the end, so the body is in
    /// memory once (twice only while the chunks are joined). Past the cap
    /// the meter gives up, as it would streaming. If the future is dropped
    /// (the client left), the body's `Drop` reports.
    pub async fn read_whole(mut self) -> ReadBody<S, E> {
        let mut read = Vec::new();
        let mut length = 0_usize;
        loop {
            match futures_util::StreamExt::next(&mut self.inner).await {
                Some(Ok(chunk)) => {
                    // Kept, not copied: the meter reads the whole body at
                    // the end, so it holds no copy of its own.
                    length = length.saturating_add(chunk.len());
                    read.push(Ok(chunk));
                    if length > MAX_METERED_JSON_BYTES {
                        if let Some(pending) = self.pending.as_mut() {
                            pending.meter.overflow();
                        }
                        return ReadBody::Partial {
                            read,
                            rest: Box::new(self),
                        };
                    }
                }
                Some(Err(error)) => {
                    self.upstream_failed(&error);
                    read.push(Err(error));
                    return ReadBody::Partial {
                        read,
                        rest: Box::new(self),
                    };
                }
                None => {
                    let body = concat(read.into_iter().flatten());
                    let cost = self.report_whole(&body);
                    return ReadBody::Whole { body, cost };
                }
            }
        }
    }

    /// Logs a failed upstream body and reports it.
    fn upstream_failed(&mut self, error: &E) {
        // Polled after the request span has closed, so name the request.
        // Debug shows the cause chain; Display is just "error decoding body".
        let request_id = self
            .pending
            .as_ref()
            .map(|pending| pending.recorder.request_id().to_string());
        tracing::warn!(request_id, error = ?error, "upstream response body failed");
        self.report(BodyEnd::UpstreamFailed);
    }
}

/// `chunks` as one buffer; a single chunk is not copied.
fn concat(chunks: impl Iterator<Item = Bytes>) -> Bytes {
    let chunks: Vec<Bytes> = chunks.collect();
    if let [only] = chunks.as_slice() {
        return only.clone();
    }
    let mut whole = bytes::BytesMut::with_capacity(chunks.iter().map(Bytes::len).sum());
    for chunk in &chunks {
        whole.extend_from_slice(chunk);
    }
    whole.freeze()
}

impl<S, E> Stream for MeteredBody<S>
where
    S: Stream<Item = Result<Bytes, E>> + Unpin,
    E: Debug,
{
    type Item = Result<Bytes, E>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let polled = Pin::new(&mut this.inner).poll_next(cx);
        match &polled {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Some(pending) = this.pending.as_mut() {
                    pending.meter.observe(chunk);
                }
            }
            Poll::Ready(Some(Err(error))) => this.upstream_failed(error),
            Poll::Ready(None) => this.report(BodyEnd::Complete),
            Poll::Pending => {}
        }
        polled
    }
}

impl<S> Drop for MeteredBody<S> {
    /// The client went away (or the server is shutting down) mid-body.
    fn drop(&mut self) {
        self.report(BodyEnd::ClientGone);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::HeaderValue;
    use futures_util::{StreamExt, stream};

    use super::*;
    use crate::record::test_support::{Recorder, recorder_into};

    fn headers(pairs: &[(header::HeaderName, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (name.clone(), HeaderValue::from_static(value)))
            .collect()
    }

    fn json_meter() -> Meter {
        Meter::for_response(
            WireFormat::AnthropicMessages,
            StatusCode::OK,
            &headers(&[(header::CONTENT_TYPE, "application/json")]),
        )
    }

    type Chunks = Vec<Result<Bytes, String>>;

    fn metered(
        chunks: Chunks,
        sink: &Arc<Recorder>,
    ) -> MeteredBody<stream::Iter<std::vec::IntoIter<Result<Bytes, String>>>> {
        MeteredBody::new(
            stream::iter(chunks),
            json_meter(),
            StatusCode::OK,
            recorder_into(sink),
        )
    }

    const BODY: &str = r#"{"usage":{"input_tokens":3,"output_tokens":2}}"#;

    #[test]
    fn sse_is_chosen_from_content_type_with_parameters_and_any_case() {
        let meter = Meter::for_response(
            WireFormat::AnthropicMessages,
            StatusCode::OK,
            &headers(&[(header::CONTENT_TYPE, "Text/Event-Stream; charset=utf-8")]),
        );

        assert!(matches!(meter, Meter::Sse(_)));
    }

    #[test]
    fn identity_encoding_is_still_metered() {
        let meter = Meter::for_response(
            WireFormat::AnthropicMessages,
            StatusCode::OK,
            &headers(&[
                (header::CONTENT_TYPE, "application/json"),
                (header::CONTENT_ENCODING, "identity"),
            ]),
        );

        assert!(matches!(meter, Meter::Json { .. }));
    }

    #[test]
    fn missing_content_type_on_success_is_uncertain() {
        let meter = Meter::for_response(
            WireFormat::AnthropicMessages,
            StatusCode::OK,
            &HeaderMap::new(),
        );

        assert!(matches!(meter, Meter::Unmetered { uncertain: true }));
    }

    fn openai_meter(content_type: &'static str) -> Meter {
        Meter::for_response(
            WireFormat::OpenAiChat,
            StatusCode::OK,
            &headers(&[(header::CONTENT_TYPE, content_type)]),
        )
    }

    /// Meters `body` in `chunk_size` pieces and returns the one report.
    async fn report_of(meter: Meter, body: &[u8], chunk_size: usize) -> crate::record::UsageRecord {
        let sink = Arc::new(Recorder::default());
        let chunks: Chunks = body
            .chunks(chunk_size)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let metered = MeteredBody::new(
            stream::iter(chunks),
            meter,
            StatusCode::OK,
            recorder_into(&sink),
        );
        let _: Vec<_> = metered.collect().await;
        let mut reports = sink.0.lock().unwrap();
        assert_eq!(reports.len(), 1);
        reports.remove(0)
    }

    #[test]
    fn openai_chat_meters_are_chosen_from_content_type() {
        assert!(matches!(
            openai_meter("text/event-stream; charset=utf-8"),
            Meter::ChatSse(_)
        ));
        assert!(matches!(
            openai_meter("Application/JSON"),
            Meter::Json {
                format: WireFormat::OpenAiChat,
                ..
            }
        ));
        assert!(matches!(
            openai_meter("text/plain"),
            Meter::Unmetered { uncertain: true }
        ));
    }

    #[tokio::test]
    async fn openai_chat_json_is_metered_from_a_real_body() {
        // Arrange: a live Ollama response, 12 prompt tokens (11 cached).
        let body = include_bytes!("../tests/fixtures/ollama_chat_completion.json");

        // Act
        let report = report_of(openai_meter("application/json"), body, 7).await;

        // Assert
        let usage = report.usage.unwrap();
        assert_eq!(
            (
                usage.input_tokens,
                usage.cache_read_tokens,
                usage.output_tokens
            ),
            (1, 11, 8)
        );
        assert!(usage.openai().is_some());
        assert_eq!(report.response_model.as_deref(), Some("llama3.1:latest"));
        assert!(!report.stream && !report.usage_uncertain);
    }

    #[tokio::test]
    async fn openai_chat_sse_is_metered_from_a_real_stream() {
        // Arrange: a live Ollama stream with its usage chunk.
        let body = include_bytes!("../tests/fixtures/ollama_chat_stream_usage.sse");

        // Act
        let report = report_of(openai_meter("text/event-stream"), body, 13).await;

        // Assert
        let usage = report.usage.unwrap();
        assert_eq!((usage.input_tokens, usage.output_tokens), (12, 8));
        assert_eq!(report.outcome, Some(StreamOutcome::Completed));
        assert!(report.stream && !report.usage_uncertain);
    }

    #[tokio::test]
    async fn an_openai_chat_stream_without_usage_is_uncertain() {
        // Arrange
        let body = include_bytes!("../tests/fixtures/ollama_chat_stream_no_usage.sse");

        // Act
        let report = report_of(openai_meter("text/event-stream"), body, 64).await;

        // Assert
        assert_eq!(report.usage, None);
        assert!(report.usage_uncertain);
    }

    #[tokio::test]
    async fn an_oversized_openai_chat_json_body_is_uncertain() {
        // Arrange: a valid body padded past the cap.
        let mut body = vec![b' '; MAX_METERED_JSON_BYTES];
        body.extend_from_slice(include_bytes!(
            "../tests/fixtures/openai_chat_completion.json"
        ));

        // Act
        let report = report_of(openai_meter("application/json"), &body, 1024 * 1024).await;

        // Assert
        assert_eq!(report.usage, None);
        assert!(report.usage_uncertain);
    }

    #[tokio::test]
    async fn complete_body_reports_once_with_usage() {
        let sink = Arc::new(Recorder::default());
        let chunks = vec![Ok(Bytes::from(&BODY[..10])), Ok(Bytes::from(&BODY[10..]))];

        let collected: Vec<_> = metered(chunks, &sink).collect().await;

        assert_eq!(collected.len(), 2);
        let reports = sink.0.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].usage.unwrap().input_tokens, 3);
        assert_eq!(reports[0].outcome, Some(StreamOutcome::Completed));
    }

    #[tokio::test]
    async fn body_dropped_early_reports_once_as_truncated_and_uncertain() {
        let sink = Arc::new(Recorder::default());
        let mut body = metered(
            vec![Ok(Bytes::from(&BODY[..10])), Ok(Bytes::from(&BODY[10..]))],
            &sink,
        );

        body.next().await;
        drop(body);

        let reports = sink.0.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].outcome, Some(StreamOutcome::Truncated));
        assert_eq!(reports[0].body_end, Some(BodyEnd::ClientGone));
        assert!(reports[0].usage_uncertain);
    }

    #[tokio::test]
    async fn upstream_error_reports_once_even_after_drop() {
        let sink = Arc::new(Recorder::default());
        let mut body = metered(
            vec![Ok(Bytes::from(&BODY[..10])), Err("reset".to_string())],
            &sink,
        );

        while body.next().await.is_some() {}
        drop(body);

        let reports = sink.0.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].body_end, Some(BodyEnd::UpstreamFailed));
    }

    #[tokio::test]
    async fn a_whole_json_body_is_read_first_and_reported_once() {
        // Arrange
        let sink = Arc::new(Recorder::default());
        let chunks = vec![Ok(Bytes::from(&BODY[..10])), Ok(Bytes::from(&BODY[10..]))];
        let body = metered(chunks, &sink);
        assert!(body.reads_whole());

        // Act
        let read = body.read_whole().await;

        // Assert: reported before any byte is sent; no ticket costs nothing.
        let ReadBody::Whole { body, cost } = read else {
            panic!("whole");
        };
        assert_eq!(body, BODY.as_bytes());
        assert_eq!(cost, Cost::NOTHING);
        let reports = sink.0.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].usage.unwrap().input_tokens, 3);
        assert_eq!(reports[0].body_end, Some(BodyEnd::Complete));
    }

    #[tokio::test]
    async fn a_body_past_the_cap_is_handed_back_to_stream_and_reported_once() {
        // Arrange
        let sink = Arc::new(Recorder::default());
        let big = Bytes::from(vec![b' '; MAX_METERED_JSON_BYTES]);
        let body = metered(
            vec![Ok(big), Ok(Bytes::from(BODY)), Ok(Bytes::from("x"))],
            &sink,
        );

        // Act
        let ReadBody::Partial { read, rest } = body.read_whole().await else {
            panic!("partial");
        };
        assert!(sink.0.lock().unwrap().is_empty(), "not reported yet");
        let rest: Vec<_> = rest.collect().await;

        // Assert: every byte once, in order.
        let sent: Vec<u8> = read
            .into_iter()
            .chain(rest)
            .flat_map(|chunk| chunk.unwrap().to_vec())
            .collect();
        assert_eq!(sent.len(), MAX_METERED_JSON_BYTES + BODY.len() + 1);
        let reports = sink.0.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert!(reports[0].usage_uncertain);
    }

    #[tokio::test]
    async fn an_upstream_failure_while_reading_is_reported_once() {
        // Arrange
        let sink = Arc::new(Recorder::default());
        let body = metered(
            vec![Ok(Bytes::from(&BODY[..10])), Err("reset".to_string())],
            &sink,
        );

        // Act
        let ReadBody::Partial { read, rest } = body.read_whole().await else {
            panic!("partial");
        };
        let rest: Vec<_> = rest.collect().await;
        drop(read);

        // Assert
        assert!(rest.is_empty());
        let reports = sink.0.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].body_end, Some(BodyEnd::UpstreamFailed));
    }

    #[tokio::test]
    async fn a_client_gone_while_reading_is_reported_once() {
        // Arrange: upstream sends part, then nothing.
        let sink = Arc::new(Recorder::default());
        let first = stream::iter(vec![Ok::<_, String>(Bytes::from(&BODY[..10]))]);
        let body = MeteredBody::new(
            first.chain(stream::pending()),
            json_meter(),
            StatusCode::OK,
            recorder_into(&sink),
        );

        // Act: the reading future is dropped.
        let reading =
            tokio::time::timeout(std::time::Duration::from_millis(20), body.read_whole()).await;

        // Assert
        assert!(reading.is_err());
        let reports = sink.0.lock().unwrap();
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].body_end, Some(BodyEnd::ClientGone));
    }

    #[test]
    fn only_a_json_body_is_read_first_and_only_an_error_is_costed_before_it() {
        // Arrange
        let sink = Arc::new(Recorder::default());
        let sse = MeteredBody::new(
            stream::empty::<Result<Bytes, String>>(),
            openai_meter("text/event-stream"),
            StatusCode::OK,
            recorder_into(&sink),
        );
        let error = MeteredBody::new(
            stream::empty::<Result<Bytes, String>>(),
            Meter::for_response(
                WireFormat::OpenAiChat,
                StatusCode::TOO_MANY_REQUESTS,
                &HeaderMap::new(),
            ),
            StatusCode::TOO_MANY_REQUESTS,
            recorder_into(&sink),
        );

        // Act + Assert
        assert!(!sse.reads_whole());
        assert_eq!(sse.cost_before_body(), None);
        assert_eq!(sse.estimated_cost(), Cost::NOTHING);
        assert!(!error.reads_whole());
        assert_eq!(error.cost_before_body(), Some(Cost::NOTHING));
    }

    #[tokio::test]
    async fn oversized_json_body_is_uncertain() {
        let sink = Arc::new(Recorder::default());
        let big = Bytes::from(vec![b' '; MAX_METERED_JSON_BYTES]);

        let _: Vec<_> = metered(vec![Ok(big), Ok(Bytes::from(BODY))], &sink)
            .collect()
            .await;

        let reports = sink.0.lock().unwrap();
        assert_eq!(reports[0].usage, None);
        assert!(reports[0].usage_uncertain);
    }
}
