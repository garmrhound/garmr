//! Token usage reported by Anthropic, from JSON bodies and SSE streams.
//!
//! Budgets are charged from these counts, so the parser is built to never
//! under-count silently:
//! - `message_start` carries the input and cache counts; `message_delta`
//!   carries *cumulative* counts. Each field keeps the largest value seen:
//!   counts are never summed and never go down.
//! - Lines may end in `\n`, `\r\n` or `\r`, split across chunks anywhere.
//! - Anything that could hide tokens (an oversized or unparsable event, a
//!   count that is not a number) sets [`StreamSummary::usage_uncertain`](crate::usage::StreamSummary::usage_uncertain).
//! - Fields that change the price (`service_tier`, `inference_geo`, `speed`)
//!   are small enums. An unrecognised value, a wrong type, or a value that
//!   changes between events is `Unknown` and flagged.
//! - A response is also flagged if it lacks the input or output count or a
//!   valid model, if its cache breakdown disagrees with the total, or if a
//!   billable object holds a count this version doesn't know. A completed
//!   stream is flagged unless its last `message_delta` reports
//!   `output_tokens`: the count in `message_start` is provisional.
//! - Events named as irrelevant (`event: content_block_delta`, …) are skipped
//!   without being copied or parsed, which keeps the hot path cheap.

use serde::Deserialize;

use super::wire::{CacheCreationKeys, PairCounts, PairKeys, Scalar, ServerToolKeys};
use crate::provider::json::read_count;
use crate::{
    model_name,
    usage::{AnthropicUsage, Dimension, MessageSummary, Usage, UsageDetail},
};

/// Reads a Messages API response body.
#[must_use]
pub fn message_summary(body: &[u8]) -> MessageSummary {
    #[derive(Deserialize)]
    struct MessageBody {
        model: Option<Scalar>,
        // A `usage` of the wrong type fails the whole parse; that is
        // still caught, as "no usage" is uncertain.
        usage: Option<RawUsage>,
    }
    let Ok(body) = serde_json::from_slice::<MessageBody>(body) else {
        return MessageSummary {
            usage: None,
            response_model: None,
            usage_uncertain: true,
        };
    };
    let mut merger = Merger::default();
    let usage = body
        .usage
        .map(|raw| merger.usage(&raw, Usage::ANTHROPIC_ZERO));
    let response_model = merger.model(None, body.model.as_ref());
    let usage_uncertain = merger.finish(usage.as_ref(), response_model.as_deref());
    MessageSummary {
        usage,
        response_model,
        usage_uncertain,
    }
}

/// `usage` as it appears on the wire. Read leniently: a field of the wrong
/// type is flagged rather than failing the whole event, and unknown fields
/// are skipped without being kept.
#[derive(Deserialize)]
pub(super) struct RawUsage {
    input_tokens: Option<Scalar>,
    output_tokens: Option<Scalar>,
    cache_creation_input_tokens: Option<Scalar>,
    cache_read_input_tokens: Option<Scalar>,
    cache_creation: Option<PairCounts<CacheCreationKeys>>,
    server_tool_use: Option<PairCounts<ServerToolKeys>>,
    service_tier: Option<Scalar>,
    inference_geo: Option<Scalar>,
    speed: Option<Scalar>,
}

impl RawUsage {
    /// Whether this usage reports an output count at all (`null` is no
    /// report). A stream's final `message_delta` must, since its
    /// `message_start` count is not final.
    pub(super) fn reports_output(&self) -> bool {
        self.output_tokens.is_some()
    }
}

/// Merges one response's wire values (one JSON body, or every event of one
/// stream), remembering anything that makes the result uncertain. Read the
/// verdict with [`Merger::finish`].
#[derive(Debug, Default)]
pub(super) struct Merger {
    uncertain: bool,
    saw_input: bool,
    saw_output: bool,
    saw_cache_breakdown: bool,
}

