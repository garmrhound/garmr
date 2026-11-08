//! Token usage reported by an OpenAI Chat Completions response, from a JSON
//! body ([`chat_summary`]); the stream parser ([`super::sse`]) reads its
//! usage chunk with the same rules.
//!
//! Budgets are charged from these counts, so the reader never under-counts
//! silently:
//! - Only what pricing needs is kept: `model`, `service_tier`, and from
//!   `usage` the two totals and the `cached_tokens`, `cache_write_tokens`,
//!   `audio_tokens` and `reasoning_tokens` details. Everything else (the
//!   choices, `timings`, other detail keys, which break the totals down
//!   further) is skipped without being built.
//! - Uncached input is `prompt_tokens − cached − written`, saturating. If
//!   cached and written tokens add up to more than `prompt_tokens`, or a
//!   detail is larger than its total, the report contradicts itself: the
//!   reported counts are kept (never a smaller one) and flagged.
//! - Output is `completion_tokens`, which already includes reasoning:
//!   `reasoning_tokens` goes in the detail only, never added again.
//! - `total_tokens`, when sent, must equal `prompt_tokens +
//!   completion_tokens`; any difference is flagged. A larger total (some
//!   servers report reasoning outside `completion_tokens`) is also metered
//!   as output, the safe side, and recorded as `unreported_output_tokens`.
//! - A missing `usage`, a missing total, a count that is not a number, a
//!   fraction (rounded up), a body that isn't valid JSON (or repeats a field
//!   it reads), and a missing or invalid model are all `usage_uncertain`.
//! - `service_tier` comes from the response only, never the request. A
//!   reported `fast` reads as `priority`; anything else unrecognised is
//!   `Unknown`, which pricing charges at the dearest reachable tier. It is
//!   not, alone, a reason to flag the counts.

use serde::Deserialize;

use crate::{
    model_name,
    provider::json::{Scalar, read_count},
    usage::{Dimension, MessageSummary, OpenAiServiceTier, OpenAiUsage, Usage, UsageDetail},
};

/// `usage` as it appears on the wire, read leniently: a count of the wrong
/// type is flagged rather than failing the body.
#[derive(Deserialize)]
pub(super) struct RawChatUsage {
    prompt_tokens: Option<Scalar>,
    completion_tokens: Option<Scalar>,
    total_tokens: Option<Scalar>,
    prompt_tokens_details: Option<PromptDetails>,
    completion_tokens_details: Option<CompletionDetails>,
}

/// `usage.prompt_tokens_details`: parts of `prompt_tokens`.
#[derive(Deserialize)]
struct PromptDetails {
    cached_tokens: Option<Scalar>,
    cache_write_tokens: Option<Scalar>,
    audio_tokens: Option<Scalar>,
}

/// `usage.completion_tokens_details`: parts of `completion_tokens`.
#[derive(Deserialize)]
struct CompletionDetails {
    reasoning_tokens: Option<Scalar>,
    audio_tokens: Option<Scalar>,
}

/// One usage report, as Garmr counts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReadUsage {
    /// The counts, with no tier yet (the caller adds the response's).
    pub usage: Usage,
    /// Something in this report was missing, unreadable or contradictory.
    pub uncertain: bool,
}

impl RawChatUsage {
    /// The counts in this report, with `service_tier` unset.
    pub(super) fn read(&self) -> ReadUsage {
        let mut counts = Counts::default();
        let prompt = counts.required(self.prompt_tokens.as_ref());
        let completion = counts.required(self.completion_tokens.as_ref());
        let prompt_details = self.prompt_tokens_details.as_ref();
        let cached = counts.optional(prompt_details.and_then(|d| d.cached_tokens.as_ref()));
        let written = counts.optional(prompt_details.and_then(|d| d.cache_write_tokens.as_ref()));
        let audio_input = counts.optional(prompt_details.and_then(|d| d.audio_tokens.as_ref()));
        let completion_details = self.completion_tokens_details.as_ref();
        let reasoning =
            counts.optional(completion_details.and_then(|d| d.reasoning_tokens.as_ref()));
        let audio_output =
            counts.optional(completion_details.and_then(|d| d.audio_tokens.as_ref()));
        let parts = prompt.saturating_add(completion);
        let total = self
            .total_tokens
            .as_ref()
            .map(|total| counts.optional(Some(total)));
        // Tokens the total reports beyond its parts are metered as output.
        let unreported = total.map_or(0, |total| total.saturating_sub(parts));
        let contradictory = cached.saturating_add(written) > prompt
            || audio_input > prompt
            || reasoning > completion
            || audio_output > completion
            || total.is_some_and(|total| total != parts);
        ReadUsage {
            usage: Usage {
                input_tokens: prompt.saturating_sub(cached).saturating_sub(written),
                output_tokens: completion.saturating_add(unreported),
                cache_write_tokens: written,
                cache_read_tokens: cached,
                detail: UsageDetail::OpenAi(OpenAiUsage {
                    reasoning_tokens: reasoning,
                    audio_input_tokens: audio_input,
                    audio_output_tokens: audio_output,
                    unreported_output_tokens: unreported,
                    service_tier: None,
                }),
            },
            uncertain: counts.uncertain || contradictory,
        }
    }
}

