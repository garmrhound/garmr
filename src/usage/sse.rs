//! The incremental SSE parser for streamed responses.

use serde::{Deserialize, Serialize};

use super::{MAX_EVENT_BYTES, Merger, RawUsage, Usage, wire::Scalar};

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
/// Events whose payload can matter for usage or for the stream's outcome.
const RELEVANT_EVENTS: [&[u8]; 4] = [
    b"message_start",
    b"message_delta",
    b"message_stop",
    b"error",
];

/// How a stream ended, as far as the parser could tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamOutcome {
    /// `message_stop` arrived.
    Completed,
    /// Upstream sent an `error` event.
    Errored,
    /// The stream ended without either, e.g. the client disconnected.
    Truncated,
}

impl StreamOutcome {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Errored => "errored",
            Self::Truncated => "truncated",
        }
    }
}

/// What a stream used, produced by [`SseUsageParser::finish`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSummary {
    /// `None` if no usage-bearing event arrived.
    pub usage: Option<Usage>,
    /// The model named in `message_start`, as a [`crate::model_name::label`].
    pub response_model: Option<String>,
    pub outcome: StreamOutcome,
    /// Something was skipped or unreadable, so `usage` may be too low.
    pub usage_uncertain: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum EventType {
    MessageStart,
    MessageDelta,
    MessageStop,
    Error,
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct StreamEvent {
    #[serde(rename = "type")]
    kind: EventType,
    message: Option<StartMessage>,
    usage: Option<RawUsage>,
}

#[derive(Deserialize)]
struct StartMessage {
    model: Option<Scalar>,
    usage: Option<RawUsage>,
}

/// Incremental parser for an Anthropic SSE stream: [`feed`](Self::feed) it
/// every chunk, then call [`finish`](Self::finish) once.
#[derive(Debug, Default)]
pub struct SseUsageParser {
    /// Bytes of the current, unfinished line.
    line: Vec<u8>,
    /// The current line grew past [`MAX_EVENT_BYTES`]; drop it.
    skipping_line: bool,
    /// The previous chunk ended in `\r`; a leading `\n` belongs to it.
    after_cr: bool,
    seen_first_line: bool,
    /// `data:` payload of the current event (multi-line data joined by `\n`).
    data: Vec<u8>,
    /// The current event is too large or broken; drop it.
    skipping_event: bool,
    /// The current event is named as irrelevant; drop it quietly.
    ignoring_event: bool,
    usage: Option<Usage>,
    response_model: Option<String>,
    /// Merges usage across every event of this stream.
    merger: Merger,
    saw_delta: bool,
    completed: bool,
    saw_error: bool,
    uncertain: bool,
}

impl SseUsageParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds the next network chunk. Chunks may split lines anywhere.
    pub fn feed(&mut self, chunk: &[u8]) {
        let mut rest = chunk;
        if self.after_cr && !rest.is_empty() {
            self.after_cr = false;
            if rest[0] == b'\n' {
                rest = &rest[1..];
            }
        }
        while let Some(end) = rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            self.buffer_line_bytes(&rest[..end]);
            self.finish_line();
            let terminator_len = match (rest[end], rest.get(end + 1)) {
                (b'\r', Some(b'\n')) => 2,
                (b'\r', None) => {
                    self.after_cr = true;
                    1
                }
                _ => 1,
            };
            rest = &rest[end + terminator_len..];
        }
        self.buffer_line_bytes(rest);
    }

    /// Ends the stream and reports what it used. An unterminated last line
    /// or event is still counted, since upstream may close without a blank line.
    #[must_use]
    pub fn finish(mut self) -> StreamSummary {
        if !self.line.is_empty() || self.skipping_line {
            self.finish_line();
        }
        self.dispatch_event();
        let outcome = if self.saw_error {
            StreamOutcome::Errored
        } else if self.completed {
            StreamOutcome::Completed
        } else {
            StreamOutcome::Truncated
        };
        let usage_uncertain = self.uncertain || self.usage_is_incomplete(outcome);
        StreamSummary {
            usage: self.usage,
            response_model: self.response_model,
            outcome,
            usage_uncertain,
        }
    }

    /// Usage that is present but incomplete (see [`Merger::finish`]), or a
    /// stream that claims to be complete without the final counts.
    /// A stream with no usage at all is only suspect if it completed:
    /// errored and truncated streams are settled from their reservation.
    fn usage_is_incomplete(&self, outcome: StreamOutcome) -> bool {
        let completed = outcome == StreamOutcome::Completed;
        match self.usage.as_ref() {
            None => completed,
            Some(usage) => {
                self.merger
                    .finish(Some(usage), self.response_model.as_deref())
                    || (completed && !self.saw_delta)
            }
        }
    }

    fn buffer_line_bytes(&mut self, bytes: &[u8]) {
        if self.skipping_line {
            return;
        }
        if self.line.len() + bytes.len() > MAX_EVENT_BYTES {
            self.line.clear();
            self.skipping_line = true;
            return;
        }
        self.line.extend_from_slice(bytes);
    }

    fn finish_line(&mut self) {
        if std::mem::take(&mut self.skipping_line) {
            self.skip_event();
            return;
        }
        // Take the buffer to read it while updating `self`, then hand it back
        // so its capacity is reused for the next line.
        let mut line = std::mem::take(&mut self.line);
        self.process_line(&line);
        line.clear();
        self.line = line;
    }

    fn process_line(&mut self, line: &[u8]) {
        let line = if std::mem::replace(&mut self.seen_first_line, true) {
            line
        } else {
            line.strip_prefix(UTF8_BOM).unwrap_or(line)
        };
        if line.is_empty() {
            self.dispatch_event();
        } else if let Some(value) = line.strip_prefix(b"data:") {
            self.append_data(strip_leading_space(value));
        } else if let Some(name) = line.strip_prefix(b"event:")
            && !RELEVANT_EVENTS.contains(&strip_leading_space(name))
        {
            self.ignoring_event = true;
            self.data.clear();
        }
        // `id:`, `retry:` and comments are not needed.
    }

    fn append_data(&mut self, value: &[u8]) {
        if self.skipping_event || self.ignoring_event {
            return;
        }
        if self.data.len() + value.len() + 1 > MAX_EVENT_BYTES {
            self.skip_event();
            return;
        }
        if !self.data.is_empty() {
            self.data.push(b'\n');
        }
        self.data.extend_from_slice(value);
    }

    fn skip_event(&mut self) {
        self.data.clear();
        self.skipping_event = true;
        self.uncertain = true;
    }

    fn dispatch_event(&mut self) {
        let skipped = std::mem::take(&mut self.skipping_event);
        let ignored = std::mem::take(&mut self.ignoring_event);
        if !skipped && !ignored && !self.data.is_empty() {
            let data = std::mem::take(&mut self.data);
            match serde_json::from_slice::<StreamEvent>(&data) {
                Ok(event) => self.apply(event),
                Err(_) => self.uncertain = true,
            }
            self.data = data;
        }
        self.data.clear();
    }

    fn apply(&mut self, event: StreamEvent) {
        let (model, raw) = match event.kind {
            EventType::MessageStart => event
                .message
                .map_or((None, None), |message| (message.model, message.usage)),
            EventType::MessageDelta => {
                self.saw_delta = true;
                (None, event.usage)
            }
            EventType::MessageStop => {
                self.completed = true;
                (None, None)
            }
            EventType::Error => {
                self.saw_error = true;
                (None, None)
            }
            EventType::Other => (None, None),
        };
        if let Some(raw) = raw {
            self.usage = Some(self.merger.usage(&raw, self.usage.unwrap_or_default()));
        }
        self.response_model = self
            .merger
            .model(self.response_model.take(), model.as_ref());
    }
}

