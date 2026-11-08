//! The incremental parser for streamed Chat Completions responses
//! (`chat.completion.chunk` events).
//!
//! Each event is `data: {chunk}`; the stream ends with `data: [DONE]`.
//! With `stream_options.include_usage` (which Garmr forces on), every chunk
//! carries `"usage": null` except one last chunk, with `choices: []`, that
//! carries the whole request's usage before `[DONE]`. The rules:
//! - Usage is the last non-null top-level `usage` before `[DONE]`. If more
//!   than one arrives, each count keeps the largest value seen (counts
//!   never go down), and a later report lower than an earlier one is
//!   flagged.
//! - `model` and `service_tier` come from the chunks. A value that changes
//!   between chunks can't be trusted: the model becomes `invalid` and the
//!   tier `Unknown`, flagged.
//! - After `[DONE]`, plain content is ignored, but a `usage` (merged by
//!   max), an error, or an event that is oversized or not JSON is flagged.
//! - An event typed `"error"` counts as an error, as `{"error": …}` does.
//! - `usage_uncertain` (charged the estimate) when the stream ends without
//!   `[DONE]`, `[DONE]` arrives with no usage, an `{"error": …}` event
//!   arrives after the 200 (outcome `Errored`), an event is oversized or
//!   not valid JSON, or the usage or model is unsound (see [`super::usage`]).

use serde::{Deserialize, de::IgnoredAny};

use super::usage::{
    RawChatUsage, ReadUsage, is_valid_model, response_model, service_tier, with_tier,
};
use crate::{
    model_name,
    provider::{
        json::Scalar,
        sse::{Frame, SseFramer},
    },
    usage::{OpenAiServiceTier, OpenAiUsage, StreamOutcome, StreamSummary, Usage, UsageDetail},
};

/// The data of the event that ends a stream.
const DONE: &[u8] = b"[DONE]";

/// The fields of a chunk that matter for usage; the rest is skipped.
#[derive(Deserialize)]
struct Chunk {
    model: Option<Scalar>,
    service_tier: Option<Scalar>,
    usage: Option<RawChatUsage>,
    error: Option<IgnoredAny>,
    #[serde(rename = "type")]
    kind: Option<Scalar>,
}

impl Chunk {
    /// An `{"error": …}` event, or one typed `"error"`.
    fn is_error(&self) -> bool {
        self.error.is_some() || matches!(&self.kind, Some(Scalar::Text(kind)) if kind == "error")
    }
}

/// Incremental parser for a Chat Completions stream: [`feed`](Self::feed)
/// it every chunk, then call [`finish`](Self::finish) once.
#[derive(Debug)]
pub struct ChatSseParser {
    framer: SseFramer,
    state: ChatStreamState,
}

impl Default for ChatSseParser {
    fn default() -> Self {
        Self {
            // Chat Completions streams don't name their events.
            framer: SseFramer::new(None),
            state: ChatStreamState::default(),
        }
    }
}

/// What the events of one stream have shown so far.
#[derive(Debug, Default)]
struct ChatStreamState {
    /// The counts so far, with no tier (added at the end).
    usage: Option<Usage>,
    response_model: Option<String>,
    service_tier: Option<OpenAiServiceTier>,
    done: bool,
    saw_error: bool,
    uncertain: bool,
}

impl ChatSseParser {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds the next network chunk. Chunks may split lines anywhere.
    pub fn feed(&mut self, chunk: &[u8]) {
        let state = &mut self.state;
        self.framer.feed(chunk, |frame| state.on_frame(frame));
    }

    /// Ends the stream and reports what it used.
    #[must_use]
    pub fn finish(mut self) -> StreamSummary {
        let state = &mut self.state;
        self.framer.finish(|frame| state.on_frame(frame));
        let state = self.state;
        let outcome = if state.saw_error {
            StreamOutcome::Errored
        } else if state.done {
            StreamOutcome::Completed
        } else {
            StreamOutcome::Truncated
        };
        let usage_uncertain = state.uncertain
            || outcome != StreamOutcome::Completed
            || state.usage.is_none()
            || !is_valid_model(state.response_model.as_deref());
        StreamSummary {
            usage: state
                .usage
                .map(|usage| with_tier(usage, state.service_tier)),
            response_model: state.response_model,
            outcome,
            usage_uncertain,
        }
    }
}