impl Merger {
    /// `base` updated from `raw`: counts keep their maximum, dimensions keep
    /// their value unless contradicted.
    pub(super) fn usage(&mut self, raw: &RawUsage, base: Usage) -> Usage {
        self.saw_input |= raw.input_tokens.is_some();
        self.saw_output |= raw.output_tokens.is_some();
        self.saw_cache_breakdown |= raw.cache_creation.as_ref().is_some_and(|c| !c.not_object);
        let (five_minute, one_hour) = self.pair(raw.cache_creation.as_ref());
        let (web_search, web_fetch) = self.pair(raw.server_tool_use.as_ref());
        // This parser only ever builds Anthropic usage, so `base` has its detail.
        let detail = base.anthropic().copied().unwrap_or(AnthropicUsage::ZERO);
        Usage {
            input_tokens: self.count(raw.input_tokens.as_ref(), base.input_tokens),
            output_tokens: self.count(raw.output_tokens.as_ref(), base.output_tokens),
            cache_write_tokens: self.count(
                raw.cache_creation_input_tokens.as_ref(),
                base.cache_write_tokens,
            ),
            cache_read_tokens: self
                .count(raw.cache_read_input_tokens.as_ref(), base.cache_read_tokens),
            detail: UsageDetail::Anthropic(AnthropicUsage {
                cache_creation_5m_input_tokens: self
                    .count(five_minute, detail.cache_creation_5m_input_tokens),
                cache_creation_1h_input_tokens: self
                    .count(one_hour, detail.cache_creation_1h_input_tokens),
                web_search_requests: self.count(web_search, detail.web_search_requests),
                web_fetch_requests: self.count(web_fetch, detail.web_fetch_requests),
                service_tier: self.dimension(raw.service_tier.as_ref(), detail.service_tier),
                inference_geo: self.dimension(raw.inference_geo.as_ref(), detail.inference_geo),
                speed: self.dimension(raw.speed.as_ref(), detail.speed),
            }),
        }
    }

    /// The larger of `current` and the count in `value`. A fraction is
    /// rounded up; it and any non-count are flagged.
    fn count(&mut self, value: Option<&Scalar>, current: u64) -> u64 {
        let Some(value) = value else {
            return current;
        };
        match read_count(value) {
            Some((count, exact)) => {
                self.uncertain |= !exact;
                current.max(count)
            }
            None => self.flag(current),
        }
    }

