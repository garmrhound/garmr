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
    provider::{
        WireFormat,
        anthropic::{self, SseUsageParser},
    },
    record::{BodyEnd, BodyReport, UsageRecorder},
    usage::StreamOutcome,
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
    /// An Anthropic Messages JSON body, kept whole to read at the end.
    Json { body: Vec<u8>, overflowed: bool },
    /// Nothing to read. `uncertain` when tokens may still have been used.
    Unmetered { uncertain: bool },
}

impl Meter {
    #[must_use]
    pub fn for_response(format: WireFormat, status: StatusCode, headers: &HeaderMap) -> Self {
        if !status.is_success() {
            // Not metered: an error response carries no usage. Settlement
            // counts it as 0, flagged `upstream_error` (Anthropic's docs
            // don't say whether errors are billed; see `budget::settle`).
            return Self::Unmetered { uncertain: false };
        }
        if is_encoded(headers) {
            return Self::Unmetered { uncertain: true };
        }
        match format {
            WireFormat::AnthropicMessages => match media_type(headers).as_deref() {
                Some("text/event-stream") => Self::Sse(SseUsageParser::new()),
                Some("application/json") => Self::Json {
                    body: Vec::new(),
                    overflowed: false,
                },
                _ => Self::Unmetered { uncertain: true },
            },
            WireFormat::OpenAiChat => {
                // No route sends to an OpenAI Chat provider yet (Task 8 adds
                // its meter). Tokens may have been used, so never report 0.
                tracing::error!("no usage meter for the OpenAI Chat format");
                Self::Unmetered { uncertain: true }
            }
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

    fn finish(self, status: StatusCode, body_end: BodyEnd) -> BodyReport {
        let body_complete = body_end == BodyEnd::Complete;
        let ended = if body_complete {
            StreamOutcome::Completed
        } else {
            StreamOutcome::Truncated
        };
        let (stream, usage, response_model, outcome, usage_uncertain) = match self {
            Self::Sse(parser) => {
                let summary = parser.finish();
                (
                    true,
                    summary.usage,
                    summary.response_model,
                    summary.outcome,
                    summary.usage_uncertain,
                )
            }
            Self::Json { body, overflowed } => {
                let summary =
                    (!overflowed && body_complete).then(|| anthropic::message_summary(&body));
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
                // Polled after the request span has closed, so name the request.
                // Debug shows the cause chain; Display is just "error decoding body".
                let request_id = this
                    .pending
                    .as_ref()
                    .map(|pending| pending.recorder.request_id().to_string());
                tracing::warn!(request_id, error = ?error, "upstream response body failed");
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

    #[test]
    fn openai_chat_responses_are_unmetered_and_uncertain_until_their_meter_exists() {
        let meter = Meter::for_response(
            WireFormat::OpenAiChat,
            StatusCode::OK,
            &headers(&[(header::CONTENT_TYPE, "application/json")]),
        );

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
