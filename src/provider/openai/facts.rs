//! What the gateway needs from a Chat Completions body before sending it,
//! read in one streaming serde pass that keeps no prompt text: memory stays
//! small whatever the body holds (up to 32 MiB).
//!
//! It reads the model, the output cap (`max_completion_tokens`, else the
//! deprecated `max_tokens`), `n`, `stream` and `stream_options`, the tool
//! types, and whether a message pulls input from **outside the body**: any
//! content part but text or a refusal (an image, audio, a file, a video,
//! embeddings, or a type Garmr doesn't know), or an earlier audio response
//! referred to by ID. Such input can't be sized from the body's bytes, so
//! its estimate assumes the whole context window.
//!
//! A body with more than [`MAX_TOP_LEVEL_FIELDS`] top-level fields, or more
//! than [`MAX_STREAM_OPTIONS_FIELDS`] in `stream_options`, is a 400: the
//! body rewrite lists them, so the bound keeps its memory small.
//!
//! What Garmr can't price or bound yet is refused with a 400 naming the
//! field: audio output (`audio`, or `modalities` with `audio`),
//! `web_search_options` and `prediction`. `service_tier` passes through:
//! the reservation already uses the dearest tier Chat Completions can
//! reach, and the upstream refuses values it doesn't take.
//!
//! Keys are compared after JSON unescaping. Some upstreams (Go's
//! `encoding/json`: Ollama) match keys case-insensitively, the last match
//! winning, so a key Garmr reads spelled another way (`provider::json::is_lookalike`) is
//! refused rather than ignored: `{"max_tokens":1,"MAX_TOKENS":4096}` would
//! otherwise reserve one token. Inside a message, such a key counts as
//! input from outside the body instead.

use std::fmt;

use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use super::{
    messages::Messages,
    visit::{drain_map, drain_seq, scalar_visits, visited},
};
use crate::{
    error::GatewayError,
    model_name::{self, INVALID_MODEL_LABEL},
    provider::json::{Name, is_lookalike},
};

/// The most choices one request may ask for (`n`), as OpenAI allows.
pub const MAX_N: u64 = 128;
/// The most top-level fields a body may have. Real requests have about 40;
/// the bound keeps the body rewrite's per-field list small, whatever the
/// body's size.
pub const MAX_TOP_LEVEL_FIELDS: usize = 256;
/// The most fields `stream_options` may have (OpenAI defines two), for the
/// same reason: the rewrite lists them to set `include_usage`.
pub const MAX_STREAM_OPTIONS_FIELDS: usize = 16;
/// Tool types the *client* runs: their results come back in a later
/// request's body, so they add no rounds. Chat Completions has no others.
const CLIENT_TOOL_TYPES: [&str; 2] = ["function", "custom"];
pub(super) const TYPE_FIELD: &str = "type";
const INCLUDE_USAGE_FIELD: &str = "include_usage";
/// In a message, an earlier audio response referred to by ID; at the top
/// level, a request for audio output.
pub(super) const AUDIO_FIELD: &str = "audio";
const AUDIO_MODALITY: &str = "audio";

/// The parts of a Chat Completions request that route and size it. Built
/// only by [`ChatFacts::parse`], so its rules always hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatFacts {
    model: Option<RequestedModel>,
    max_completion_tokens: Option<u64>,
    max_tokens: Option<u64>,
    n: u64,
    stream: bool,
    stream_options: StreamOptions,
    client_tools: bool,
    external_input: bool,
}

/// The `model` a client asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestedModel {
    exact: Option<String>,
    label: String,
}

impl RequestedModel {
    /// The name exactly as sent, for routing: only when it is a valid model
    /// name of at most [`model_name::MAX_MODEL_LEN`] bytes (and not
    /// `invalid`), the only names a provider can list. Never cut, so a long
    /// name can't match a shorter configured one.
    #[must_use]
    pub fn exact(&self) -> Option<&str> {
        self.exact.as_deref()
    }

    /// The name as a [`model_name::label`], for logs and records only.
    #[must_use]
    pub fn label(&self) -> &str {
        &self.label
    }
}