    /// The two counts of a nested object, flagging a non-object or an
    /// unknown, possibly billable, key.
    fn pair<'a, K: PairKeys>(
        &mut self,
        value: Option<&'a PairCounts<K>>,
    ) -> (Option<&'a Scalar>, Option<&'a Scalar>) {
        let Some(counts) = value else {
            return (None, None);
        };
        if counts.not_object || counts.unknown_nonzero {
            self.uncertain = true;
        }
        (counts.first.as_ref(), counts.second.as_ref())
    }

    /// A pricing dimension. An unrecognised value, a wrong type, or a value
    /// that contradicts an earlier one gives `Unknown` and is flagged.
    fn dimension<T: Dimension>(&mut self, value: Option<&Scalar>, current: Option<T>) -> Option<T> {
        let Some(value) = value else {
            return current;
        };
        let seen = match value {
            Scalar::Text(text) => T::from_wire(text),
            _ => T::UNKNOWN,
        };
        let merged = match current {
            Some(known) if known != seen => T::UNKNOWN,
            _ => seen,
        };
        if merged == T::UNKNOWN {
            self.uncertain = true;
        }
        Some(merged)
    }

    /// The response model as an exact label. A different model later in the
    /// same response makes both untrustworthy: the result is invalid.
    pub(super) fn model(
        &mut self,
        current: Option<String>,
        value: Option<&Scalar>,
    ) -> Option<String> {
        let Some(value) = value else {
            return current;
        };
        let seen = match value {
            Scalar::Text(text) => model_name::exact_label(text),
            _ => model_name::INVALID_MODEL_LABEL.to_string(),
        };
        match current {
            Some(known) if known != seen => {
                Some(self.flag(model_name::INVALID_MODEL_LABEL.to_string()))
            }
            _ => Some(seen),
        }
    }

    /// Whether the merged response is uncertain: anything flagged on the way,
    /// or, when usage is present, a missing required count, a missing or
    /// invalid model, or a cache breakdown that disagrees with the total.
    pub(super) fn finish(&self, usage: Option<&Usage>, response_model: Option<&str>) -> bool {
        let Some(usage) = usage else {
            return true;
        };
        let model_valid =
            response_model.is_some_and(|model| model != model_name::INVALID_MODEL_LABEL);
        let breakdown_disagrees = self.saw_cache_breakdown
            && usage.anthropic().is_none_or(|detail| {
                detail
                    .cache_creation_5m_input_tokens
                    .saturating_add(detail.cache_creation_1h_input_tokens)
                    != usage.cache_write_tokens
            });
        self.uncertain || !self.saw_input || !self.saw_output || !model_valid || breakdown_disagrees
    }

    /// Records that something was wrong, passing `value` through.
    fn flag<T>(&mut self, value: T) -> T {
        self.uncertain = true;
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::{AnthropicUsage, InferenceGeo, ServiceTier, Speed, UsageDetail};

    // --- JSON (non-streaming) ---

    #[test]
    fn json_usage_reads_all_four_counts() {
        let body = br#"{"id":"msg_01","usage":{"input_tokens":3,"output_tokens":2,
            "cache_creation_input_tokens":5,"cache_read_input_tokens":7}}"#;

        let usage = message_summary(body).usage.unwrap();

        assert_eq!(
            usage,
            Usage {
                input_tokens: 3,
                output_tokens: 2,
                cache_write_tokens: 5,
                cache_read_tokens: 7,
                ..Usage::ANTHROPIC_ZERO
            }
        );
    }

    #[test]
    fn json_usage_treats_missing_and_null_cache_counts_as_zero() {
        let body =
            br#"{"usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":null}}"#;

        let usage = message_summary(body).usage.unwrap();

        assert_eq!(usage.cache_write_tokens, 0);
        assert_eq!(usage.cache_read_tokens, 0);
    }

    #[test]
    fn json_without_usage_gives_none() {
        for body in [
            &br#"{"type":"error"}"#[..],
            br#"{"usage":null}"#,
            b"not json",
        ] {
            assert_eq!(message_summary(body).usage, None);
        }
    }

    #[test]
    fn json_float_counts_are_still_counted() {
        let usage = message_summary(br#"{"usage":{"input_tokens":5.0}}"#)
            .usage
            .unwrap();

        assert_eq!(usage.input_tokens, 5);
    }

    /// The documented example response body, with a web search and fetch.
    const FULL_JSON: &[u8] = br#"{"id":"msg_01","type":"message","role":"assistant",
        "model":"claude-opus-5-5","content":[{"type":"text","text":"secret prompt echo"}],
        "usage":{"cache_creation":{"ephemeral_1h_input_tokens":2000,"ephemeral_5m_input_tokens":51},
        "cache_creation_input_tokens":2051,"cache_read_input_tokens":1800,"inference_geo":"global",
        "input_tokens":2095,"output_tokens":503,"output_tokens_details":{"thinking_tokens":100},
        "server_tool_use":{"web_fetch_requests":2,"web_search_requests":3},
        "service_tier":"priority","speed":"standard"}}"#;

    #[test]
    fn json_reads_cache_breakdown_server_tools_and_pricing_dimensions() {
        // Act
        let summary = message_summary(FULL_JSON);

        // Assert
        assert_eq!(
            summary.usage,
            Some(Usage {
                input_tokens: 2095,
                output_tokens: 503,
                cache_write_tokens: 2051,
                cache_read_tokens: 1800,
                detail: UsageDetail::Anthropic(AnthropicUsage {
                    cache_creation_5m_input_tokens: 51,
                    cache_creation_1h_input_tokens: 2000,
                    web_search_requests: 3,
                    web_fetch_requests: 2,
                    service_tier: Some(ServiceTier::Priority),
                    inference_geo: Some(InferenceGeo::Global),
                    speed: Some(Speed::Standard),
                }),
            })
        );
        assert_eq!(summary.response_model.as_deref(), Some("claude-opus-5-5"));
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn json_invalid_count_is_flagged_and_other_counts_kept() {
        // Arrange
        let body = br#"{"usage":{"input_tokens":"lots","output_tokens":3}}"#;

        // Act
        let summary = message_summary(body);

        // Assert
        assert_eq!(summary.usage.map(|usage| usage.output_tokens), Some(3));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn json_non_object_breakdowns_are_flagged_and_other_counts_kept() {
        // Arrange
        let body = br#"{"usage":{"input_tokens":4,"cache_creation":"5m","server_tool_use":[1]}}"#;

        // Act
        let summary = message_summary(body);

        // Assert
        assert_eq!(summary.usage.map(|usage| usage.input_tokens), Some(4));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn unrecognised_dimension_values_become_unknown_without_echoing_them() {
        // Arrange
        let body = br#"{"usage":{"input_tokens":1,"service_tier":"turbo",
            "inference_geo":"eu-secret-region","speed":"ludicrous"}}"#;

        // Act
        let usage = message_summary(body).usage.unwrap();

        // Assert
        assert_eq!(
            usage.anthropic().unwrap().service_tier,
            Some(ServiceTier::Unknown)
        );
        assert_eq!(
            usage.anthropic().unwrap().inference_geo,
            Some(InferenceGeo::Unknown)
        );
        assert_eq!(usage.anthropic().unwrap().speed, Some(Speed::Unknown));
        assert!(!format!("{usage:?}").contains("secret"));
        assert!(message_summary(body).usage_uncertain);
    }

    #[test]
    fn dimension_of_the_wrong_type_is_unknown_and_flagged() {
        // Arrange
        let body = br#"{"usage":{"input_tokens":1,"service_tier":7}}"#;

        // Act
        let summary = message_summary(body);

        // Assert
        assert_eq!(
            summary.usage.unwrap().anthropic().unwrap().service_tier,
            Some(ServiceTier::Unknown)
        );
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn missing_and_null_dimensions_stay_none() {
        // Arrange
        let body = br#"{"usage":{"input_tokens":1,"service_tier":null}}"#;

        // Act
        let usage = message_summary(body).usage.unwrap();

        // Assert
        assert_eq!(usage.anthropic().unwrap().service_tier, None);
        assert_eq!(usage.anthropic().unwrap().inference_geo, None);
        assert_eq!(usage.anthropic().unwrap().speed, None);
    }

    #[test]
    fn response_model_is_sanitised() {
        // Arrange
        let long = format!(r#"{{"model":"{}","usage":{{}}}}"#, "m".repeat(500));
        let cases: [(&[u8], Option<&str>); 4] = [
            (
                br#"{"model":"<script>alert(1)</script>","usage":{}}"#,
                Some("invalid"),
            ),
            (br#"{"model":42,"usage":{}}"#, Some("invalid")),
            (br#"{"usage":{}}"#, None),
            // Not cut: a cut name could match a cheaper model.
            (long.as_bytes(), Some("invalid")),
        ];

        for (body, expected) in cases {
            // Act
            let summary = message_summary(body);

            // Assert
            assert_eq!(summary.response_model.as_deref(), expected);
        }
    }

    fn uncertain(body: &[u8]) -> bool {
        message_summary(body).usage_uncertain
    }

    #[test]
    fn a_complete_body_is_not_uncertain() {
        assert!(!uncertain(FULL_JSON));
        assert!(!uncertain(
            br#"{"model":"claude-opus-5-5","usage":{"input_tokens":1,"output_tokens":2}}"#
        ));
    }

    #[test]
    fn missing_input_or_output_count_is_flagged() {
        // Arrange: the schema requires both; a 2xx body without one is broken.
        let cases: [&[u8]; 4] = [
            br#"{"model":"m","usage":{"output_tokens":3}}"#,
            br#"{"model":"m","usage":{"input_tokens":3}}"#,
            br#"{"model":"m","usage":{"input_tokens":3,"output_tokens":null}}"#,
            br#"{"model":"m","usage":{}}"#,
        ];

        for body in cases {
            // Act + Assert
            assert!(uncertain(body), "{}", String::from_utf8_lossy(body));
        }
    }

    #[test]
    fn body_without_usage_is_uncertain() {
        assert!(uncertain(br#"{"model":"m"}"#));
        assert!(uncertain(b"not json"));
    }

    #[test]
    fn missing_or_invalid_response_model_is_flagged() {
        // Arrange: pricing uses the response model, never the requested one.
        let cases: [&[u8]; 3] = [
            br#"{"usage":{"input_tokens":1,"output_tokens":2}}"#,
            br#"{"model":"bad model","usage":{"input_tokens":1,"output_tokens":2}}"#,
            br#"{"model":null,"usage":{"input_tokens":1,"output_tokens":2}}"#,
        ];

        for body in cases {
            // Act + Assert
            assert!(uncertain(body), "{}", String::from_utf8_lossy(body));
        }
    }

    #[test]
    fn overlong_response_model_is_invalid_rather_than_cut() {
        // Arrange: a cut name could match a real, cheaper model.
        let body = format!(
            r#"{{"model":"{}","usage":{{"input_tokens":1,"output_tokens":2}}}}"#,
            "m".repeat(crate::model_name::MAX_MODEL_LEN + 1)
        );

        // Act
        let summary = message_summary(body.as_bytes());

        // Assert
        assert_eq!(summary.response_model.as_deref(), Some("invalid"));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn cache_breakdown_that_disagrees_with_the_total_is_flagged() {
        // Arrange
        let body = br#"{"model":"m","usage":{"input_tokens":1,"output_tokens":1,
            "cache_creation_input_tokens":1000,
            "cache_creation":{"ephemeral_5m_input_tokens":900,"ephemeral_1h_input_tokens":0}}}"#;

        // Act + Assert
        assert!(uncertain(body));
    }

    #[test]
    fn unknown_nonzero_keys_in_billable_objects_are_flagged() {
        // Arrange: a server tool or cache duration this version doesn't know.
        let flagged: [&[u8]; 2] = [
            br#"{"model":"m","usage":{"input_tokens":1,"output_tokens":1,
                "server_tool_use":{"web_search_requests":1,"code_execution_requests":4}}}"#,
            br#"{"model":"m","usage":{"input_tokens":1,"output_tokens":1,
                "cache_creation":{"ephemeral_24h_input_tokens":9}}}"#,
        ];
        let not_flagged = br#"{"model":"m","usage":{"input_tokens":1,"output_tokens":1,
            "server_tool_use":{"web_search_requests":1,"code_execution_requests":0,"x":null}}}"#;

        // Act + Assert
        for body in flagged {
            assert!(uncertain(body), "{}", String::from_utf8_lossy(body));
        }
        assert!(!uncertain(not_flagged));
    }

    #[test]
    fn fractional_count_is_rounded_up_and_flagged() {
        // Arrange
        let body = br#"{"model":"m","usage":{"input_tokens":5.2,"output_tokens":1}}"#;

        // Act
        let summary = message_summary(body);

        // Assert
        assert_eq!(summary.usage.unwrap().input_tokens, 6);
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn a_count_too_large_for_u64_saturates_and_is_flagged() {
        // Arrange
        let body = br#"{"model":"m","usage":{"input_tokens":1e30,"output_tokens":1}}"#;

        // Act
        let summary = message_summary(body);

        // Assert
        assert_eq!(summary.usage.unwrap().input_tokens, u64::MAX);
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn huge_unknown_objects_are_skipped() {
        // Arrange: 200,000 unknown keys inside a billable object.
        let keys: Vec<String> = (0..200_000).map(|i| format!(r#""k{i}":0"#)).collect();
        let body = format!(
            r#"{{"model":"m","usage":{{"input_tokens":1,"output_tokens":1,"cache_creation":{{{}}},"input_tokens_x":{{"deep":[1,2,{{"a":"b"}}]}}}}}}"#,
            keys.join(",")
        );

        // Act
        let summary = message_summary(body.as_bytes());

        // Assert
        assert_eq!(summary.usage.map(|usage| usage.input_tokens), Some(1));
        assert!(!summary.usage_uncertain);
    }
}
