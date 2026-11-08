//! Tests for [`super::sse::ChatSseParser`].

use super::sse::ChatSseParser;
use crate::{
    provider::sse::MAX_EVENT_BYTES,
    usage::{OpenAiServiceTier, OpenAiUsage, StreamOutcome, StreamSummary, Usage, UsageDetail},
};

/// OpenAI's documented chunks (Chat Completions streaming reference,
/// fetched 2026-11-08), each with the documented `"usage": null`, then the
/// documented final usage chunk (`choices: []`) with the reference
/// example's counts, then `[DONE]`.
const OPENAI_DOCS: &str = include_str!("../../../tests/fixtures/openai_chat_stream.sse");
/// Live Ollama 0.40.15 (`llama3.1:latest`, 2026-11-08), with
/// `stream_options.include_usage: true`.
const OLLAMA_USAGE: &str = include_str!("../../../tests/fixtures/ollama_chat_stream_usage.sse");
/// The same, without `stream_options`: no usage chunk at all.
const OLLAMA_NO_USAGE: &str =
    include_str!("../../../tests/fixtures/ollama_chat_stream_no_usage.sse");

const MODEL: &str = r#""model":"gpt-6-astra""#;

fn summarize(chunks: &[&[u8]]) -> StreamSummary {
    let mut parser = ChatSseParser::new();
    for chunk in chunks {
        parser.feed(chunk);
    }
    parser.finish()
}

fn summarize_str(stream: &str) -> StreamSummary {
    summarize(&[stream.as_bytes()])
}

fn event(json: &str) -> String {
    format!("data: {json}\n\n")
}

fn content_chunk() -> String {
    event(&format!(
        r#"{{"object":"chat.completion.chunk",{MODEL},"choices":[{{"index":0,"delta":{{"content":"secret"}}}}],"usage":null}}"#
    ))
}

fn usage_chunk(prompt: u64, completion: u64) -> String {
    event(&format!(
        r#"{{"object":"chat.completion.chunk",{MODEL},"choices":[],"usage":{{"prompt_tokens":{prompt},"completion_tokens":{completion}}}}}"#
    ))
}

const DONE: &str = "data: [DONE]\n\n";

fn plain(input: u64, output: u64) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        ..Usage::OPENAI_ZERO
    }
}

fn docs_usage() -> Usage {
    Usage {
        detail: UsageDetail::OpenAi(OpenAiUsage {
            service_tier: Some(OpenAiServiceTier::Default),
            ..OpenAiUsage::ZERO
        }),
        ..plain(19, 10)
    }
}

/// Asserts that `stream` gives `expected`, completed and certain, however
/// it is split into two reads, and fed a byte at a time.
fn assert_under_any_split(stream: &str, expected: Usage) {
    let bytes = stream.as_bytes();
    for split in 0..=bytes.len() {
        let summary = summarize(&[&bytes[..split], &bytes[split..]]);
        assert_eq!(summary.usage, Some(expected), "split at {split}");
        assert_eq!(
            summary.outcome,
            StreamOutcome::Completed,
            "split at {split}"
        );
        assert!(!summary.usage_uncertain, "split at {split}");
    }
    let one_byte_chunks: Vec<&[u8]> = bytes.chunks(1).collect();
    assert_eq!(summarize(&one_byte_chunks).usage, Some(expected));
}

// --- Fixtures ---

#[test]
fn the_documented_stream_is_read_under_any_split() {
    assert_under_any_split(OPENAI_DOCS, docs_usage());
    assert_eq!(
        summarize_str(OPENAI_DOCS).response_model.as_deref(),
        Some("gpt-6-astra")
    );
}

#[test]
fn the_live_ollama_stream_with_usage_is_read_under_any_split() {
    // Act + Assert: 12 prompt tokens, none cached, 8 completion tokens.
    assert_under_any_split(OLLAMA_USAGE, plain(12, 8));
    assert_eq!(
        summarize_str(OLLAMA_USAGE).response_model.as_deref(),
        Some("llama3.1:latest")
    );
}