/// What `stream_options` said. The body rewrite decides from this.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StreamOptions {
    /// Not sent, or `null`.
    #[default]
    Absent,
    /// An object; `include_usage` as sent (`None` when missing or `null`).
    Present { include_usage: Option<bool> },
}

/// Why a body can't be sent. Each is a 400 with static, client-safe text;
/// one about a field starts with its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatFactsError {
    NotJson,
    /// More than [`MAX_TOP_LEVEL_FIELDS`].
    TooManyFields,
    /// Garmr and the provider might read different copies of a repeated
    /// field.
    RepeatedField,
    /// A field Garmr reads, spelled another way (`provider::json::is_lookalike`): an
    /// upstream matching keys case-insensitively might read it instead.
    /// Holds the top-level field it is (or is inside), for `param`.
    OddCaseField(&'static str),
    MaxCompletionTokens,
    MaxTokens,
    N,
    Stream,
    StreamOptions,
    /// More than [`MAX_STREAM_OPTIONS_FIELDS`] in `stream_options`.
    StreamOptionsTooManyFields,
    Tools,
    AudioOutput,
    Modalities,
    WebSearchOptions,
    Prediction,
}

impl ChatFactsError {
    /// The request field at fault, for OpenAI's error `param`.
    #[must_use]
    pub fn param(self) -> Option<&'static str> {
        match self {
            Self::NotJson | Self::TooManyFields | Self::RepeatedField => None,
            Self::OddCaseField(field) => Some(field),
            Self::MaxCompletionTokens => Some("max_completion_tokens"),
            Self::MaxTokens => Some("max_tokens"),
            Self::N => Some("n"),
            Self::Stream => Some("stream"),
            Self::StreamOptions | Self::StreamOptionsTooManyFields => Some("stream_options"),
            Self::Tools => Some("tools"),
            Self::AudioOutput => Some("audio"),
            Self::Modalities => Some("modalities"),
            Self::WebSearchOptions => Some("web_search_options"),
            Self::Prediction => Some("prediction"),
        }
    }

    /// The message: the one source of its text.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::NotJson => "request body is not a JSON object",
            Self::TooManyFields => "request body has too many top-level fields",
            Self::RepeatedField => "request body repeats a field",
            Self::OddCaseField(_) => "request body spells a known field in another case",
            Self::MaxCompletionTokens => "max_completion_tokens must be a positive integer",
            Self::MaxTokens => "max_tokens must be a positive integer",
            Self::N => "n must be an integer from 1 to 128",
            Self::Stream => "stream must be a boolean",
            Self::StreamOptions => {
                "stream_options must be an object whose include_usage is a boolean"
            }
            Self::StreamOptionsTooManyFields => "stream_options has too many fields",
            Self::Tools => "tools must be an array of function or custom tools",
            Self::AudioOutput => "audio output is not supported by this gateway",
            Self::Modalities => {
                "modalities may not include audio: audio output is not supported by this gateway"
            }
            Self::WebSearchOptions => "web_search_options is not supported by this gateway",
            Self::Prediction => "prediction is not supported by this gateway",
        }
    }
}

impl fmt::Display for ChatFactsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ChatFactsError {}

impl From<ChatFactsError> for GatewayError {
    /// A 400; about one field, it names it (OpenAI's `param`).
    fn from(error: ChatFactsError) -> Self {
        match error.param() {
            Some(param) => Self::InvalidField {
                message: error.message(),
                param,
            },
            None => Self::BadRequest(error.message()),
        }
    }
}