/// Reads counts, remembering whether any was missing or unreadable.
#[derive(Default)]
struct Counts {
    uncertain: bool,
}

impl Counts {
    /// A count the report must have.
    fn required(&mut self, value: Option<&Scalar>) -> u64 {
        if value.is_none() {
            self.uncertain = true;
        }
        self.optional(value)
    }

    /// A count that is 0 when missing or `null`.
    fn optional(&mut self, value: Option<&Scalar>) -> u64 {
        let Some(value) = value else {
            return 0;
        };
        match read_count(value) {
            Some((count, exact)) => {
                self.uncertain |= !exact;
                count
            }
            None => {
                self.uncertain = true;
                0
            }
        }
    }
}

/// The reported `service_tier`. `None` when missing or `null`; a value
/// that isn't a known tier name is `Unknown`.
pub(super) fn service_tier(value: Option<&Scalar>) -> Option<OpenAiServiceTier> {
    value.map(|value| match value {
        Scalar::Text(text) => OpenAiServiceTier::from_wire(text),
        _ => OpenAiServiceTier::Unknown,
    })
}

/// The reported model as an exact label (never cut: a cut name could match
/// a cheaper model); `invalid` if it isn't a string.
pub(super) fn response_model(value: Option<&Scalar>) -> Option<String> {
    value.map(|value| match value {
        Scalar::Text(text) => model_name::exact_label(text),
        _ => model_name::INVALID_MODEL_LABEL.to_string(),
    })
}

/// Whether pricing can trust the response model.
pub(super) fn is_valid_model(model: Option<&str>) -> bool {
    model.is_some_and(|model| model != model_name::INVALID_MODEL_LABEL)
}

/// `usage` with the response's tier in its detail.
pub(super) fn with_tier(usage: Usage, tier: Option<OpenAiServiceTier>) -> Usage {
    let detail = usage.openai().copied().unwrap_or(OpenAiUsage::ZERO);
    Usage {
        detail: UsageDetail::OpenAi(OpenAiUsage {
            service_tier: tier,
            ..detail
        }),
        ..usage
    }
}

