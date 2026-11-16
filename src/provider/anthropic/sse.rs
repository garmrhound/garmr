//! The incremental SSE parser for streamed responses.

use serde::Deserialize;

use super::{
    parse::{Merger, RawUsage},
    wire::Scalar,
};
use crate::{
    provider::sse::{Frame, SseFramer},
    usage::{StreamOutcome, StreamSummary, Usage},
};

/// Events whose payload can matter for usage or for the stream's outcome.
const RELEVANT_EVENTS: &[&[u8]] = &[
    b"message_start",
    b"message_delta",
    b"message_stop",
    b"error",
];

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
#[derive(Debug)]
pub struct SseUsageParser {
    framer: SseFramer,
    state: StreamState,
}

impl Default for SseUsageParser {
    fn default() -> Self {
        Self {
            framer: SseFramer::new(Some(RELEVANT_EVENTS)),
            state: StreamState::default(),
        }
    }
}

/// What the events of one stream have shown so far.
#[derive(Debug, Default)]
struct StreamState {
    usage: Option<Usage>,
    response_model: Option<String>,
    /// Merges usage across every event of this stream.
    merger: Merger,
    /// The last `message_delta` reported `output_tokens`: the final count.
    /// One without it (no `usage`, or `usage` without the count) leaves
    /// `message_start`'s provisional count, so the stream is uncertain.
    saw_final_output: bool,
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
        let state = &mut self.state;
        self.framer.feed(chunk, |frame| state.on_frame(frame));
    }

    /// Ends the stream and reports what it used. An unterminated last line
    /// or event is still counted, since upstream may close without a blank line.
    #[must_use]
    pub fn finish(mut self) -> StreamSummary {
        let state = &mut self.state;
        self.framer.finish(|frame| state.on_frame(frame));
        let state = self.state;
        let outcome = if state.saw_error {
            StreamOutcome::Errored
        } else if state.completed {
            StreamOutcome::Completed
        } else {
            StreamOutcome::Truncated
        };
        let usage_uncertain = state.uncertain || state.usage_is_incomplete(outcome);
        StreamSummary {
            usage: state.usage,
            response_model: state.response_model,
            outcome,
            usage_uncertain,
        }
    }
}

impl StreamState {
    /// Usage that is present but incomplete (see [`Merger::finish`]), or a
    /// stream that claims to be complete without the final counts: no
    /// `message_delta`, or a last one with no `output_tokens`.
    /// A stream with no usage at all is only suspect if it completed:
    /// errored and truncated streams are settled from their reservation.
    fn usage_is_incomplete(&self, outcome: StreamOutcome) -> bool {
        let completed = outcome == StreamOutcome::Completed;
        match self.usage.as_ref() {
            None => completed,
            Some(usage) => {
                self.merger
                    .finish(Some(usage), self.response_model.as_deref())
                    || (completed && !self.saw_final_output)
            }
        }
    }

    fn on_frame(&mut self, frame: Frame<'_>) {
        match frame {
            Frame::Skipped => self.uncertain = true,
            Frame::Data(data) => match serde_json::from_slice::<StreamEvent>(data) {
                Ok(event) => self.apply(event),
                Err(_) => self.uncertain = true,
            },
        }
    }