impl ChatFacts {
    /// # Errors
    /// [`ChatFactsError::NotJson`] unless the body is one JSON object;
    /// otherwise the first
    /// repeated, odd-case or malformed field, or refused feature, in body
    /// order.
    pub fn parse(body: &[u8]) -> Result<Self, ChatFactsError> {
        let mut deserializer = serde_json::Deserializer::from_slice(body);
        let top = deserializer
            .deserialize_map(TopVisitor)
            .and_then(|top| deserializer.end().map(|()| top))
            // The visitors recurse at most five levels and serde_json skips
            // the rest without recursing, so its depth limit is never met.
            .map_err(|_| ChatFactsError::NotJson)?;
        if let Some(refusal) = top.refusal {
            return Err(refusal);
        }
        Ok(Self {
            model: top.model,
            max_completion_tokens: top.max_completion_tokens,
            max_tokens: top.max_tokens,
            n: top.n.unwrap_or(1),
            stream: top.stream.unwrap_or(false),
            stream_options: top.stream_options,
            client_tools: top.client_tools,
            external_input: top.external_input,
        })
    }

    /// The requested model. `None` when it is missing or `null`.
    #[must_use]
    pub fn model(&self) -> Option<&RequestedModel> {
        self.model.as_ref()
    }

    /// These facts with the model replaced by `model`, the target an
    /// `[aliases]` entry resolved the requested name to (5a slice 5): the
    /// request is then sized, priced, rewritten and recorded as one for
    /// that model. `model` is a name the operator's config lists, never
    /// client text; it is kept as the exact name only if it could route,
    /// as a parsed one is.
    #[must_use]
    pub fn aimed_at(&self, model: &str) -> Self {
        let exact = model_name::exact_label(model);
        let exact = (exact == model && exact != INVALID_MODEL_LABEL).then_some(exact);
        Self {
            model: Some(RequestedModel {
                exact,
                label: model_name::label(model),
            }),
            ..self.clone()
        }
    }

    /// The client's `max_completion_tokens`, always above zero.
    #[must_use]
    pub fn max_completion_tokens(&self) -> Option<u64> {
        self.max_completion_tokens
    }

    /// The client's deprecated `max_tokens`, always above zero.
    #[must_use]
    pub fn max_tokens(&self) -> Option<u64> {
        self.max_tokens
    }

    /// Choices asked for: 1 to [`MAX_N`], 1 when not sent.
    #[must_use]
    pub fn n(&self) -> u64 {
        self.n
    }

    #[must_use]
    pub fn stream(&self) -> bool {
        self.stream
    }

    #[must_use]
    pub fn stream_options(&self) -> StreamOptions {
        self.stream_options
    }

    /// A `function` or `custom` tool is offered. Client-side: no rounds.
    #[must_use]
    pub fn client_tools(&self) -> bool {
        self.client_tools
    }

    /// A message pulls input from outside the body.
    #[must_use]
    pub fn external_input(&self) -> bool {
        self.external_input
    }

    /// The client's cap per choice, by the plan's precedence:
    /// `max_completion_tokens`, else `max_tokens`. Tests only: the
    /// estimate and the Ollama rewrite both use [`Self::reserved_cap`], so
    /// the cap sent is the one reserved.
    #[cfg(test)]
    pub(crate) fn output_cap(&self) -> Option<u64> {
        self.max_completion_tokens.or(self.max_tokens)
    }

    /// The cap to reserve for: the larger of the two when both are sent,
    /// because a provider might honour either.
    #[must_use]
    pub fn reserved_cap(&self) -> Option<u64> {
        match (self.max_completion_tokens, self.max_tokens) {
            (Some(new), Some(old)) => Some(new.max(old)),
            (new, old) => new.or(old),
        }
    }
}

// ---- The streaming pass ----
//
// Each visitor reads only what it needs and skips the rest with
// `IgnoredAny`, which allocates nothing. A bad field is recorded rather
// than failing the parse, so the caller gets its own message.

/// Top-level fields read, for spotting a repeat or an odd-case spelling.
#[derive(Clone, Copy)]
enum Field {
    Model,
    MaxCompletionTokens,
    MaxTokens,
    N,
    Stream,
    StreamOptions,
    Tools,
    Messages,
    Audio,
    Modalities,
    WebSearchOptions,
    Prediction,
}

