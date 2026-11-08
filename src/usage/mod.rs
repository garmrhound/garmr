//! Token usage as Garmr counts it: what one response used, whatever wire
//! format reported it. Each format's parser lives at its provider's edge
//! (Anthropic's in [`crate::provider::anthropic`]) and produces these types.

mod dimension;

pub(crate) use dimension::Dimension;
pub use dimension::{InferenceGeo, OpenAiServiceTier, ServiceTier, Speed};

/// What one request used, whatever wire format reported it: the counts
/// every provider has, plus what only its format reports ([`UsageDetail`]).
/// Missing or `null` counts are 0; missing or `null` dimensions are `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// Uncached input tokens.
    pub input_tokens: u64,
    /// Generated tokens, including thinking.
    pub output_tokens: u64,
    /// Input tokens written to the prompt cache, as reported (all
    /// durations). [`Usage::cache_writes`] is what pricing counts.
    pub cache_write_tokens: u64,
    /// Input tokens read from the prompt cache.
    pub cache_read_tokens: u64,
    /// What only this response's wire format reports.
    pub detail: UsageDetail,
}

impl Usage {
    /// No usage at all, in Anthropic's shape; also the base for
    /// `Usage { .., ..Usage::ANTHROPIC_ZERO }`.
    pub const ANTHROPIC_ZERO: Self = Self {
        input_tokens: 0,
        output_tokens: 0,
        cache_write_tokens: 0,
        cache_read_tokens: 0,
        detail: UsageDetail::Anthropic(AnthropicUsage::ZERO),
    };

    /// No usage at all, in OpenAI Chat's shape.
    pub const OPENAI_ZERO: Self = Self {
        input_tokens: 0,
        output_tokens: 0,
        cache_write_tokens: 0,
        cache_read_tokens: 0,
        detail: UsageDetail::OpenAi(OpenAiUsage::ZERO),
    };

    /// The Anthropic detail, if Anthropic reported this usage.
    #[must_use]
    pub fn anthropic(&self) -> Option<&AnthropicUsage> {
        match &self.detail {
            UsageDetail::Anthropic(detail) => Some(detail),
            UsageDetail::OpenAi(_) => None,
        }
    }

    /// The OpenAI Chat detail, if an OpenAI-format provider reported this
    /// usage.
    #[must_use]
    pub fn openai(&self) -> Option<&OpenAiUsage> {
        match &self.detail {
            UsageDetail::OpenAi(detail) => Some(detail),
            UsageDetail::Anthropic(_) => None,
        }
    }

    /// Every token billed: input, output, cache writes and cache reads.
    /// Excludes server-tool requests, which are billed per use.
    #[must_use]
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_writes().total())
            .saturating_add(self.cache_read_tokens)
    }

    /// Cache writes split by duration, for pricing. For Anthropic, the total
    /// is the larger of `cache_write_tokens` and its breakdown; anything the
    /// breakdown doesn't explain (older API versions send none) is charged at
    /// the dearer 1-hour rate. OpenAI Chat writes have one duration and no
    /// split: they are all in `five_minute`, the first (and only) bucket its
    /// pricing reads.
    #[must_use]
    pub fn cache_writes(&self) -> CacheWrites {
        match &self.detail {
            UsageDetail::Anthropic(detail) => {
                let five_minute = detail.cache_creation_5m_input_tokens;
                let listed = five_minute.saturating_add(detail.cache_creation_1h_input_tokens);
                let total = self.cache_write_tokens.max(listed);
                CacheWrites {
                    five_minute,
                    // total >= listed >= five_minute, so this cannot underflow.
                    one_hour: total - five_minute,
                }
            }
            UsageDetail::OpenAi(_) => CacheWrites {
                five_minute: self.cache_write_tokens,
                one_hour: 0,
            },
        }
    }
}

/// What only one wire format reports. Pricing matches on it, so a format
/// is never priced by another's rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageDetail {
    /// Anthropic Messages.
    Anthropic(AnthropicUsage),
    /// OpenAI Chat Completions, from OpenAI or a compatible server.
    OpenAi(OpenAiUsage),
}

/// What Anthropic reports beyond the common counts: the cache-write split,
/// server-tool uses, and the dimensions that scale its prices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnthropicUsage {
    /// The part of `cache_write_tokens` written for 5 minutes.
    pub cache_creation_5m_input_tokens: u64,
    /// The part of `cache_write_tokens` written for 1 hour.
    pub cache_creation_1h_input_tokens: u64,
    /// Web searches run by the server tool.
    pub web_search_requests: u64,
    /// Web fetches run by the server tool.
    pub web_fetch_requests: u64,
    pub service_tier: Option<ServiceTier>,
    pub inference_geo: Option<InferenceGeo>,
    pub speed: Option<Speed>,
}