#[test]
fn the_live_ollama_stream_without_usage_is_uncertain() {
    // Act
    let summary = summarize_str(OLLAMA_NO_USAGE);

    // Assert: `[DONE]` arrived, but nothing says what it used.
    assert_eq!(summary.usage, None);
    assert_eq!(summary.outcome, StreamOutcome::Completed);
    assert!(summary.usage_uncertain);
}

#[test]
fn crlf_line_endings_are_read() {
    assert_under_any_split(&OPENAI_DOCS.replace('\n', "\r\n"), docs_usage());
    assert_under_any_split(&OLLAMA_USAGE.replace('\n', "\r"), plain(12, 8));
}

// --- Usage semantics ---

#[test]
fn null_usage_on_earlier_chunks_is_ignored() {
    // Arrange
    let stream = [
        content_chunk(),
        content_chunk(),
        usage_chunk(7, 3),
        DONE.into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.usage, Some(plain(7, 3)));
    assert!(!summary.usage_uncertain);
}

#[test]
fn a_stream_with_no_usage_chunk_is_uncertain() {
    // Arrange
    let stream = [content_chunk(), DONE.into()].concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.usage, None);
    assert!(summary.usage_uncertain);
}

#[test]
fn a_stream_cut_off_before_done_is_truncated_and_uncertain() {
    // Arrange: cut before `[DONE]`, and cut inside the usage line.
    let full = [content_chunk(), usage_chunk(7, 3), DONE.into()].concat();
    let before_done = full.find("data: [DONE]").unwrap();
    let mid_usage = full.find(r#""usage":{"#).unwrap();

    for cut in [before_done, mid_usage] {
        // Act
        let summary = summarize(&[&full.as_bytes()[..cut]]);

        // Assert
        assert_eq!(summary.outcome, StreamOutcome::Truncated, "cut at {cut}");
        assert!(summary.usage_uncertain, "cut at {cut}");
    }
    // The usage chunk arrived whole before the cut, so it is kept.
    assert_eq!(
        summarize(&[&full.as_bytes()[..before_done]]).usage,
        Some(plain(7, 3))
    );
    // A half usage line is no usage.
    assert_eq!(summarize(&[&full.as_bytes()[..mid_usage]]).usage, None);
}

#[test]
fn an_error_event_after_the_200_is_errored_and_uncertain() {
    // Arrange
    let stream = [
        content_chunk(),
        event(r#"{"error":{"message":"The server had an error","type":"server_error","param":null,"code":null}}"#),
        DONE.into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.outcome, StreamOutcome::Errored);
    assert!(summary.usage_uncertain);
}

#[test]
fn a_null_error_field_is_not_an_error() {
    // Arrange
    let stream = [
        event(&format!(
            r#"{{{MODEL},"choices":[],"error":null,"usage":{{"prompt_tokens":1,"completion_tokens":1}}}}"#
        )),
        DONE.into(),
    ]
    .concat();

    // Act + Assert
    assert_eq!(summarize_str(&stream).outcome, StreamOutcome::Completed);
}

#[test]
fn usage_split_across_reads_mid_line_is_read_whole() {
    // Arrange: the usage line split in three, inside its numbers.
    let stream = [content_chunk(), usage_chunk(1234, 567), DONE.into()].concat();
    let at = stream.find("1234").unwrap() + 2;
    let bytes = stream.as_bytes();

    // Act
    let summary = summarize(&[&bytes[..at], &bytes[at..at + 30], &bytes[at + 30..]]);

    // Assert
    assert_eq!(summary.usage, Some(plain(1234, 567)));
    assert!(!summary.usage_uncertain);
}

#[test]
fn of_two_usage_chunks_the_later_is_taken() {
    // Arrange
    let stream = [usage_chunk(10, 5), usage_chunk(10, 9), DONE.into()].concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.usage, Some(plain(10, 9)));
    assert!(!summary.usage_uncertain);
}

#[test]
fn a_later_usage_lower_than_an_earlier_one_never_lowers_a_count_and_is_flagged() {
    // Arrange
    let stream = [usage_chunk(10, 50), usage_chunk(12, 3), DONE.into()].concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.usage, Some(plain(12, 50)));
    assert!(summary.usage_uncertain);
}