    fn apply(&mut self, event: StreamEvent) {
        let (model, raw) = match event.kind {
            EventType::MessageStart => event
                .message
                .map_or((None, None), |message| (message.model, message.usage)),
            EventType::MessageDelta => {
                self.saw_final_output = event.usage.as_ref().is_some_and(RawUsage::reports_output);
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
            self.usage = Some(
                self.merger
                    .usage(&raw, self.usage.unwrap_or(Usage::ANTHROPIC_ZERO)),
            );
        }
        self.response_model = self
            .merger
            .model(self.response_model.take(), model.as_ref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::sse::MAX_EVENT_BYTES;
    use crate::usage::{AnthropicUsage, InferenceGeo, ServiceTier, Speed, UsageDetail};

    const COMPLETE: &str = include_str!("../../../tests/fixtures/stream_complete.sse");
    const ERROR_MIDWAY: &str = include_str!("../../../tests/fixtures/stream_error_midway.sse");
    const NO_USAGE: &str = include_str!("../../../tests/fixtures/stream_no_usage.sse");

    const FULL: &str = include_str!("../../../tests/fixtures/stream_full_usage.sse");

    const COMPLETE_USAGE: Usage = Usage {
        input_tokens: 25,
        output_tokens: 15,
        cache_write_tokens: 0,
        cache_read_tokens: 10,
        ..Usage::ANTHROPIC_ZERO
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
        assert_eq!(usage.cache_read_tokens, 2);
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

    /// `COMPLETE` with the text of its `content_block_start` grown to
    /// `bytes`, as a block carrying a large tool result or citation would be.
    fn complete_with_content_block_start_of(bytes: usize) -> String {
        let stream = COMPLETE.replace(
            r#""text":""}}"#,
            &format!(r#""text":"{}"}}"#, "x".repeat(bytes)),
        );
        assert!(stream.len() > bytes, "the block was grown");
        stream
    }

    #[test]
    fn oversized_ignored_event_does_not_make_usage_uncertain() {
        // Arrange: message_start, a 200 KiB content_block_start, message_delta, message_stop.
        let stream = complete_with_content_block_start_of(200 * 1024);
        let bytes = stream.as_bytes();

        // Act: whole, split mid-line, and in small chunks.
        let summaries = [
            summarize(&[bytes]),
            summarize(&[&bytes[..bytes.len() / 2], &bytes[bytes.len() / 2..]]),
            summarize(&bytes.chunks(1024).collect::<Vec<_>>()),
        ];

        // Assert
        for summary in summaries {
            assert_eq!(summary.usage, Some(COMPLETE_USAGE));
            assert_eq!(summary.outcome, StreamOutcome::Completed);
            assert_eq!(summary.response_model.as_deref(), Some("claude-sonnet-5-5"));
            assert!(!summary.usage_uncertain);
        }
    }

    #[test]
    fn oversized_line_in_a_relevant_event_is_still_flagged() {
        // Arrange: a message_delta, which carries usage, grown past the cap.
        let stream = COMPLETE.replace(
            r#""stop_sequence":null},"usage""#,
            &format!(
                r#""stop_sequence":null,"pad":"{}"}},"usage""#,
                "x".repeat(MAX_EVENT_BYTES)
            ),
        );
        assert!(stream.len() > MAX_EVENT_BYTES, "the event was grown");

        // Act
        let summary = summarize_str(&stream);

        // Assert: the final counts were in the dropped event.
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
            cache_write_tokens: 2051,
            cache_read_tokens: 1800,
            // Cumulative in message_delta: 2 searches, 1 fetch.
            detail: UsageDetail::Anthropic(AnthropicUsage {
                cache_creation_5m_input_tokens: 51,
                cache_creation_1h_input_tokens: 2000,
                web_search_requests: 2,
                web_fetch_requests: 1,
                service_tier: Some(ServiceTier::Standard),
                inference_geo: Some(InferenceGeo::Us),
                speed: Some(Speed::Fast),
            }),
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
            summary.usage.unwrap().anthropic().unwrap().service_tier,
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
        assert_eq!(
            summary.usage.unwrap().anthropic().unwrap().speed,
            Some(Speed::Fast)
        );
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
        assert_eq!(usage.anthropic().unwrap().web_search_requests, 3);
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

    /// `COMPLETE` with its `message_delta`'s usage replaced by `usage`
    /// (the JSON after `"usage":`), or removed when `None`.
    fn complete_with_delta_usage(usage: Option<&str>) -> String {
        const DELTA_USAGE: &str = r#","usage":{"output_tokens":15}}"#;
        assert!(COMPLETE.contains(DELTA_USAGE), "the fixture has its usage");
        let replacement = usage.map_or_else(|| "}".to_string(), |u| format!(r#","usage":{u}}}"#));
        COMPLETE.replace(DELTA_USAGE, &replacement)
    }

    /// Asserts that `stream` completes with message_start's counts and is
    /// uncertain, however it is chunked.
    fn assert_completed_uncertain_under_any_split(stream: &str) {
        let bytes = stream.as_bytes();
        let mut summaries: Vec<(String, StreamSummary)> = (0..=bytes.len())
            .map(|split| {
                (
                    format!("split at {split}"),
                    summarize(&[&bytes[..split], &bytes[split..]]),
                )
            })
            .collect();
        summaries.push((
            "one-byte chunks".to_string(),
            summarize(&bytes.chunks(1).collect::<Vec<_>>()),
        ));
        for (how, summary) in summaries {
            assert_eq!(summary.outcome, StreamOutcome::Completed, "{how}");
            assert_eq!(
                summary.usage.map(|usage| usage.output_tokens),
                Some(1),
                "{how}"
            );
            assert!(summary.usage_uncertain, "{how}");
        }
    }

    #[test]
    fn completed_stream_whose_message_delta_has_no_usage_is_uncertain() {
        // Arrange: message_start's output_tokens (1) is not the final count.
        let stream = complete_with_delta_usage(None);

        // Act + Assert
        assert_completed_uncertain_under_any_split(&stream);
    }

    #[test]
    fn completed_stream_whose_message_delta_usage_is_null_is_uncertain() {
        assert_completed_uncertain_under_any_split(&complete_with_delta_usage(Some("null")));
    }

    #[test]
    fn completed_stream_whose_message_delta_usage_lacks_output_tokens_is_uncertain() {
        // Arrange: usage present, but not the output count it exists to carry.
        let cases = [
            "{}",
            r#"{"output_tokens":null}"#,
            r#"{"input_tokens":25,"cache_read_input_tokens":10}"#,
            r#"{"server_tool_use":{"web_search_requests":1}}"#,
        ];

        for usage in cases {
            // Act + Assert
            assert_completed_uncertain_under_any_split(&complete_with_delta_usage(Some(usage)));
        }
    }

    #[test]
    fn a_later_message_delta_without_output_tokens_is_uncertain() {
        // Arrange: the last message_delta is the final one, and it has no count.
        let stream = [
            event(r#"{"type":"message_start","message":{"model":"m","usage":{"input_tokens":5,"output_tokens":1}}}"#),
            event(r#"{"type":"message_delta","usage":{"output_tokens":4}}"#),
            event(r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"}}"#),
            event(r#"{"type":"message_stop"}"#),
        ]
        .concat();

        // Act
        let summary = summarize_str(&stream);

        // Assert: what was counted stays counted.
        assert_eq!(summary.outcome, StreamOutcome::Completed);
        assert_eq!(summary.usage.map(|usage| usage.output_tokens), Some(4));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn completed_stream_whose_message_delta_has_output_tokens_is_certain() {
        // Arrange: the final count may come alone, or with the other counts.
        let cases = [
            r#"{"output_tokens":15}"#,
            r#"{"input_tokens":25,"cache_read_input_tokens":10,"output_tokens":15}"#,
        ];

        for usage in cases {
            // Act
            let summary = summarize_str(&complete_with_delta_usage(Some(usage)));

            // Assert
            assert_eq!(summary.outcome, StreamOutcome::Completed, "{usage}");
            assert_eq!(summary.usage, Some(COMPLETE_USAGE), "{usage}");
            assert!(!summary.usage_uncertain, "{usage}");
        }
    }

    #[test]
    fn complete_stream_is_certain_under_any_split() {
        let bytes = COMPLETE.as_bytes();

        for split in 0..=bytes.len() {
            // Act
            let summary = summarize(&[&bytes[..split], &bytes[split..]]);

            // Assert
            assert!(!summary.usage_uncertain, "split at {split}");
        }
        assert!(!summarize(&bytes.chunks(1).collect::<Vec<_>>()).usage_uncertain);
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