/// Reads a Chat Completions response body (`chat.completion`).
#[must_use]
pub fn chat_summary(body: &[u8]) -> MessageSummary {
    #[derive(Deserialize)]
    struct ChatBody {
        model: Option<Scalar>,
        service_tier: Option<Scalar>,
        usage: Option<RawChatUsage>,
    }
    let Ok(body) = serde_json::from_slice::<ChatBody>(body) else {
        return MessageSummary {
            usage: None,
            response_model: None,
            usage_uncertain: true,
        };
    };
    let response_model = response_model(body.model.as_ref());
    let model_valid = is_valid_model(response_model.as_deref());
    let Some(raw) = body.usage else {
        return MessageSummary {
            usage: None,
            response_model,
            usage_uncertain: true,
        };
    };
    let read = raw.read();
    MessageSummary {
        usage: Some(with_tier(
            read.usage,
            service_tier(body.service_tier.as_ref()),
        )),
        response_model,
        usage_uncertain: read.uncertain || !model_valid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// OpenAI's documented example response (Chat Completions reference,
    /// "Response example", fetched 2026-11-08).
    const OPENAI_DOCS: &[u8] =
        include_bytes!("../../../tests/fixtures/openai_chat_completion.json");
    /// A live Ollama 0.40.15 response (`llama3.1:latest`, 2026-11-08).
    const OLLAMA_LIVE: &[u8] =
        include_bytes!("../../../tests/fixtures/ollama_chat_completion.json");

    fn body(usage: &str, tier: &str) -> String {
        format!(
            r#"{{"id":"chatcmpl-1","object":"chat.completion","model":"gpt-6-astra",
            "choices":[{{"index":0,"message":{{"role":"assistant","content":"secret answer"}}}}],
            "service_tier":{tier},"usage":{usage}}}"#
        )
    }

    fn summary(usage: &str) -> MessageSummary {
        chat_summary(body(usage, r#""default""#).as_bytes())
    }

    fn openai(input: u64, output: u64, written: u64, cached: u64, detail: OpenAiUsage) -> Usage {
        Usage {
            input_tokens: input,
            output_tokens: output,
            cache_write_tokens: written,
            cache_read_tokens: cached,
            detail: UsageDetail::OpenAi(detail),
        }
    }

    const DEFAULT_TIER: OpenAiUsage = OpenAiUsage {
        service_tier: Some(OpenAiServiceTier::Default),
        ..OpenAiUsage::ZERO
    };

    #[test]
    fn the_documented_example_is_read_exactly() {
        // Act
        let summary = chat_summary(OPENAI_DOCS);

        // Assert
        assert_eq!(summary.usage, Some(openai(19, 10, 0, 0, DEFAULT_TIER)));
        assert_eq!(summary.response_model.as_deref(), Some("gpt-6-astra"));
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn the_live_ollama_response_is_read_with_its_cached_tokens() {
        // Act: 12 prompt tokens, 11 of them cached; no tier.
        let summary = chat_summary(OLLAMA_LIVE);

        // Assert
        assert_eq!(summary.usage, Some(openai(1, 8, 0, 11, OpenAiUsage::ZERO)));
        assert_eq!(summary.response_model.as_deref(), Some("llama3.1:latest"));
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn plain_usage_is_input_and_output() {
        // Act
        let summary = summary(r#"{"prompt_tokens":19,"completion_tokens":10,"total_tokens":29}"#);

        // Assert
        assert_eq!(summary.usage, Some(openai(19, 10, 0, 0, DEFAULT_TIER)));
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn cached_tokens_come_out_of_the_uncached_input() {
        // Act
        let summary = summary(
            r#"{"prompt_tokens":2006,"completion_tokens":300,
            "prompt_tokens_details":{"cached_tokens":1920,"audio_tokens":0}}"#,
        );

        // Assert
        assert_eq!(summary.usage, Some(openai(86, 300, 0, 1920, DEFAULT_TIER)));
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn written_tokens_come_out_of_the_uncached_input_too() {
        // Act
        let summary = summary(
            r#"{"prompt_tokens":5000,"completion_tokens":1,
            "prompt_tokens_details":{"cached_tokens":1000,"cache_write_tokens":3000}}"#,
        );

        // Assert
        assert_eq!(
            summary.usage,
            Some(openai(1000, 1, 3000, 1000, DEFAULT_TIER))
        );
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn reasoning_is_recorded_but_never_added_to_the_output() {
        // Act
        let usage = summary(
            r#"{"prompt_tokens":10,"completion_tokens":500,
            "completion_tokens_details":{"reasoning_tokens":448,"accepted_prediction_tokens":0}}"#,
        )
        .usage
        .unwrap();

        // Assert
        assert_eq!(usage.output_tokens, 500);
        assert_eq!(usage.openai().unwrap().reasoning_tokens, 448);
        assert_eq!(usage.total_tokens(), 510);
    }

    #[test]
    fn audio_tokens_on_either_side_are_filled_in() {
        // Act
        let usage = summary(
            r#"{"prompt_tokens":100,"completion_tokens":50,
            "prompt_tokens_details":{"audio_tokens":40},
            "completion_tokens_details":{"audio_tokens":30}}"#,
        )
        .usage
        .unwrap();

        // Assert
        let detail = usage.openai().unwrap();
        assert_eq!(
            (detail.audio_input_tokens, detail.audio_output_tokens),
            (40, 30)
        );
        // Audio is part of the totals, not extra.
        assert_eq!((usage.input_tokens, usage.output_tokens), (100, 50));
    }

    #[test]
    fn missing_usage_or_a_missing_total_is_uncertain_never_zero() {
        // Arrange
        let cases = [
            body("null", r#""default""#),
            r#"{"model":"gpt-6-astra","choices":[]}"#.to_string(),
            body(r#"{"prompt_tokens":10}"#, "null"),
            body(r#"{"completion_tokens":10}"#, "null"),
            body("{}", "null"),
        ];

        for case in cases {
            // Act
            let summary = chat_summary(case.as_bytes());

            // Assert
            assert!(summary.usage_uncertain, "{case}");
        }
        assert_eq!(chat_summary(body("null", "null").as_bytes()).usage, None);
    }

    #[test]
    fn a_body_that_is_not_valid_is_uncertain() {
        // Arrange: not JSON, cut short, the wrong shape, a repeated usage.
        let cases: [&[u8]; 5] = [
            b"not json",
            b"",
            br#"{"model":"m","usage":{"prompt_tokens":1,"completion_tokens":1}"#,
            br#"{"model":"m","usage":[1,2]}"#,
            br#"{"model":"m","usage":{"prompt_tokens":1,"completion_tokens":1},"usage":null}"#,
        ];

        for case in cases {
            // Act
            let summary = chat_summary(case);

            // Assert
            assert_eq!(summary.usage, None, "{}", String::from_utf8_lossy(case));
            assert!(summary.usage_uncertain);
        }
    }

    #[test]
    fn cached_and_written_beyond_the_prompt_is_flagged_and_never_trimmed() {
        // Act
        let summary = summary(
            r#"{"prompt_tokens":100,"completion_tokens":1,
            "prompt_tokens_details":{"cached_tokens":80,"cache_write_tokens":50}}"#,
        );

        // Assert: no underflow, and the reported 130 input-side tokens stay.
        let usage = summary.usage.unwrap();
        assert_eq!(
            (
                usage.input_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens
            ),
            (0, 80, 50)
        );
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn a_detail_larger_than_its_total_is_flagged() {
        // Arrange
        let cases = [
            r#"{"prompt_tokens":10,"completion_tokens":5,"completion_tokens_details":{"reasoning_tokens":6}}"#,
            r#"{"prompt_tokens":10,"completion_tokens":5,"completion_tokens_details":{"audio_tokens":6}}"#,
            r#"{"prompt_tokens":10,"completion_tokens":5,"prompt_tokens_details":{"audio_tokens":11}}"#,
        ];

        for case in cases {
            // Act + Assert
            assert!(summary(case).usage_uncertain, "{case}");
        }
    }

    #[test]
    fn a_count_that_is_not_a_whole_number_is_flagged() {
        // Arrange: (usage, the prompt count kept)
        let cases = [
            (r#"{"prompt_tokens":"lots","completion_tokens":1}"#, 0),
            (r#"{"prompt_tokens":-3,"completion_tokens":1}"#, 0),
            (r#"{"prompt_tokens":4.2,"completion_tokens":1}"#, 5),
            (
                r#"{"prompt_tokens":4,"completion_tokens":1,"prompt_tokens_details":{"cached_tokens":"2"}}"#,
                4,
            ),
        ];

        for (case, input) in cases {
            // Act
            let summary = summary(case);

            // Assert
            assert_eq!(summary.usage.unwrap().input_tokens, input, "{case}");
            assert!(summary.usage_uncertain, "{case}");
        }
    }

    #[test]
    fn null_details_and_unknown_detail_keys_are_fine() {
        // Act
        let summary = summary(
            r#"{"prompt_tokens":3,"completion_tokens":2,"prompt_tokens_details":null,
            "completion_tokens_details":{"text_tokens":2,"rejected_prediction_tokens":0,
            "reasoning_tokens":null,"future":{"x":[1]}}}"#,
        );

        // Assert
        assert_eq!(summary.usage, Some(openai(3, 2, 0, 0, DEFAULT_TIER)));
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn the_tier_is_read_from_the_response_and_fast_is_priority() {
        // Arrange: (service_tier, expected)
        let cases = [
            (r#""default""#, Some(OpenAiServiceTier::Default)),
            (r#""flex""#, Some(OpenAiServiceTier::Flex)),
            (r#""priority""#, Some(OpenAiServiceTier::Priority)),
            (r#""fast""#, Some(OpenAiServiceTier::Priority)),
            (r#""ultrafast""#, Some(OpenAiServiceTier::Ultrafast)),
            (r#""scale""#, Some(OpenAiServiceTier::Unknown)),
            (r#""turbo-secret""#, Some(OpenAiServiceTier::Unknown)),
            ("7", Some(OpenAiServiceTier::Unknown)),
            ("null", None),
        ];
        let usage = r#"{"prompt_tokens":1,"completion_tokens":1}"#;

        for (tier, expected) in cases {
            // Act
            let summary = chat_summary(body(usage, tier).as_bytes());

            // Assert
            let read = summary.usage.unwrap();
            assert_eq!(read.openai().unwrap().service_tier, expected, "{tier}");
            assert!(!format!("{read:?}").contains("secret"));
            // Pricing flags an unknown tier; the counts themselves are sound.
            assert!(!summary.usage_uncertain, "{tier}");
        }
    }

    #[test]
    fn a_missing_or_invalid_response_model_is_flagged() {
        // Arrange
        let usage = r#""usage":{"prompt_tokens":1,"completion_tokens":1}"#;
        let long = "m".repeat(model_name::MAX_MODEL_LEN + 1);
        let cases = [
            (format!("{{{usage}}}"), None),
            (format!(r#"{{"model":null,{usage}}}"#), None),
            (
                format!(r#"{{"model":"bad model",{usage}}}"#),
                Some("invalid"),
            ),
            (format!(r#"{{"model":42,{usage}}}"#), Some("invalid")),
            // Not cut: a cut name could match a cheaper model.
            (format!(r#"{{"model":"{long}",{usage}}}"#), Some("invalid")),
        ];

        for (case, model) in cases {
            // Act
            let summary = chat_summary(case.as_bytes());

            // Assert
            assert_eq!(summary.response_model.as_deref(), model, "{case}");
            assert!(summary.usage_uncertain, "{case}");
        }
    }

    #[test]
    fn total_tokens_equal_to_prompt_plus_completion_or_absent_is_fine() {
        for usage in [
            r#"{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}"#,
            r#"{"prompt_tokens":10,"completion_tokens":5}"#,
            r#"{"prompt_tokens":10,"completion_tokens":5,"total_tokens":null}"#,
        ] {
            // Act
            let summary = summary(usage);

            // Assert
            assert_eq!(
                summary.usage,
                Some(openai(10, 5, 0, 0, DEFAULT_TIER)),
                "{usage}"
            );
            assert!(!summary.usage_uncertain, "{usage}");
        }
    }

    #[test]
    fn total_tokens_above_prompt_plus_completion_is_metered_as_output_and_flagged() {
        // Arrange: a server reporting reasoning outside `completion_tokens`.
        let usage = r#"{"prompt_tokens":10,"completion_tokens":5,"total_tokens":40}"#;

        // Act
        let summary = summary(usage);

        // Assert
        let read = summary.usage.unwrap();
        assert_eq!(read.output_tokens, 30);
        assert_eq!(read.openai().unwrap().unreported_output_tokens, 25);
        assert_eq!(read.total_tokens(), 40);
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn total_tokens_below_prompt_plus_completion_is_flagged_and_nothing_lowered() {
        // Act
        let summary = summary(r#"{"prompt_tokens":10,"completion_tokens":5,"total_tokens":12}"#);

        // Assert
        assert_eq!(summary.usage, Some(openai(10, 5, 0, 0, DEFAULT_TIER)));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn a_count_too_large_for_u64_saturates_and_is_flagged() {
        // Act
        let summary = summary(r#"{"prompt_tokens":1e30,"completion_tokens":1}"#);

        // Assert
        assert_eq!(summary.usage.unwrap().input_tokens, u64::MAX);
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn huge_choices_are_skipped_without_being_kept() {
        // Arrange: a 4 MiB answer and 100,000 unknown keys.
        let keys: Vec<String> = (0..100_000).map(|i| format!(r#""k{i}":0"#)).collect();
        let text = "x".repeat(4 * 1024 * 1024);
        let body = format!(
            r#"{{"choices":[{{"message":{{"content":"{text}"}}}}],{},"model":"m",
            "usage":{{"prompt_tokens":1,"completion_tokens":2}}}}"#,
            keys.join(",")
        );

        // Act
        let summary = chat_summary(body.as_bytes());

        // Assert
        assert_eq!(summary.usage.map(|usage| usage.output_tokens), Some(2));
        assert!(!summary.usage_uncertain);
    }
}