#[test]
fn plain_content_after_done_is_ignored_and_not_flagged() {
    // Arrange: content chunks, a model change and a comment after `[DONE]`.
    let stream = [
        usage_chunk(7, 3),
        DONE.into(),
        content_chunk(),
        event(r#"{"model":"other-model","choices":[],"usage":null,"error":null}"#),
        ": keep-alive\n\n".into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.usage, Some(plain(7, 3)));
    assert_eq!(summary.response_model.as_deref(), Some("gpt-6-astra"));
    assert_eq!(summary.outcome, StreamOutcome::Completed);
    assert!(!summary.usage_uncertain);
}

#[test]
fn usage_after_done_is_merged_by_max_and_flagged() {
    // Arrange
    let stream = [usage_chunk(7, 3), DONE.into(), usage_chunk(5, 300)].concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.usage, Some(plain(7, 300)));
    assert!(summary.usage_uncertain);
}

#[test]
fn an_error_after_done_is_flagged() {
    // Arrange: an `error` object, and an event typed `error`.
    let cases = [
        event(r#"{"error":{"message":"late"}}"#),
        event(r#"{"type":"error","message":"late"}"#),
    ];

    for late in cases {
        // Act
        let summary = summarize_str(&[usage_chunk(7, 3), DONE.into(), late.clone()].concat());

        // Assert
        assert_eq!(summary.usage, Some(plain(7, 3)), "{late}");
        assert!(summary.usage_uncertain, "{late}");
    }
}

#[test]
fn an_unreadable_event_after_done_is_flagged() {
    // Arrange: it could have carried usage.
    let cases = [
        "data: {not json\n\n".to_string(),
        format!("data: {}\n\n", "x".repeat(MAX_EVENT_BYTES + 1)),
    ];

    for late in cases {
        // Act
        let summary = summarize_str(&[usage_chunk(7, 3), DONE.into(), late].concat());

        // Assert
        assert_eq!(summary.outcome, StreamOutcome::Completed);
        assert!(summary.usage_uncertain);
    }
}

#[test]
fn an_event_typed_error_is_errored() {
    // Arrange
    let stream = [
        content_chunk(),
        event(r#"{"type":"error","error":null,"message":"overloaded"}"#),
        usage_chunk(7, 3),
        DONE.into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.outcome, StreamOutcome::Errored);
    assert!(summary.usage_uncertain);
}

#[test]
fn a_usage_chunk_whose_total_exceeds_its_parts_meters_the_excess_as_output() {
    // Arrange
    let stream = [
        event(&format!(
            r#"{{{MODEL},"choices":[],"usage":{{"prompt_tokens":10,"completion_tokens":5,"total_tokens":40}}}}"#
        )),
        DONE.into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    let usage = summary.usage.unwrap();
    assert_eq!(usage.output_tokens, 30);
    assert_eq!(usage.openai().unwrap().unreported_output_tokens, 25);
    assert!(summary.usage_uncertain);
}

#[test]
fn an_oversized_event_is_skipped_and_flagged() {
    // Arrange: an oversized line spanning reads, then a clean stream.
    let mut parser = ChatSseParser::new();
    parser.feed(b"data: ");
    for _ in 0..(MAX_EVENT_BYTES / 1024 + 1) {
        parser.feed(&[b'x'; 1024]);
    }
    parser.feed(b"\n\n");
    parser.feed([usage_chunk(7, 3), DONE.into()].concat().as_bytes());

    // Act
    let summary = parser.finish();

    // Assert
    assert_eq!(summary.usage, Some(plain(7, 3)));
    assert!(summary.usage_uncertain);
}

#[test]
fn an_event_that_is_not_json_is_flagged() {
    // Arrange
    let stream = ["data: {not json\n\n".into(), usage_chunk(7, 3), DONE.into()].concat();

    // Act + Assert
    assert!(summarize_str(&stream).usage_uncertain);
}

#[test]
fn comments_blank_lines_and_a_missing_final_blank_line_are_fine() {
    // Arrange: a keep-alive comment, extra blank lines, `[DONE]` unterminated.
    let stream = [
        ": keep-alive\n\n\n".into(),
        content_chunk(),
        usage_chunk(7, 3),
        "data: [DONE]".into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.usage, Some(plain(7, 3)));
    assert_eq!(summary.outcome, StreamOutcome::Completed);
    assert!(!summary.usage_uncertain);
}

// --- Model and tier ---

#[test]
fn the_tier_comes_from_the_chunks_and_fast_reads_as_priority() {
    // Arrange: the tier on the content chunk only.
    let stream = [
        event(&format!(
            r#"{{{MODEL},"service_tier":"fast","choices":[],"usage":null}}"#
        )),
        usage_chunk(7, 3),
        DONE.into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    let usage = summary.usage.unwrap();
    assert_eq!(
        usage.openai().unwrap().service_tier,
        Some(OpenAiServiceTier::Priority)
    );
    assert!(!summary.usage_uncertain);
}

#[test]
fn a_tier_that_changes_between_chunks_is_unknown_and_flagged() {
    // Arrange
    let stream = [
        event(&format!(r#"{{{MODEL},"service_tier":"flex","usage":null}}"#)),
        event(&format!(
            r#"{{{MODEL},"service_tier":"default","choices":[],"usage":{{"prompt_tokens":1,"completion_tokens":1}}}}"#
        )),
        DONE.into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(
        summary.usage.unwrap().openai().unwrap().service_tier,
        Some(OpenAiServiceTier::Unknown)
    );
    assert!(summary.usage_uncertain);
}

#[test]
fn a_model_that_changes_between_chunks_is_invalid_and_flagged() {
    // Arrange
    let stream = [
        event(r#"{"model":"gpt-6-luna","usage":null}"#),
        usage_chunk(7, 3),
        DONE.into(),
    ]
    .concat();

    // Act
    let summary = summarize_str(&stream);

    // Assert
    assert_eq!(summary.response_model.as_deref(), Some("invalid"));
    assert!(summary.usage_uncertain);
}

#[test]
fn a_missing_or_malformed_model_is_flagged() {
    // Arrange
    let usage = r#""choices":[],"usage":{"prompt_tokens":1,"completion_tokens":1}"#;
    let cases = [
        (format!("{{{usage}}}"), None),
        (
            format!(r#"{{"model":"bad model\n",{usage}}}"#),
            Some("invalid"),
        ),
    ];

    for (chunk, model) in cases {
        // Act
        let summary = summarize_str(&[event(&chunk), DONE.into()].concat());

        // Assert
        assert_eq!(summary.response_model.as_deref(), model, "{chunk}");
        assert!(summary.usage_uncertain, "{chunk}");
    }
}

#[test]
fn an_unsound_usage_chunk_is_flagged() {
    // Arrange: more cached than prompted; a missing total.
    let cases = [
        r#"{"prompt_tokens":10,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":11}}"#,
        r#"{"completion_tokens":1}"#,
    ];

    for usage in cases {
        // Act
        let stream = [
            event(&format!(r#"{{{MODEL},"choices":[],"usage":{usage}}}"#)),
            DONE.into(),
        ]
        .concat();
        let summary = summarize_str(&stream);

        // Assert
        assert!(summary.usage_uncertain, "{usage}");
    }
}
