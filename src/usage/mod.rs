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
//! - Fields that change the price (`service_tier`, `inference_geo`, `speed`)
//!   are small enums. An unrecognised value, a wrong type, or a value that
//!   changes between events is `Unknown` and flagged.
//! - A response is also flagged if it lacks the input or output count or a
//!   valid model, if its cache breakdown disagrees with the total, or if a
//!   billable object holds a count this version doesn't know.
//! - Events named as irrelevant (`event: content_block_delta`, …) are skipped
//!   without being copied or parsed, which keeps the hot path cheap.

mod dimension;
mod sse;
mod wire;

use serde::{Deserialize, Serialize};

use crate::model_name;
use dimension::Dimension;
pub use dimension::{InferenceGeo, ServiceTier, Speed};
pub use sse::{SseUsageParser, StreamOutcome, StreamSummary};
use wire::{CacheCreationKeys, PairCounts, PairKeys, Scalar, ServerToolKeys};

/// Longest line or event kept in memory; longer ones are skipped and flagged.
/// Usage events are a few hundred bytes, so this is generous.
pub const MAX_EVENT_BYTES: usize = 64 * 1024;

/// What one request used, as Anthropic reported it. Missing or `null`
/// counts are 0; missing or `null` dimensions are `None`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Usage {
    /// Uncached input tokens.
    pub input_tokens: u64,
    /// Generated tokens, including thinking.
    pub output_tokens: u64,
    /// Input tokens written to the prompt cache (all durations).
    pub cache_creation_input_tokens: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read_input_tokens: u64,
    /// The part of `cache_creation_input_tokens` written for 5 minutes.
    pub cache_creation_5m_input_tokens: u64,
    /// The part of `cache_creation_input_tokens` written for 1 hour.
    pub cache_creation_1h_input_tokens: u64,
    /// Web searches run by the server tool.
    pub web_search_requests: u64,
    /// Web fetches run by the server tool.
    pub web_fetch_requests: u64,
    pub service_tier: Option<ServiceTier>,
    pub inference_geo: Option<InferenceGeo>,
    pub speed: Option<Speed>,
}

impl Usage {
    /// No usage at all; also the base for `Usage { .., ..Usage::ZERO }`.
    pub const ZERO: Self = Self {
        input_tokens: 0,
        output_tokens: 0,
        cache_creation_input_tokens: 0,
        cache_read_input_tokens: 0,
        cache_creation_5m_input_tokens: 0,
        cache_creation_1h_input_tokens: 0,
        web_search_requests: 0,
        web_fetch_requests: 0,
        service_tier: None,
        inference_geo: None,
        speed: None,
    };

    /// Every token billed: input, output, cache writes and cache reads.
    /// Excludes server-tool requests, which are billed per use.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_writes().total())
            .saturating_add(self.cache_read_input_tokens)
    }

    /// Cache writes split by duration, for pricing. The total is the larger
    /// of `cache_creation_input_tokens` and its breakdown; anything the
    /// breakdown doesn't explain (older API versions send none) is charged at
    /// the dearer 1-hour rate.
    #[must_use]
    pub fn cache_writes(&self) -> CacheWrites {
        let five_minute = self.cache_creation_5m_input_tokens;
        let listed = five_minute.saturating_add(self.cache_creation_1h_input_tokens);
        let total = self.cache_creation_input_tokens.max(listed);
        CacheWrites {
            five_minute,
            // total >= listed >= five_minute, so this cannot underflow.
            one_hour: total - five_minute,
        }
    }
}

/// Cache-write tokens to price at each duration's rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheWrites {
    pub five_minute: u64,
    pub one_hour: u64,
}

impl CacheWrites {
    #[must_use]
    pub fn total(self) -> u64 {
        self.five_minute.saturating_add(self.one_hour)
    }
}

/// What a non-streaming response used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageSummary {
    /// `None` if the body is not JSON or carries no usage.
    pub usage: Option<Usage>,
    /// The model Anthropic reports, as a [`model_name::exact_label`].
    pub response_model: Option<String>,
    /// Usage is missing, or something was unreadable, contradictory or
    /// incomplete, so it may be wrong. Pricing must charge the worst case.
    pub usage_uncertain: bool,
}

impl MessageSummary {
    /// Reads a Messages API response body.
    #[must_use]
    pub fn from_json(body: &[u8]) -> Self {
        #[derive(Deserialize)]
        struct MessageBody {
            model: Option<Scalar>,
            // A `usage` of the wrong type fails the whole parse; that is
            // still caught, as "no usage" is uncertain.
            usage: Option<RawUsage>,
        }
        let Ok(body) = serde_json::from_slice::<MessageBody>(body) else {
            return Self {
                usage: None,
                response_model: None,
                usage_uncertain: true,
            };
        };
        let mut merger = Merger::default();
        let usage = body.usage.map(|raw| merger.usage(&raw, Usage::ZERO));
        let response_model = merger.model(None, body.model.as_ref());
        let usage_uncertain = merger.finish(usage.as_ref(), response_model.as_deref());
        Self {
            usage,
            response_model,
            usage_uncertain,
        }
    }
}