impl Field {
    const ALL: [Self; 12] = [
        Self::Model,
        Self::MaxCompletionTokens,
        Self::MaxTokens,
        Self::N,
        Self::Stream,
        Self::StreamOptions,
        Self::Tools,
        Self::Messages,
        Self::Audio,
        Self::Modalities,
        Self::WebSearchOptions,
        Self::Prediction,
    ];

    const fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::MaxCompletionTokens => "max_completion_tokens",
            Self::MaxTokens => "max_tokens",
            Self::N => "n",
            Self::Stream => "stream",
            Self::StreamOptions => "stream_options",
            Self::Tools => "tools",
            Self::Messages => "messages",
            Self::Audio => AUDIO_FIELD,
            Self::Modalities => "modalities",
            Self::WebSearchOptions => "web_search_options",
            Self::Prediction => "prediction",
        }
    }
}

#[derive(Default)]
struct Top {
    model: Option<RequestedModel>,
    max_completion_tokens: Option<u64>,
    max_tokens: Option<u64>,
    n: Option<u64>,
    stream: Option<bool>,
    stream_options: StreamOptions,
    client_tools: bool,
    external_input: bool,
    /// One bit per [`Field`].
    seen: u16,
    /// Top-level fields so far, for [`MAX_TOP_LEVEL_FIELDS`].
    fields: usize,
    /// The first problem found.
    refusal: Option<ChatFactsError>,
}

impl Top {
    fn refuse(&mut self, error: ChatFactsError) {
        self.refusal.get_or_insert(error);
    }

    /// The value, or `None` with the error recorded.
    fn accept<T>(&mut self, checked: Result<T, ChatFactsError>) -> Option<T> {
        checked.map_err(|error| self.refuse(error)).ok()
    }

    /// The field `key` names; an odd-case spelling of one is refused.
    fn field_of(&mut self, key: &str) -> Option<Field> {
        if let Some(field) = Field::ALL.into_iter().find(|field| field.name() == key) {
            let bit = 1u16 << field as u16;
            if self.seen & bit != 0 {
                self.refuse(ChatFactsError::RepeatedField);
            }
            self.seen |= bit;
            return Some(field);
        }
        if let Some(field) = Field::ALL
            .iter()
            .find(|field| is_lookalike(key, field.name()))
        {
            self.refuse(ChatFactsError::OddCaseField(field.name()));
        }
        None
    }

    /// Reads one top-level value for `key`.
    fn read<'de, A: MapAccess<'de>>(&mut self, key: &str, map: &mut A) -> Result<(), A::Error> {
        let Some(field) = self.field_of(key) else {
            map.next_value::<IgnoredAny>()?;
            return Ok(());
        };
        match field {
            Field::Model => self.model = map.next_value::<Probe>()?.model(),
            Field::MaxCompletionTokens => {
                self.max_completion_tokens =
                    self.read_cap(map, ChatFactsError::MaxCompletionTokens)?;
            }
            Field::MaxTokens => self.max_tokens = self.read_cap(map, ChatFactsError::MaxTokens)?,
            Field::N => {
                let n = map.next_value::<Probe>()?.n();
                self.n = self.accept(n);
            }
            Field::Stream => {
                let stream = map.next_value::<Probe>()?.stream();
                self.stream = self.accept(stream);
            }
            Field::StreamOptions => {
                let StreamOptionsValue(options) = map.next_value()?;
                self.stream_options = self.accept(options).unwrap_or_default();
            }
            Field::Tools => {
                let ToolsValue(tools) = map.next_value()?;
                self.client_tools = self.accept(tools).unwrap_or_default();
            }
            // Only messages carry content; tool schemas, response formats
            // and metadata are never mistaken for it.
            Field::Messages => self.external_input |= map.next_value::<Messages>()?.0,
            Field::Modalities => {
                if map.next_value::<Modalities>()?.0 {
                    self.refuse(ChatFactsError::Modalities);
                }
            }
            Field::Audio => self.refuse_unless_null(map, ChatFactsError::AudioOutput)?,
            Field::WebSearchOptions => {
                self.refuse_unless_null(map, ChatFactsError::WebSearchOptions)?;
            }
            Field::Prediction => self.refuse_unless_null(map, ChatFactsError::Prediction)?,
        }
        Ok(())
    }

