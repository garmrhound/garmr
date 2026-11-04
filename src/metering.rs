//! Metering: counts the usage of each proxied response as it streams through
//! and reports it exactly once, when the body ends or is dropped (client
//! disconnect, upstream failure, shutdown).
//!
//! The parser is chosen from what *upstream* sent (`Content-Type`), never from
//! what the client asked for, so a client cannot steer how it is metered.

use std::{
    fmt::Debug,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use axum::http::{HeaderMap, StatusCode, header};
use bytes::Bytes;
use futures_util::Stream;

use crate::usage::{SseUsageParser, StreamOutcome, Usage};

/// Largest non-streaming response body kept for reading usage. Larger bodies
/// still pass through, but their usage is reported as uncertain.
pub const MAX_METERED_JSON_BYTES: usize = 8 * 1024 * 1024;

/// What one proxied request used. Reported exactly once per request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageReport {
    /// Status Anthropic returned.
    pub status: StatusCode,
    /// The response was an SSE stream.
    pub stream: bool,
    pub usage: Option<Usage>,
    /// What the parser saw: did the message finish?
    pub outcome: StreamOutcome,
    /// How the body ended on the wire.
    pub body_end: BodyEnd,
    /// Usage may be too low (unreadable, compressed or oversized response).
    pub usage_uncertain: bool,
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

/// Where usage reports go: a log line today, budget accounting in M2.
/// Called from a stream's poll or drop, so it must not block.
pub trait UsageSink: Send + Sync {
    fn record(&self, report: UsageReport);
}

/// Writes each report as a structured log event with target `usage`.
pub struct LogUsageSink;

impl UsageSink for LogUsageSink {
    fn record(&self, report: UsageReport) {
        let usage = report.usage.unwrap_or_default();
        macro_rules! log_usage {
            ($level:ident) => {
                tracing::$level!(
                    target: "usage",
                    status = report.status.as_u16(),
                    stream = report.stream,
                    body_end = ?report.body_end,
                    outcome = ?report.outcome,
                    usage_known = report.usage.is_some(),
                    usage_uncertain = report.usage_uncertain,
                    input_tokens = usage.input_tokens,
                    output_tokens = usage.output_tokens,
                    cache_creation_input_tokens = usage.cache_creation_input_tokens,
                    cache_read_input_tokens = usage.cache_read_input_tokens,
                    "usage"
                )
            };
        }
        if report.usage_uncertain {
            log_usage!(warn);
        } else {
            log_usage!(info);
        }
    }
}

/// How a response body is metered, chosen from upstream's status and headers.
#[derive(Debug)]
pub enum Meter {
    Sse(SseUsageParser),
    Json {
        body: Vec<u8>,
        overflowed: bool,
    },
    /// Nothing to read. `uncertain` when tokens may still have been used.
    Unmetered {
        uncertain: bool,
    },
}

impl Meter {
    #[must_use]
    pub fn for_response(status: StatusCode, headers: &HeaderMap) -> Self {
        if !status.is_success() {
            // Anthropic does not bill failed requests.
            return Self::Unmetered { uncertain: false };
        }
        if is_encoded(headers) {
            return Self::Unmetered { uncertain: true };
        }
        match media_type(headers).as_deref() {
            Some("text/event-stream") => Self::Sse(SseUsageParser::new()),
            Some("application/json") => Self::Json {
                body: Vec::new(),
                overflowed: false,
            },
            _ => Self::Unmetered { uncertain: true },
        }
    }

    fn observe(&mut self, chunk: &[u8]) {
        match self {
            Self::Sse(parser) => parser.feed(chunk),
            Self::Json { body, overflowed } => {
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

    fn finish(self, status: StatusCode, body_end: BodyEnd) -> UsageReport {
        let body_complete = body_end == BodyEnd::Complete;
        let ended = if body_complete {
            StreamOutcome::Completed
        } else {
            StreamOutcome::Truncated
        };
        let (stream, usage, outcome, usage_uncertain) = match self {
            Self::Sse(parser) => {
                let summary = parser.finish();
                (
                    true,
                    summary.usage,
                    summary.outcome,
                    summary.usage_uncertain,
                )
            }
            Self::Json { body, overflowed } => {
                let usage = (!overflowed && body_complete)
                    .then(|| Usage::from_message_json(&body))
                    .flatten();
                (false, usage, ended, usage.is_none())
            }
            Self::Unmetered { uncertain } => (false, None, ended, uncertain),
        };
        UsageReport {
            status,
            stream,
            usage,
            outcome,
            body_end,
            usage_uncertain,
        }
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
    sink: Arc<dyn UsageSink>,
}

impl<S> MeteredBody<S> {
    pub fn new(inner: S, meter: Meter, status: StatusCode, sink: Arc<dyn UsageSink>) -> Self {
        Self {
            inner,
            pending: Some(PendingReport {
                meter,
                status,
                sink,
            }),
        }
    }

    /// Sends the report the first time it is called; later calls do nothing.
    fn report(&mut self, body_end: BodyEnd) {
        if let Some(pending) = self.pending.take() {
            let report = pending.meter.finish(pending.status, body_end);
            pending.sink.record(report);
        }
    }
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
            Poll::Ready(Some(Err(error))) => {
                // Debug shows the cause chain; Display is just "error decoding body".
                tracing::warn!(error = ?error, "upstream response body failed");
                this.report(BodyEnd::UpstreamFailed);
            }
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
    use std::sync::Mutex;

    use axum::http::HeaderValue;
    use futures_util::{StreamExt, stream};

    use super::*;

    #[derive(Default)]
    struct Recorder(Mutex<Vec<UsageReport>>);

    impl UsageSink for Recorder {
        fn record(&self, report: UsageReport) {
            self.0.lock().unwrap().push(report);
        }
    }

    fn headers(pairs: &[(header::HeaderName, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (name.clone(), HeaderValue::from_static(value)))
            .collect()
    }

    fn json_meter() -> Meter {
        Meter::for_response(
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
            sink.clone(),
        )
    }

    const BODY: &str = r#"{"usage":{"input_tokens":3,"output_tokens":2}}"#;

    #[test]
    fn sse_is_chosen_from_content_type_with_parameters_and_any_case() {
        let meter = Meter::for_response(
            StatusCode::OK,
            &headers(&[(header::CONTENT_TYPE, "Text/Event-Stream; charset=utf-8")]),
        );

        assert!(matches!(meter, Meter::Sse(_)));
    }

    #[test]
    fn identity_encoding_is_still_metered() {
        let meter = Meter::for_response(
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
        let meter = Meter::for_response(StatusCode::OK, &HeaderMap::new());

        assert!(matches!(meter, Meter::Unmetered { uncertain: true }));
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
        assert_eq!(reports[0].outcome, StreamOutcome::Completed);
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
        assert_eq!(reports[0].outcome, StreamOutcome::Truncated);
        assert_eq!(reports[0].body_end, BodyEnd::ClientGone);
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
        assert_eq!(reports[0].body_end, BodyEnd::UpstreamFailed);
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

    #[test]
    fn log_sink_accepts_known_and_unknown_usage() {
        // Smoke test: logging must never panic, whatever the report holds.
        for usage in [None, Some(Usage::default())] {
            LogUsageSink.record(UsageReport {
                status: StatusCode::OK,
                stream: false,
                usage,
                outcome: StreamOutcome::Completed,
                body_end: BodyEnd::Complete,
                usage_uncertain: usage.is_none(),
            });
        }
    }
}