/// `usage` as it appears on the wire. Read leniently: a field of the wrong
/// type is flagged rather than failing the whole event, and unknown fields
/// are skipped without being kept.
#[derive(Deserialize)]
struct RawUsage {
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

/// Merges one response's wire values (one JSON body, or every event of one
/// stream), remembering anything that makes the result uncertain. Read the
/// verdict with [`Merger::finish`].
#[derive(Debug, Default)]
struct Merger {
    uncertain: bool,
    saw_input: bool,
    saw_output: bool,
    saw_cache_breakdown: bool,
}

impl Merger {
    /// `base` updated from `raw`: counts keep their maximum, dimensions keep
    /// their value unless contradicted.
    fn usage(&mut self, raw: &RawUsage, base: Usage) -> Usage {
        self.saw_input |= raw.input_tokens.is_some();
        self.saw_output |= raw.output_tokens.is_some();
        self.saw_cache_breakdown |= raw.cache_creation.as_ref().is_some_and(|c| !c.not_object);
        let (five_minute, one_hour) = self.pair(raw.cache_creation.as_ref());
        let (web_search, web_fetch) = self.pair(raw.server_tool_use.as_ref());
        Usage {
            input_tokens: self.count(raw.input_tokens.as_ref(), base.input_tokens),
            output_tokens: self.count(raw.output_tokens.as_ref(), base.output_tokens),
            cache_creation_input_tokens: self.count(
                raw.cache_creation_input_tokens.as_ref(),
                base.cache_creation_input_tokens,
            ),
            cache_read_input_tokens: self.count(
                raw.cache_read_input_tokens.as_ref(),
                base.cache_read_input_tokens,
            ),
            cache_creation_5m_input_tokens: self
                .count(five_minute, base.cache_creation_5m_input_tokens),
            cache_creation_1h_input_tokens: self
                .count(one_hour, base.cache_creation_1h_input_tokens),
            web_search_requests: self.count(web_search, base.web_search_requests),
            web_fetch_requests: self.count(web_fetch, base.web_fetch_requests),
            service_tier: self.dimension(raw.service_tier.as_ref(), base.service_tier),
            inference_geo: self.dimension(raw.inference_geo.as_ref(), base.inference_geo),
            speed: self.dimension(raw.speed.as_ref(), base.speed),
        }
    }