    fn read_cap<'de, A: MapAccess<'de>>(
        &mut self,
        map: &mut A,
        error: ChatFactsError,
    ) -> Result<Option<u64>, A::Error> {
        let cap = map.next_value::<Probe>()?.cap(error);
        Ok(self.accept(cap).flatten())
    }

    fn refuse_unless_null<'de, A: MapAccess<'de>>(
        &mut self,
        map: &mut A,
        error: ChatFactsError,
    ) -> Result<(), A::Error> {
        if !matches!(map.next_value::<Probe>()?, Probe::Null) {
            self.refuse(error);
        }
        Ok(())
    }
}

struct TopVisitor;

impl<'de> Visitor<'de> for TopVisitor {
    type Value = Top;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Top, A::Error> {
        let mut top = Top::default();
        while let Some(Name(key)) = map.next_key()? {
            top.fields += 1;
            if top.fields > MAX_TOP_LEVEL_FIELDS {
                top.refuse(ChatFactsError::TooManyFields);
            }
            top.read(&key, &mut map)?;
        }
        Ok(top)
    }
}

/// One JSON value, reduced to what a field check needs. Arrays and objects
/// are drained unread; a string keeps at most a short exact name.
pub(super) enum Probe {
    Null,
    Bool(bool),
    Count(u64),
    Text(RequestedModel),
    Other,
}

impl Probe {
    fn model(self) -> Option<RequestedModel> {
        match self {
            Self::Null => None,
            Self::Text(model) => Some(model),
            Self::Bool(_) | Self::Count(_) | Self::Other => Some(RequestedModel {
                exact: None,
                label: INVALID_MODEL_LABEL.to_owned(),
            }),
        }
    }

    /// A cap: `null` is none; else a positive integer.
    fn cap(self, error: ChatFactsError) -> Result<Option<u64>, ChatFactsError> {
        match self {
            Self::Null => Ok(None),
            Self::Count(count) if count > 0 => Ok(Some(count)),
            _ => Err(error),
        }
    }

    fn n(self) -> Result<u64, ChatFactsError> {
        match self {
            Self::Null => Ok(1),
            Self::Count(n) if (1..=MAX_N).contains(&n) => Ok(n),
            _ => Err(ChatFactsError::N),
        }
    }

    fn stream(self) -> Result<bool, ChatFactsError> {
        match self {
            Self::Null => Ok(false),
            Self::Bool(stream) => Ok(stream),
            _ => Err(ChatFactsError::Stream),
        }
    }

