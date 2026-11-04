//! Token usage reported by Anthropic, from JSON bodies and SSE streams.
//!
//! Budgets are charged from these counts, so the parser is built to never
//! under-count silently:
//! - `message_start` carries the input and cache counts; `message_delta`
//!   carries *cumulative* counts. Each field keeps the largest value seen:
//!   counts are never summed and never go down.
//! - Lines may end in `\n`, `\r\n` or `\r`, split across chunks anywhere.
//! - Anything that could hide tokens (an oversized or unparsable event, a
//!   count that is not a number) sets [`StreamSummary::usage_uncertain`].
//! - Events named as irrelevant (`event: content_block_delta`, …) are skipped
//!   without being copied or parsed, which keeps the hot path cheap.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Longest line or event kept in memory; longer ones are skipped and flagged.
/// Usage events are a few hundred bytes, so this is generous.
pub const MAX_EVENT_BYTES: usize = 64 * 1024;

const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";
/// Events whose payload can matter for usage or for the stream's outcome.
const RELEVANT_EVENTS: [&[u8]; 4] = [
    b"message_start",
    b"message_delta",
    b"message_stop",
    b"error",
];

/// Token counts for one request. Missing or `null` fields count as 0.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Usage {
    /// Uncached input tokens.
    pub input_tokens: u64,
    /// Generated tokens.
    pub output_tokens: u64,
    /// Input tokens written to the prompt cache.
    pub cache_creation_input_tokens: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read_input_tokens: u64,
}

impl Usage {
    /// Reads `usage` from a non-streaming Messages API response body.
    /// `None` if the body is not JSON or carries no usage.
    #[must_use]
    pub fn from_message_json(body: &[u8]) -> Option<Usage> {
        #[derive(Deserialize)]
        struct MessageBody {
            usage: Option<RawUsage>,
        }
        let body: MessageBody = serde_json::from_slice(body).ok()?;
        body.usage.map(|raw| raw.merge_into(Usage::default()).usage)
    }
}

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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSummary {
    /// `None` if no usage-bearing event arrived.
    pub usage: Option<Usage>,
    pub outcome: StreamOutcome,
    /// Something was skipped or unreadable, so `usage` may be too low.
    pub usage_uncertain: bool,
}

/// `usage` as it appears on the wire. Counts are read leniently: a field
/// that is not a non-negative number is flagged rather than failing the event.
#[derive(Deserialize)]
struct RawUsage {
    input_tokens: Option<Value>,
    output_tokens: Option<Value>,
    cache_creation_input_tokens: Option<Value>,
    cache_read_input_tokens: Option<Value>,
}

struct Merged {
    usage: Usage,
    had_invalid_count: bool,
}

enum Count {
    Missing,
    Valid(u64),
    Invalid,
}

fn read_count(value: Option<&Value>) -> Count {
    match value {
        None | Some(Value::Null) => Count::Missing,
        Some(Value::Number(number)) => number
            .as_u64()
            .or_else(|| {
                // `as` saturates, so huge floats cannot wrap.
                number
                    .as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
            .map_or(Count::Invalid, Count::Valid),
        Some(_) => Count::Invalid,
    }
}

impl RawUsage {
    /// `base` updated with every valid count here; each field keeps its maximum.
    fn merge_into(&self, base: Usage) -> Merged {
        let mut had_invalid_count = false;
        let mut field = |value: &Option<Value>, current: u64| match read_count(value.as_ref()) {
            Count::Valid(count) => current.max(count),
            Count::Missing => current,
            Count::Invalid => {
                had_invalid_count = true;
                current
            }
        };
        let usage = Usage {
            input_tokens: field(&self.input_tokens, base.input_tokens),
            output_tokens: field(&self.output_tokens, base.output_tokens),
            cache_creation_input_tokens: field(
                &self.cache_creation_input_tokens,
                base.cache_creation_input_tokens,
            ),
            cache_read_input_tokens: field(
                &self.cache_read_input_tokens,
                base.cache_read_input_tokens,
            ),
        };
        Merged {
            usage,
            had_invalid_count,
        }
    }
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
        StreamSummary {
            usage: self.usage,
            outcome,
            usage_uncertain: self.uncertain,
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
        } else if let Some(name) = line.strip_prefix(b"event:") {
            if !RELEVANT_EVENTS.contains(&strip_leading_space(name)) {
                self.ignoring_event = true;
                self.data.clear();
            }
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
        let raw = match event.kind {
            EventType::MessageStart => event.message.and_then(|message| message.usage),
            EventType::MessageDelta => event.usage,
            EventType::MessageStop => {
                self.completed = true;
                None
            }
            EventType::Error => {
                self.saw_error = true;
                None
            }
            EventType::Other => None,
        };
        if let Some(raw) = raw {
            let merged = raw.merge_into(self.usage.unwrap_or_default());
            self.usage = Some(merged.usage);
            self.uncertain |= merged.had_invalid_count;
        }
    }
}

fn strip_leading_space(value: &[u8]) -> &[u8] {
    value.strip_prefix(b" ").unwrap_or(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPLETE: &str = include_str!("../tests/fixtures/stream_complete.sse");
    const ERROR_MIDWAY: &str = include_str!("../tests/fixtures/stream_error_midway.sse");
    const NO_USAGE: &str = include_str!("../tests/fixtures/stream_no_usage.sse");

    const COMPLETE_USAGE: Usage = Usage {
        input_tokens: 25,
        output_tokens: 15,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 10,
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

    // --- JSON (non-streaming) ---

    #[test]
    fn json_usage_reads_all_four_counts() {
        let body = br#"{"id":"msg_01","usage":{"input_tokens":3,"output_tokens":2,
            "cache_creation_input_tokens":5,"cache_read_input_tokens":7}}"#;

        let usage = Usage::from_message_json(body).unwrap();

        assert_eq!(
            usage,
            Usage {
                input_tokens: 3,
                output_tokens: 2,
                cache_creation_input_tokens: 5,
                cache_read_input_tokens: 7,
            }
        );
    }

    #[test]
    fn json_usage_treats_missing_and_null_cache_counts_as_zero() {
        let body =
            br#"{"usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":null}}"#;

        let usage = Usage::from_message_json(body).unwrap();

        assert_eq!(usage.cache_creation_input_tokens, 0);
        assert_eq!(usage.cache_read_input_tokens, 0);
    }

    #[test]
    fn json_without_usage_gives_none() {
        for body in [
            &br#"{"type":"error"}"#[..],
            br#"{"usage":null}"#,
            b"not json",
        ] {
            assert_eq!(Usage::from_message_json(body), None);
        }
    }

    #[test]
    fn json_float_counts_are_still_counted() {
        let usage = Usage::from_message_json(br#"{"usage":{"input_tokens":5.0}}"#).unwrap();

        assert_eq!(usage.input_tokens, 5);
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
}