    /// The larger of `current` and the count in `value`. A fraction is
    /// rounded up; it and any non-count are flagged.
    fn count(&mut self, value: Option<&Scalar>, current: u64) -> u64 {
        let Some(value) = value else {
            return current;
        };
        let Scalar::Number(number) = value else {
            return self.flag(current);
        };
        if let Some(count) = number.as_u64() {
            return current.max(count);
        }
        match number.as_f64().filter(|f| f.is_finite() && *f >= 0.0) {
            Some(f) => {
                if f.fract() != 0.0 {
                    self.uncertain = true;
                }
                // `as` saturates, so huge floats cannot wrap.
                current.max(f.ceil() as u64)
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
    fn model(&mut self, current: Option<String>, value: Option<&Scalar>) -> Option<String> {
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
    fn finish(&self, usage: Option<&Usage>, response_model: Option<&str>) -> bool {
        let Some(usage) = usage else {
            return true;
        };
        let model_valid =
            response_model.is_some_and(|model| model != model_name::INVALID_MODEL_LABEL);
        let breakdown_disagrees = self.saw_cache_breakdown
            && usage
                .cache_creation_5m_input_tokens
                .saturating_add(usage.cache_creation_1h_input_tokens)
                != usage.cache_creation_input_tokens;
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

    // --- JSON (non-streaming) ---

    #[test]
    fn json_usage_reads_all_four_counts() {
        let body = br#"{"id":"msg_01","usage":{"input_tokens":3,"output_tokens":2,
            "cache_creation_input_tokens":5,"cache_read_input_tokens":7}}"#;

        let usage = MessageSummary::from_json(body).usage.unwrap();

        assert_eq!(
            usage,
            Usage {
                input_tokens: 3,
                output_tokens: 2,
                cache_creation_input_tokens: 5,
                cache_read_input_tokens: 7,
                ..Usage::ZERO
            }
        );
    }

    #[test]
    fn json_usage_treats_missing_and_null_cache_counts_as_zero() {
        let body =
            br#"{"usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":null}}"#;

        let usage = MessageSummary::from_json(body).usage.unwrap();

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
            assert_eq!(MessageSummary::from_json(body).usage, None);
        }
    }

    #[test]
    fn json_float_counts_are_still_counted() {
        let usage = MessageSummary::from_json(br#"{"usage":{"input_tokens":5.0}}"#)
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
        let summary = MessageSummary::from_json(FULL_JSON);

        // Assert
        assert_eq!(
            summary.usage,
            Some(Usage {
                input_tokens: 2095,
                output_tokens: 503,
                cache_creation_input_tokens: 2051,
                cache_read_input_tokens: 1800,
                cache_creation_5m_input_tokens: 51,
                cache_creation_1h_input_tokens: 2000,
                web_search_requests: 3,
                web_fetch_requests: 2,
                service_tier: Some(ServiceTier::Priority),
                inference_geo: Some(InferenceGeo::Global),
                speed: Some(Speed::Standard),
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
        let summary = MessageSummary::from_json(body);

        // Assert
        assert_eq!(summary.usage.map(|usage| usage.output_tokens), Some(3));
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn json_non_object_breakdowns_are_flagged_and_other_counts_kept() {
        // Arrange
        let body = br#"{"usage":{"input_tokens":4,"cache_creation":"5m","server_tool_use":[1]}}"#;

        // Act
        let summary = MessageSummary::from_json(body);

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
        let usage = MessageSummary::from_json(body).usage.unwrap();

        // Assert
        assert_eq!(usage.service_tier, Some(ServiceTier::Unknown));
        assert_eq!(usage.inference_geo, Some(InferenceGeo::Unknown));
        assert_eq!(usage.speed, Some(Speed::Unknown));
        assert!(!format!("{usage:?}").contains("secret"));
        assert!(MessageSummary::from_json(body).usage_uncertain);
    }

    #[test]
    fn dimension_of_the_wrong_type_is_unknown_and_flagged() {
        // Arrange
        let body = br#"{"usage":{"input_tokens":1,"service_tier":7}}"#;

        // Act
        let summary = MessageSummary::from_json(body);

        // Assert
        assert_eq!(
            summary.usage.unwrap().service_tier,
            Some(ServiceTier::Unknown)
        );
        assert!(summary.usage_uncertain);
    }

    #[test]
    fn missing_and_null_dimensions_stay_none() {
        // Arrange
        let body = br#"{"usage":{"input_tokens":1,"service_tier":null}}"#;

        // Act
        let usage = MessageSummary::from_json(body).usage.unwrap();

        // Assert
        assert_eq!(usage.service_tier, None);
        assert_eq!(usage.inference_geo, None);
        assert_eq!(usage.speed, None);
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
            let summary = MessageSummary::from_json(body);

            // Assert
            assert_eq!(summary.response_model.as_deref(), expected);
        }
    }

    #[test]
    fn total_tokens_adds_the_four_meters_and_saturates() {
        // Arrange
        let usage = Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_creation_input_tokens: 3,
            cache_read_input_tokens: 4,
            // The breakdown is part of cache_creation_input_tokens, not extra.
            cache_creation_5m_input_tokens: 3,
            ..Usage::ZERO
        };
        let huge = Usage {
            input_tokens: u64::MAX,
            output_tokens: 1,
            ..Usage::ZERO
        };

        // Act + Assert
        assert_eq!(usage.total_tokens(), 10);
        assert_eq!(huge.total_tokens(), u64::MAX);
    }

    fn uncertain(body: &[u8]) -> bool {
        MessageSummary::from_json(body).usage_uncertain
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
        let cases: [&[u8]; 3] = [
            br#"{"model":"m","usage":{"output_tokens":3}}"#,
            br#"{"model":"m","usage":{"input_tokens":3}}"#,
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
        let summary = MessageSummary::from_json(body.as_bytes());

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
    fn cache_writes_charge_any_unexplained_remainder_at_the_one_hour_rate() {
        // Arrange: (total, 5m, 1h) -> (5m, 1h) to price.
        let cases = [
            (1000, 600, 400, (600, 400)),
            // No breakdown (older API versions): all at the dearer 1h rate.
            (1000, 0, 0, (0, 1000)),
            // Breakdown short of the total: the remainder goes to 1h.
            (1000, 900, 0, (900, 100)),
            // Breakdown above the total: the breakdown wins.
            (10, 600, 400, (600, 400)),
        ];

        for (total, five_minute, one_hour, expected) in cases {
            let usage = Usage {
                cache_creation_input_tokens: total,
                cache_creation_5m_input_tokens: five_minute,
                cache_creation_1h_input_tokens: one_hour,
                ..Usage::ZERO
            };

            // Act
            let writes = usage.cache_writes();

            // Assert
            assert_eq!((writes.five_minute, writes.one_hour), expected, "{total}");
        }
    }

    #[test]
    fn total_tokens_counts_the_larger_of_the_cache_total_and_its_breakdown() {
        // Arrange
        let usage = Usage {
            cache_creation_input_tokens: 10,
            cache_creation_5m_input_tokens: 600,
            cache_creation_1h_input_tokens: 400,
            ..Usage::ZERO
        };

        // Act + Assert
        assert_eq!(usage.total_tokens(), 1000);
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
        let summary = MessageSummary::from_json(body);

        // Assert
        assert_eq!(summary.usage.unwrap().input_tokens, 6);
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
        let summary = MessageSummary::from_json(body.as_bytes());

        // Assert
        assert_eq!(summary.usage.map(|usage| usage.input_tokens), Some(1));
        assert!(!summary.usage_uncertain);
    }

    #[test]
    fn zero_matches_default() {
        assert_eq!(Usage::ZERO, Usage::default());
    }
}