    /// The string as sent, if it is a short valid name.
    pub(super) fn exact(&self) -> Option<&str> {
        match self {
            Self::Text(text) => text.exact(),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for Probe {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ProbeVisitor;
        impl<'de> Visitor<'de> for ProbeVisitor {
            type Value = Probe;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Probe, E> {
                // Both computed on the text as read, so a huge string is
                // never kept.
                let exact = model_name::exact_label(value);
                let exact = (exact == value && exact != INVALID_MODEL_LABEL).then_some(exact);
                Ok(Probe::Text(RequestedModel {
                    exact,
                    label: model_name::label(value),
                }))
            }
            fn visit_bool<E: de::Error>(self, value: bool) -> Result<Probe, E> {
                Ok(Probe::Bool(value))
            }
            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Probe, E> {
                Ok(Probe::Count(value))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Probe, E> {
                Ok(Probe::Other)
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Probe, E> {
                Ok(Probe::Other)
            }
            fn visit_unit<E: de::Error>(self) -> Result<Probe, E> {
                Ok(Probe::Null)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Probe, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Probe::Other)
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Probe, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Probe::Other)
            }
        }
        deserializer.deserialize_any(ProbeVisitor)
    }
}

/// `stream_options`: an object, or `null`.
struct StreamOptionsValue(Result<StreamOptions, ChatFactsError>);

visited!(StreamOptionsValue, "stream options", {
    scalar_visits!(StreamOptionsValue,
        scalar => StreamOptionsValue(Err(ChatFactsError::StreamOptions)),
        null => StreamOptionsValue(Ok(StreamOptions::Absent)));
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        drain_seq(seq, StreamOptionsValue(Err(ChatFactsError::StreamOptions)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut include_usage = None;
        let mut seen = false;
        let mut refusal = None;
        let mut fields = 0;
        while let Some(Name(key)) = map.next_key()? {
            fields += 1;
            if fields > MAX_STREAM_OPTIONS_FIELDS {
                refusal.get_or_insert(ChatFactsError::StreamOptionsTooManyFields);
            }
            if key != INCLUDE_USAGE_FIELD {
                if is_lookalike(&key, INCLUDE_USAGE_FIELD) {
                    refusal
                        .get_or_insert(ChatFactsError::OddCaseField(Field::StreamOptions.name()));
                }
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            if seen {
                refusal.get_or_insert(ChatFactsError::RepeatedField);
            }
            seen = true;
            match map.next_value::<Probe>()? {
                Probe::Null => include_usage = None,
                Probe::Bool(value) => include_usage = Some(value),
                _ => {
                    refusal.get_or_insert(ChatFactsError::StreamOptions);
                }
            }
        }
        Ok(StreamOptionsValue(match refusal {
            Some(error) => Err(error),
            None => Ok(StreamOptions::Present { include_usage }),
        }))
    }
});

/// `tools`: an array of client tools, or `null`. `Ok(true)` if any.
struct ToolsValue(Result<bool, ChatFactsError>);

visited!(ToolsValue, "an array of tools", {
    scalar_visits!(ToolsValue,
        scalar => ToolsValue(Err(ChatFactsError::Tools)),
        null => ToolsValue(Ok(false)));
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        drain_map(map, ToolsValue(Err(ChatFactsError::Tools)))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut any = false;
        let mut refusal = None;
        while let Some(ToolValue(tool)) = seq.next_element()? {
            any = true;
            if let Err(error) = tool {
                refusal.get_or_insert(error);
            }
        }
        Ok(ToolsValue(refusal.map_or(Ok(any), Err)))
    }
});

/// One tool: an object whose `type`, if sent, is a client tool type.
struct ToolValue(Result<(), ChatFactsError>);

visited!(ToolValue, "a tool", {
    scalar_visits!(ToolValue,
        scalar => ToolValue(Err(ChatFactsError::Tools)),
        null => ToolValue(Err(ChatFactsError::Tools)));
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        drain_seq(seq, ToolValue(Err(ChatFactsError::Tools)))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut seen = false;
        let mut refusal = None;
        while let Some(Name(key)) = map.next_key()? {
            if key != TYPE_FIELD {
                if is_lookalike(&key, TYPE_FIELD) {
                    refusal.get_or_insert(ChatFactsError::OddCaseField(Field::Tools.name()));
                }
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            if seen {
                refusal.get_or_insert(ChatFactsError::RepeatedField);
            }
            seen = true;
            let kind = map.next_value::<Probe>()?;
            if !kind
                .exact()
                .is_some_and(|kind| CLIENT_TOOL_TYPES.contains(&kind))
            {
                refusal.get_or_insert(ChatFactsError::Tools);
            }
        }
        Ok(ToolValue(refusal.map_or(Ok(()), Err)))
    }
});

/// `modalities`: whether it asks for audio (as an array element, or alone).
struct Modalities(bool);

visited!(Modalities, "modalities", {
    scalar_visits!(Modalities, scalar => Modalities(false), null => Modalities(false), no_str);
    fn visit_str<E: de::Error>(self, value: &str) -> Result<Modalities, E> {
        Ok(Modalities(value == AUDIO_MODALITY))
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Modalities, A::Error> {
        let mut audio = false;
        while let Some(modality) = seq.next_element::<Probe>()? {
            audio |= modality.exact() == Some(AUDIO_MODALITY);
        }
        Ok(Modalities(audio))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Modalities, A::Error> {
        drain_map(map, Modalities(false))
    }
});
