//! A settle's `usage_detail`: what a provider's format reports beyond the
//! ledger's common columns, plus what its price rested on, as one small
//! JSON object. Both writers (`ledger::write` and `batch::write_batch`) take
//! it from here, so their rows are identical.
//!
//! | Key | Present | Value |
//! |---|---|---|
//! | `reasoning_tokens`, `audio_input_tokens`, `audio_output_tokens` | always, for OpenAI Chat | as reported (0 if not) |
//! | `service_tier` | when the response reports one | normalised (`fast` is `priority`; anything unknown is `unknown`) |
//! | `unreported_output_tokens` | when not zero | how far `total_tokens` exceeded prompt + completion |
//! | `configured_free` | when set | `true`: configured (self-hosted) rates of $0, not a price that came to nothing |
//! | `assumed_model` | when set | `true`: also the ledger flag of that name |
//! | `unpriced` | when set | `true`: a forwarded model nothing priced, at $0 until back-priced (milestone 13); also the ledger flag of that name. The requested and response models are already columns |
//!
//! Anthropic settles write no detail (`NULL`): every Anthropic dimension has
//! its own column. The schema allows any object up to 4096 bytes
//! (`ledger_entries_usage_detail_shape`); this one is under 250.

use serde_json::{Map, Value};

use super::ledger::capped;
use crate::{
    pricing::PriceNotes,
    usage::{OpenAiUsage, Usage},
};

/// The `usage_detail` for a settle, as JSON text (bound as `text` and cast
/// to `jsonb` in SQL), or `None` to leave the column `NULL`.
pub(super) fn usage_detail(usage: Option<&Usage>, notes: PriceNotes) -> Option<String> {
    let openai = usage.and_then(Usage::openai)?;
    Some(Value::Object(openai_detail(openai, notes)).to_string())
}

fn openai_detail(detail: &OpenAiUsage, notes: PriceNotes) -> Map<String, Value> {
    let count = |n: u64| Value::from(capped(n));
    let mut object = Map::new();
    object.insert("reasoning_tokens".into(), count(detail.reasoning_tokens));
    object.insert(
        "audio_input_tokens".into(),
        count(detail.audio_input_tokens),
    );
    object.insert(
        "audio_output_tokens".into(),
        count(detail.audio_output_tokens),
    );
    if let Some(tier) = detail.service_tier {
        object.insert("service_tier".into(), tier.as_str().into());
    }
    if detail.unreported_output_tokens > 0 {
        object.insert(
            "unreported_output_tokens".into(),
            count(detail.unreported_output_tokens),
        );
    }
    if notes.configured_free {
        object.insert("configured_free".into(), true.into());
    }
    if notes.assumed_model {
        object.insert("assumed_model".into(), true.into());
    }
    if notes.unpriced {
        object.insert("unpriced".into(), true.into());
    }
    object
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::usage::{OpenAiServiceTier, UsageDetail};

    fn openai(detail: OpenAiUsage) -> Usage {
        Usage {
            input_tokens: 10,
            output_tokens: 20,
            detail: UsageDetail::OpenAi(detail),
            ..Usage::OPENAI_ZERO
        }
    }

    fn parsed(text: Option<String>) -> Value {
        serde_json::from_str(&text.expect("a detail")).expect("JSON")
    }

    #[test]
    fn an_anthropic_settle_writes_no_detail() {
        // Arrange
        let usage = Usage::ANTHROPIC_ZERO;

        // Act
        let detail = usage_detail(Some(&usage), PriceNotes::NONE);

        // Assert
        assert_eq!(detail, None);
    }

    #[test]
    fn a_settle_without_usage_writes_no_detail() {
        // Act
        let detail = usage_detail(
            None,
            PriceNotes {
                configured_free: true,
                ..PriceNotes::NONE
            },
        );

        // Assert
        assert_eq!(detail, None);
    }

    #[test]
    fn an_openai_settle_writes_its_counts_and_tier() {
        // Arrange
        let usage = openai(OpenAiUsage {
            reasoning_tokens: 7,
            audio_input_tokens: 0,
            audio_output_tokens: 2,
            unreported_output_tokens: 0,
            service_tier: Some(OpenAiServiceTier::Priority),
        });

        // Act
        let detail = parsed(usage_detail(Some(&usage), PriceNotes::NONE));

        // Assert
        assert_eq!(
            detail,
            json!({
                "reasoning_tokens": 7,
                "audio_input_tokens": 0,
                "audio_output_tokens": 2,
                "service_tier": "priority",
            })
        );
    }

    #[test]
    fn no_reported_tier_leaves_the_tier_out() {
        // Act
        let detail = parsed(usage_detail(Some(&Usage::OPENAI_ZERO), PriceNotes::NONE));

        // Assert
        assert_eq!(
            detail,
            json!({"reasoning_tokens": 0, "audio_input_tokens": 0, "audio_output_tokens": 0})
        );
    }

    #[test]
    fn unreported_output_configured_free_assumed_model_and_unpriced_are_written_when_set() {
        // Arrange
        let usage = openai(OpenAiUsage {
            unreported_output_tokens: 5,
            service_tier: Some(OpenAiServiceTier::Unknown),
            ..OpenAiUsage::ZERO
        });
        let notes = PriceNotes {
            assumed_service_tier: true,
            assumed_model: true,
            configured_free: true,
            unpriced: true,
        };

        // Act
        let detail = parsed(usage_detail(Some(&usage), notes));

        // Assert: `assumed_service_tier` stays a flag only.
        assert_eq!(
            detail,
            json!({
                "reasoning_tokens": 0,
                "audio_input_tokens": 0,
                "audio_output_tokens": 0,
                "service_tier": "unknown",
                "unreported_output_tokens": 5,
                "configured_free": true,
                "assumed_model": true,
                "unpriced": true,
            })
        );
    }

    #[test]
    fn huge_counts_are_capped_like_the_columns_and_fit_the_shape_constraint() {
        // Arrange
        let usage = openai(OpenAiUsage {
            reasoning_tokens: u64::MAX,
            audio_input_tokens: u64::MAX,
            audio_output_tokens: u64::MAX,
            unreported_output_tokens: u64::MAX,
            service_tier: Some(OpenAiServiceTier::Ultrafast),
        });
        let notes = PriceNotes {
            assumed_service_tier: true,
            assumed_model: true,
            configured_free: true,
            unpriced: true,
        };

        // Act
        let text = usage_detail(Some(&usage), notes).expect("a detail");

        // Assert
        let detail: Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(detail["reasoning_tokens"], json!(capped(u64::MAX)));
        assert!(text.len() < 4096, "{} bytes", text.len());
    }
}