impl ChatStreamState {
    fn on_frame(&mut self, frame: Frame<'_>) {
        if self.done {
            self.after_done(frame);
            return;
        }
        match frame {
            Frame::Skipped => self.uncertain = true,
            Frame::Data(data) if data.trim_ascii() == DONE => self.done = true,
            Frame::Data(data) => match serde_json::from_slice::<Chunk>(data) {
                Ok(chunk) => self.apply(chunk),
                Err(_) => self.uncertain = true,
            },
        }
    }

    /// After `[DONE]`, plain content is ignored, but anything that could
    /// change the count is flagged: usage (merged by max), an error, or an
    /// event Garmr can't read.
    fn after_done(&mut self, frame: Frame<'_>) {
        let Frame::Data(data) = frame else {
            self.uncertain = true;
            return;
        };
        let Ok(chunk) = serde_json::from_slice::<Chunk>(data) else {
            self.uncertain = true;
            return;
        };
        if chunk.is_error() {
            self.uncertain = true;
        }
        if let Some(raw) = chunk.usage {
            self.uncertain = true;
            let ReadUsage { usage, .. } = raw.read();
            self.usage = Some(
                self.usage
                    .map_or(usage, |earlier| max_counts(earlier, usage)),
            );
        }
    }

    fn apply(&mut self, chunk: Chunk) {
        if chunk.is_error() {
            self.saw_error = true;
        }
        if let Some(model) = response_model(chunk.model.as_ref()) {
            self.response_model = Some(self.merge_model(model));
        }
        if let Some(tier) = service_tier(chunk.service_tier.as_ref()) {
            self.service_tier = Some(self.merge_tier(tier));
        }
        if let Some(raw) = chunk.usage {
            let ReadUsage { usage, uncertain } = raw.read();
            self.uncertain |= uncertain;
            self.usage = Some(match self.usage {
                None => usage,
                Some(earlier) => self.merge_usage(earlier, usage),
            });
        }
    }

    /// A model that differs from an earlier chunk's makes both untrustworthy.
    fn merge_model(&mut self, seen: String) -> String {
        match self.response_model.take() {
            Some(known) if known != seen => {
                self.uncertain = true;
                model_name::INVALID_MODEL_LABEL.to_string()
            }
            _ => seen,
        }
    }

    /// A tier that differs from an earlier chunk's is unknown.
    fn merge_tier(&mut self, seen: OpenAiServiceTier) -> OpenAiServiceTier {
        match self.service_tier {
            Some(known) if known != seen => {
                self.uncertain = true;
                OpenAiServiceTier::Unknown
            }
            _ => seen,
        }
    }

    /// Two usage reports in one stream: each count keeps its larger value,
    /// and a later report lower than an earlier one is flagged.
    fn merge_usage(&mut self, earlier: Usage, later: Usage) -> Usage {
        let merged = max_counts(earlier, later);
        if merged != later {
            self.uncertain = true;
        }
        merged
    }
}

/// The larger of each count of two OpenAI usage reports.
fn max_counts(a: Usage, b: Usage) -> Usage {
    let (da, db) = (
        a.openai().copied().unwrap_or(OpenAiUsage::ZERO),
        b.openai().copied().unwrap_or(OpenAiUsage::ZERO),
    );
    Usage {
        input_tokens: a.input_tokens.max(b.input_tokens),
        output_tokens: a.output_tokens.max(b.output_tokens),
        cache_write_tokens: a.cache_write_tokens.max(b.cache_write_tokens),
        cache_read_tokens: a.cache_read_tokens.max(b.cache_read_tokens),
        detail: UsageDetail::OpenAi(OpenAiUsage {
            reasoning_tokens: da.reasoning_tokens.max(db.reasoning_tokens),
            audio_input_tokens: da.audio_input_tokens.max(db.audio_input_tokens),
            audio_output_tokens: da.audio_output_tokens.max(db.audio_output_tokens),
            unreported_output_tokens: da.unreported_output_tokens.max(db.unreported_output_tokens),
            service_tier: None,
        }),
    }
}