impl AnthropicUsage {
    /// Nothing reported beyond the common counts.
    pub const ZERO: Self = Self {
        cache_creation_5m_input_tokens: 0,
        cache_creation_1h_input_tokens: 0,
        web_search_requests: 0,
        web_fetch_requests: 0,
        service_tier: None,
        inference_geo: None,
        speed: None,
    };
}

/// What OpenAI Chat reports beyond the common counts. The parser fills the
/// common counts so that they never overlap: `input_tokens` is
/// `prompt_tokens` less cached and written tokens, and `output_tokens` is
/// `completion_tokens`, which already includes reasoning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenAiUsage {
    /// `completion_tokens_details.reasoning_tokens`: already inside
    /// `output_tokens`, kept for the record and never priced again.
    pub reasoning_tokens: u64,
    /// `prompt_tokens_details.audio_tokens`. Not zero means unpriced.
    pub audio_input_tokens: u64,
    /// `completion_tokens_details.audio_tokens`. Not zero means unpriced.
    pub audio_output_tokens: u64,
    /// How far `total_tokens` exceeded `prompt_tokens + completion_tokens`
    /// (some servers report reasoning outside `completion_tokens`). Already
    /// added to `output_tokens`, the safe side, and flagged uncertain; kept
    /// here to record why the output is larger than reported.
    pub unreported_output_tokens: u64,
    /// The tier the response reports; `None` if it reports none.
    pub service_tier: Option<OpenAiServiceTier>,
}

impl OpenAiUsage {
    /// Nothing reported beyond the common counts.
    pub const ZERO: Self = Self {
        reasoning_tokens: 0,
        audio_input_tokens: 0,
        audio_output_tokens: 0,
        unreported_output_tokens: 0,
        service_tier: None,
    };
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

    /// An Anthropic detail with this cache-write split and nothing else.
    fn anthropic(five_minute: u64, one_hour: u64) -> UsageDetail {
        UsageDetail::Anthropic(AnthropicUsage {
            cache_creation_5m_input_tokens: five_minute,
            cache_creation_1h_input_tokens: one_hour,
            ..AnthropicUsage::ZERO
        })
    }

    #[test]
    fn total_tokens_adds_the_four_meters_and_saturates() {
        // Arrange
        let usage = Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_write_tokens: 3,
            cache_read_tokens: 4,
            // The breakdown is part of cache_write_tokens, not extra.
            detail: anthropic(3, 0),
        };
        let huge = Usage {
            input_tokens: u64::MAX,
            output_tokens: 1,
            ..Usage::ANTHROPIC_ZERO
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
                cache_write_tokens: total,
                detail: anthropic(five_minute, one_hour),
                ..Usage::ANTHROPIC_ZERO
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
            cache_write_tokens: 10,
            detail: anthropic(600, 400),
            ..Usage::ANTHROPIC_ZERO
        };

        // Act + Assert
        assert_eq!(usage.total_tokens(), 1000);
    }

    #[test]
    fn anthropic_zero_reports_nothing_and_has_the_anthropic_detail() {
        // Act
        let zero = Usage::ANTHROPIC_ZERO;

        // Assert
        assert_eq!(zero.total_tokens(), 0);
        assert_eq!(zero.anthropic(), Some(&AnthropicUsage::ZERO));
        assert_eq!(zero.openai(), None);
    }

    #[test]
    fn openai_usage_counts_each_meter_once_and_writes_have_no_split() {
        // Arrange: reasoning is inside output_tokens, not added to it.
        let usage = Usage {
            input_tokens: 1,
            output_tokens: 20,
            cache_write_tokens: 300,
            cache_read_tokens: 4_000,
            detail: UsageDetail::OpenAi(OpenAiUsage {
                reasoning_tokens: 15,
                ..OpenAiUsage::ZERO
            }),
        };

        // Act
        let writes = usage.cache_writes();

        // Assert
        assert_eq!(usage.total_tokens(), 4_321);
        assert_eq!((writes.five_minute, writes.one_hour), (300, 0));
        assert_eq!(usage.anthropic(), None);
        assert_eq!(usage.openai().unwrap().reasoning_tokens, 15);
        assert_eq!(Usage::OPENAI_ZERO.openai(), Some(&OpenAiUsage::ZERO));
    }
}