fn strip_leading_space(value: &[u8]) -> &[u8] {
    value.strip_prefix(b" ").unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::{InferenceGeo, ServiceTier, Speed};

    const COMPLETE: &str = include_str!("../../tests/fixtures/stream_complete.sse");
    const ERROR_MIDWAY: &str = include_str!("../../tests/fixtures/stream_error_midway.sse");
    const NO_USAGE: &str = include_str!("../../tests/fixtures/stream_no_usage.sse");

    const FULL: &str = include_str!("../../tests/fixtures/stream_full_usage.sse");

    const COMPLETE_USAGE: Usage = Usage {
        input_tokens: 25,
        output_tokens: 15,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 10,
        ..Usage::ZERO
    };

    fn summarize(chunks: &[&[u8]]) -> StreamSummary {
        let mut parser = SseUsageParser::new();
        for chunk in chunks {
            parser.feed(chunk);
        }
        parser.finish()
    }

    fn summarize_str(stream: &str) -> StreamSummary {
        summarize(&[stream.as_bytes()])
    }

    /// Asserts that `stream` gives the complete fixture's result however it is chunked.
    fn assert_complete_under_any_split(stream: &str) {
        let bytes = stream.as_bytes();
        for split in 0..=bytes.len() {
            let summary = summarize(&[&bytes[..split], &bytes[split..]]);
            assert_eq!(summary.usage, Some(COMPLETE_USAGE), "split at {split}");
            assert_eq!(
                summary.outcome,
                StreamOutcome::Completed,
                "split at {split}"
            );
        }
        let one_byte_chunks: Vec<&[u8]> = bytes.chunks(1).collect();
        assert_eq!(summarize(&one_byte_chunks).usage, Some(COMPLETE_USAGE));
    }

    fn event(json: &str) -> String {
        format!("data: {json}\n\n")
    }

    // --- SSE: framing ---

    #[test]
    fn complete_stream_with_lf_line_endings() {
        assert_complete_under_any_split(COMPLETE);
    }

    #[test]
    fn complete_stream_with_crlf_line_endings() {
        assert_complete_under_any_split(&COMPLETE.replace('\n', "\r\n"));
    }

    #[test]
    fn complete_stream_with_bare_cr_line_endings() {
        assert_complete_under_any_split(&COMPLETE.replace('\n', "\r"));
    }

    #[test]
    fn leading_byte_order_mark_is_ignored() {
        let with_bom = format!("\u{feff}{COMPLETE}");

        assert_eq!(summarize_str(&with_bom).usage, Some(COMPLETE_USAGE));
    }

    #[test]
    fn data_without_space_after_colon_is_accepted() {
        let stream =
            "data:{\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5}}}\n\n";

        assert_eq!(summarize_str(stream).usage.unwrap().input_tokens, 5);
    }

    #[test]
    fn multi_line_data_is_joined_with_newline() {
        let stream = "data: {\"type\":\"message_start\",\ndata: \"message\":{\"usage\":{\"input_tokens\":5}}}\n\n";

        assert_eq!(summarize_str(stream).usage.unwrap().input_tokens, 5);
    }

    #[test]
    fn final_event_without_blank_line_is_still_counted() {
        // Upstream closed right after the last data line.
        let stream = COMPLETE.trim_end();

        let summary = summarize_str(stream);

        assert_eq!(summary.usage, Some(COMPLETE_USAGE));
        assert_eq!(summary.outcome, StreamOutcome::Completed);
    }

    // --- SSE: usage semantics ---

    #[test]
    fn stream_without_usage_events_gives_none() {
        let summary = summarize_str(NO_USAGE);

        assert_eq!(summary.usage, None);
        assert_eq!(summary.outcome, StreamOutcome::Truncated);
    }

    #[test]
    fn error_midway_keeps_partial_usage() {
        let summary = summarize_str(ERROR_MIDWAY);

        let usage = summary.usage.unwrap();
        assert_eq!(usage.input_tokens, 40);
        assert_eq!(usage.output_tokens, 1);
        assert_eq!(summary.outcome, StreamOutcome::Errored);
    }

    #[test]
    fn stream_cut_mid_line_counts_only_finished_lines() {
        // The client disconnected half-way through the message_delta data line.
        let cut = COMPLETE.find("data: {\"type\":\"message_delta\"").unwrap() + 30;

        let summary = summarize(&[&COMPLETE.as_bytes()[..cut]]);

        assert_eq!(summary.usage.unwrap().output_tokens, 1);
        assert_eq!(summary.outcome, StreamOutcome::Truncated);
    }

    #[test]
    fn successive_deltas_are_cumulative_not_summed() {
        let stream = [
            event(r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}}"#),
            event(r#"{"type":"message_delta","usage":{"output_tokens":4}}"#),
            event(r#"{"type":"message_delta","usage":{"output_tokens":9}}"#),
        ]
        .concat();

        assert_eq!(summarize_str(&stream).usage.unwrap().output_tokens, 9);
    }

    #[test]
    fn message_delta_input_counts_update_message_start() {
        // Newer API versions repeat cumulative input counts in message_delta.
        let stream = [
            event(r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}}"#),
            event(r#"{"type":"message_delta","usage":{"input_tokens":9,"output_tokens":4,"cache_read_input_tokens":2}}"#),
        ]
        .concat();

        let usage = summarize_str(&stream).usage.unwrap();

        assert_eq!((usage.input_tokens, usage.output_tokens), (9, 4));
        assert_eq!(usage.cache_read_input_tokens, 2);
    }

    #[test]
    fn counts_never_go_down() {
        // A repeated message_start or a smaller delta must not erase counted tokens.
        let stream = [
            event(r#"{"type":"message_start","message":{"usage":{"input_tokens":50,"output_tokens":1}}}"#),
            event(r#"{"type":"message_delta","usage":{"input_tokens":0,"output_tokens":20}}"#),
            event(r#"{"type":"message_start","message":{"usage":{"input_tokens":3,"output_tokens":1}}}"#),
        ]
        .concat();

        let usage = summarize_str(&stream).usage.unwrap();

        assert_eq!((usage.input_tokens, usage.output_tokens), (50, 20));
    }

    #[test]
    fn message_delta_without_message_start_still_counts() {
        let stream = event(r#"{"type":"message_delta","usage":{"output_tokens":7}}"#);

        assert_eq!(summarize_str(&stream).usage.unwrap().output_tokens, 7);
    }

    #[test]
    fn invalid_count_is_flagged_and_other_fields_still_counted() {
        let stream = event(
            r#"{"type":"message_start","message":{"usage":{"input_tokens":"lots","output_tokens":3}}}"#,
        );

        let summary = summarize_str(&stream);

        assert_eq!(summary.usage.unwrap().output_tokens, 3);
        assert!(summary.usage_uncertain);
    }

    // --- SSE: hostile or broken input ---

    #[test]
    fn clean_stream_is_not_uncertain() {
        assert!(!summarize_str(COMPLETE).usage_uncertain);
    }

    #[test]
    fn oversized_line_spanning_chunks_is_skipped_and_flagged() {
        let mut parser = SseUsageParser::new();
        parser.feed(b"data: ");
        for _ in 0..(MAX_EVENT_BYTES / 1024 + 1) {
            parser.feed(&[b'x'; 1024]);
        }
        parser.feed(b"\n\n");
        parser.feed(COMPLETE.as_bytes());

        let summary = parser.finish();

        assert_eq!(summary.usage, Some(COMPLETE_USAGE));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn oversized_multi_line_event_is_skipped_and_flagged() {
        let line = format!("data: {}\n", "x".repeat(1000));
        let huge_event = line.repeat(MAX_EVENT_BYTES / 1000 + 1) + "\n";

        let summary = summarize_str(&format!("{huge_event}{COMPLETE}"));

        assert_eq!(summary.usage, Some(COMPLETE_USAGE));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn malformed_event_json_is_ignored_and_flagged() {
        let summary = summarize_str(&format!("data: {{not json\n\n{COMPLETE}"));

        assert_eq!(summary.usage, Some(COMPLETE_USAGE));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn events_named_as_irrelevant_are_skipped_without_parsing() {
        // Its data is not even JSON, but it is never parsed, so nothing is flagged.
        let stream = format!("event: content_block_delta\ndata: {{not json\n\n{COMPLETE}");

        let summary = summarize_str(&stream);

        assert_eq!(summary.usage, Some(COMPLETE_USAGE));
        assert!(!summary.usage_uncertain);
    }

    // --- SSE: pricing details and the response model ---

    #[test]
    fn full_stream_reads_every_pricing_detail_under_any_split() {
        // Arrange
        let expected = Usage {
            input_tokens: 2095,
            output_tokens: 503,
            cache_creation_input_tokens: 2051,
            cache_read_input_tokens: 1800,
            cache_creation_5m_input_tokens: 51,
            cache_creation_1h_input_tokens: 2000,
            // Cumulative in message_delta: 2 searches, 1 fetch.
            web_search_requests: 2,
            web_fetch_requests: 1,
            service_tier: Some(ServiceTier::Standard),
            inference_geo: Some(InferenceGeo::Us),
            speed: Some(Speed::Fast),
        };
        let bytes = FULL.as_bytes();

        for split in 0..=bytes.len() {
            // Act
            let summary = summarize(&[&bytes[..split], &bytes[split..]]);

            // Assert
            assert_eq!(summary.usage, Some(expected), "split at {split}");
            assert_eq!(
                summary.response_model.as_deref(),
                Some("claude-opus-5-5"),
                "split at {split}"
            );
            assert!(!summary.usage_uncertain, "split at {split}");
        }
    }

    #[test]
    fn dimension_that_changes_between_events_becomes_unknown_and_flagged() {
        // Arrange
        let stream = [
            event(r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"service_tier":"standard"}}}"#),
            event(r#"{"type":"message_delta","usage":{"output_tokens":4,"service_tier":"priority"}}"#),
        ]
        .concat();

        // Act
        let summary = summarize_str(&stream);

        // Assert
        assert_eq!(
            summary.usage.unwrap().service_tier,
            Some(ServiceTier::Unknown)
        );
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn repeated_dimension_with_the_same_value_is_not_flagged() {
        // Arrange
        let stream = [
            event(
                r#"{"type":"message_start","message":{"model":"m","usage":{"input_tokens":5,"speed":"fast"}}}"#,
            ),
            event(r#"{"type":"message_delta","usage":{"output_tokens":4,"speed":"fast"}}"#),
        ]
        .concat();

        // Act
        let summary = summarize_str(&stream);

        // Assert
        assert_eq!(summary.usage.unwrap().speed, Some(Speed::Fast));
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn server_tool_counts_never_go_down() {
        // Arrange
        let stream = [
            event(
                r#"{"type":"message_delta","usage":{"server_tool_use":{"web_search_requests":3}}}"#,
            ),
            event(
                r#"{"type":"message_delta","usage":{"server_tool_use":{"web_search_requests":1}}}"#,
            ),
        ]
        .concat();

        // Act
        let usage = summarize_str(&stream).usage.unwrap();

        // Assert
        assert_eq!(usage.web_search_requests, 3);
    }

    #[test]
    fn response_model_from_message_start_is_sanitised() {
        // Arrange
        let stream = event(
            r#"{"type":"message_start","message":{"model":"bad model\n","usage":{"input_tokens":1}}}"#,
        );

        // Act
        let summary = summarize_str(&stream);

        // Assert
        assert_eq!(summary.response_model.as_deref(), Some("invalid"));
    }

    #[test]
    fn a_second_different_response_model_is_flagged_and_invalid() {
        // Arrange
        let stream = [
            event(r#"{"type":"message_start","message":{"model":"claude-haiku-5-5","usage":{"input_tokens":1}}}"#),
            event(r#"{"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":1}}}"#),
        ]
        .concat();

        // Act
        let summary = summarize_str(&stream);

        // Assert
        // Neither model can be trusted, so pricing takes the unknown-model path.
        assert_eq!(summary.response_model.as_deref(), Some("invalid"));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn completed_stream_without_message_delta_is_flagged() {
        // Arrange: output_tokens is only final in message_delta.
        let stream = [
            event(r#"{"type":"message_start","message":{"model":"m","usage":{"input_tokens":5,"output_tokens":1}}}"#),
            event(r#"{"type":"message_stop"}"#),
        ]
        .concat();

        // Act
        let summary = summarize_str(&stream);

        // Assert
        assert_eq!(summary.outcome, StreamOutcome::Completed);
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn stream_without_response_model_is_flagged() {
        // Arrange
        let stream = [
            event(r#"{"type":"message_start","message":{"usage":{"input_tokens":5,"output_tokens":1}}}"#),
            event(r#"{"type":"message_delta","usage":{"output_tokens":4}}"#),
            event(r#"{"type":"message_stop"}"#),
        ]
        .concat();

        // Act + Assert
        assert!(summarize_str(&stream).usage_uncertain);
    }
}
