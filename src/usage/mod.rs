//! Token usage as Garmr counts it: what one response used, whatever wire
//! format reported it. Each format's parser lives at its provider's edge
//! (Anthropic's in [`crate::provider::anthropic`]) and produces these types.

mod dimension;

use serde::Serialize;

pub(crate) use dimension::Dimension;
pub use dimension::{InferenceGeo, ServiceTier, Speed};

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
    /// The model Anthropic reports, as a [`crate::model_name::exact_label`].
    pub response_model: Option<String>,
    /// Usage is missing, or something was unreadable, contradictory or
    /// incomplete, so it may be wrong. Pricing must charge the worst case.
    pub usage_uncertain: bool,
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

/// What a stream used, produced by a stream parser such as
/// [`SseUsageParser::finish`](crate::provider::anthropic::SseUsageParser::finish).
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn zero_matches_default() {
        assert_eq!(Usage::ZERO, Usage::default());
    }
}
