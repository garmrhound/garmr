//! The message text a `read_prompt` callout receives, read from the
//! client's body in either wire format.
//!
//! The rule is the same in both formats (`docs/callouts.md`, the `messages`
//! row): text parts only, in order; the system prompt first; never images,
//! files, audio, tool definitions, tool calls or their arguments, tool
//! results or thinking. A role Garmr doesn't know refuses the request
//! rather than being passed on or dropped, so a callout never judges a
//! conversation with a part silently missing. Reading stops once the text
//! alone passes [`MAX_PROJECTION_BYTES`]: the projection would be refused
//! anyway, and an oversized body is never copied whole.
//!
//! This parse runs only for entries granted `read_prompt`. It is separate
//! from `RequestFacts` and `ChatFacts`, which keep no prompt text by
//! design, and it is called after them, so the body is already known to be
//! well formed in the parts they read.

use std::{borrow::Cow, fmt};

use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, MapAccess, Visitor},
};
use serde_json::value::RawValue;

use super::projection::{MAX_PROJECTION_BYTES, MessageText, Messages, Role};
use crate::provider::json::{Name, is_lookalike};

/// The keys read at each level. A Go upstream (Ollama) matches keys
/// case-insensitively and the later copy wins, so an odd-case spelling of
/// one of these (`Content`, `TEXT`, `tYpe`) would be what the upstream
/// reads while a case-sensitive reader skipped it: it refuses the request
/// instead, as `ChatFacts` does for top-level keys.
const ANTHROPIC_BODY_KEYS: &[&str] = &[
    "system",
    "messages",
    "tools",
    "output_format",
    "output_config",
    "mcp_servers",
    "container",
];
const CHAT_BODY_KEYS: &[&str] = &[
    "messages",
    "tools",
    "functions",
    "response_format",
    "structured_outputs",
    "guided_json",
    "guided_regex",
    "guided_choice",
    "guided_grammar",
];
const ANTHROPIC_MESSAGE_KEYS: &[&str] = &["role", "content"];
const CHAT_MESSAGE_KEYS: &[&str] = &[
    "role",
    "content",
    "name",
    "tool_calls",
    "function_call",
    "refusal",
    "audio",
    "reasoning",
    "reasoning_content",
];
const PART_KEYS: &[&str] = &["type", "text"];

/// Top-level Chat Completions keys a self-hosted server renders into the
/// prompt (vLLM's chat template inputs and RAG documents) that this reader
/// doesn't read. `ChatFacts` and `ChatRewrite` pass them on untouched, so a
/// body carrying one, in any spelling an upstream might read as it, is
/// refused: a `read_prompt` callout would otherwise judge a prompt with
/// text missing from it.
const CHAT_RENDERED_UNREAD_KEYS: &[&str] = &["chat_template", "chat_template_kwargs", "documents"];

/// The first key of an object that is, or could be read as, one in `names`.
struct FindsKey(&'static [&'static str]);

impl<'de> de::DeserializeSeed<'de> for FindsKey {
    type Value = Option<&'static str>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for FindsKey {
    type Value = Option<&'static str>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut found = None;
        while let Some(Name(key)) = map.next_key::<Name<'de>>()? {
            map.next_value::<IgnoredAny>()?;
            if found.is_none() {
                found = self
                    .0
                    .iter()
                    .find(|name| key == **name || is_lookalike(&key, name))
                    .copied();
            }
        }
        Ok(found)
    }
}

/// Whether an object has a key that is a lookalike of one in `read`.
/// Values are skipped unread; anything but an object is not this check's
/// business (the typed parse after it refuses it).
struct HasLookalike<'r>(&'r [&'r str]);

impl<'de> de::DeserializeSeed<'de> for HasLookalike<'_> {
    type Value = bool;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for HasLookalike<'_> {
    type Value = bool;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
        let mut found = false;
        while let Some(Name(key)) = map.next_key::<Name<'de>>()? {
            map.next_value::<IgnoredAny>()?;
            found |= self.0.iter().any(|name| is_lookalike(&key, name));
        }
        Ok(found)
    }
}

/// Parses `raw` as `T` after refusing an odd-case spelling of any key in
/// `read`.
fn parse_checked<'a, T: Deserialize<'a>>(raw: &'a str, read: &[&str]) -> Result<T, MessagesError> {
    let mut deserializer = serde_json::Deserializer::from_str(raw);
    let lookalike = de::DeserializeSeed::deserialize(HasLookalike(read), &mut deserializer)
        .map_err(|_| MessagesError::Malformed)?;
    if lookalike {
        return Err(MessagesError::Malformed);
    }
    serde_json::from_str(raw).map_err(|_| MessagesError::Malformed)
}

/// The body as text: serde_json reads keys from a `str` either way, and a
/// body that isn't UTF-8 is malformed.
fn body_text(body: &[u8]) -> Result<&str, MessagesError> {
    std::str::from_utf8(body).map_err(|_| MessagesError::Malformed)
}

/// What one part adds to the projection beyond its text: the role, the
/// keys and the punctuation of `{"role":"assistant","text":""},`.
const PART_OVERHEAD: usize = 32;

/// Why a body's messages can't be sent to a callout.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MessagesError {
    /// A message whose role isn't one the contract names. Static text.
    #[error("a message has a role a callout can't be sent")]
    UnknownRole,
    /// The text alone is over the projection's cap.
    #[error("the message text is larger than a callout request may be")]
    TooLarge,
    /// The messages aren't in the shape the format defines.
    #[error("the messages could not be read")]
    Malformed,
    /// A top-level key a self-hosted server renders into the prompt but
    /// that a callout can't be shown ([`CHAT_RENDERED_UNREAD_KEYS`]).
    #[error("the body has a field rendered into the prompt that a callout can't be sent")]
    RenderedUnread {
        /// The key as Garmr names it, never as the client spelled it.
        field: &'static str,
    },
}

/// Collects text parts, stopping at the cap.
#[derive(Default)]
struct Collected {
    parts: Vec<MessageText>,
    bytes: usize,
    omitted: u64,
}

impl Collected {
    fn omit(&mut self) {
        self.omit_n(1);
    }

    fn omit_n(&mut self, count: u64) {
        self.omitted = self.omitted.saturating_add(count);
    }

    fn done(self) -> Messages {
        Messages {
            parts: self.parts,
            omitted: self.omitted,
        }
    }

    fn push(&mut self, role: Role, text: String) -> Result<(), MessagesError> {
        self.bytes = self
            .bytes
            .saturating_add(text.len())
            .saturating_add(PART_OVERHEAD);
        if self.bytes > MAX_PROJECTION_BYTES {
            return Err(MessagesError::TooLarge);
        }
        self.parts.push(MessageText { role, text });
        Ok(())
    }
}

/// A content field as sent: a plain string, or a list of typed parts.
/// Kept raw until read, so a part is parsed only once its type says it is
/// text. (Serde's untagged enums can't hold borrowed raw values.)
type Content<'a> = &'a RawValue;

#[derive(Deserialize)]
struct TypedPart<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
}

#[derive(Deserialize)]
struct TextPart {
    text: String,
}

/// Pushes every `{"type": "text", "text": …}` part of `content`, in order;
/// a plain string is one text part, and `null` is none.
fn push_content(
    collected: &mut Collected,
    role: Role,
    content: Content<'_>,
) -> Result<(), MessagesError> {
    let raw = content.get();
    match raw.trim_start().as_bytes().first() {
        Some(b'n') if raw.trim() == "null" => Ok(()),
        Some(b'"') => {
            let text: String = serde_json::from_str(raw).map_err(|_| MessagesError::Malformed)?;
            collected.push(role, text)
        }
        Some(b'[') => {
            let parts: Vec<&RawValue> =
                serde_json::from_str(raw).map_err(|_| MessagesError::Malformed)?;
            for part in parts {
                let typed: TypedPart<'_> = parse_checked(part.get(), PART_KEYS)?;
                if typed.kind == "text" {
                    let text: TextPart =
                        serde_json::from_str(part.get()).map_err(|_| MessagesError::Malformed)?;
                    collected.push(role, text.text)?;
                } else {
                    collected.omit();
                }
            }
            Ok(())
        }
        _ => Err(MessagesError::Malformed),
    }
}

/// Top-level definitions the model reads but a callout is never sent:
/// tools and remote MCP servers (each counted), a structured-output schema
/// (`output_format` or GA `output_config.format`), and a `container`
/// reference (each counted once).
#[derive(Deserialize)]
struct AnthropicBody<'a> {
    #[serde(borrow, default)]
    system: Option<Content<'a>>,
    #[serde(borrow)]
    messages: Vec<&'a RawValue>,
    #[serde(borrow, default)]
    tools: Option<&'a RawValue>,
    #[serde(borrow, default)]
    output_format: Option<&'a RawValue>,
    #[serde(borrow, default)]
    output_config: Option<&'a RawValue>,
    #[serde(borrow, default)]
    mcp_servers: Option<&'a RawValue>,
    #[serde(borrow, default)]
    container: Option<&'a RawValue>,
}

/// Anthropic's GA `output_config`: only whether it carries a `format` schema matters.
#[derive(Deserialize)]
struct OutputConfig<'a> {
    #[serde(borrow, default)]
    format: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct ChatBody<'a> {
    #[serde(borrow)]
    messages: Vec<&'a RawValue>,
    #[serde(borrow, default)]
    tools: Option<&'a RawValue>,
    /// The legacy form of `tools`.
    #[serde(borrow, default)]
    functions: Option<&'a RawValue>,
    #[serde(borrow, default)]
    response_format: Option<&'a RawValue>,
    /// vLLM's structured-output and legacy guided-decoding fields.
    #[serde(borrow, default)]
    structured_outputs: Option<&'a RawValue>,
    #[serde(borrow, default)]
    guided_json: Option<&'a RawValue>,
    #[serde(borrow, default)]
    guided_regex: Option<&'a RawValue>,
    #[serde(borrow, default)]
    guided_choice: Option<&'a RawValue>,
    #[serde(borrow, default)]
    guided_grammar: Option<&'a RawValue>,
}

/// A `response_format`: only whether it carries a schema matters.
#[derive(Deserialize)]
struct ResponseFormat<'a> {
    #[serde(borrow, default)]
    json_schema: Option<&'a RawValue>,
}

/// How many definitions a top-level list holds: each element of an array,
/// one for any other value, none for `null` or a missing key.
fn definitions(raw: Option<&RawValue>) -> Result<u64, MessagesError> {
    let Some(raw) = raw.filter(|raw| raw.get().trim() != "null") else {
        return Ok(0);
    };
    if raw.get().trim_start().starts_with('[') {
        let items: Vec<&RawValue> =
            serde_json::from_str(raw.get()).map_err(|_| MessagesError::Malformed)?;
        return Ok(u64::try_from(items.len()).unwrap_or(u64::MAX));
    }
    Ok(1)
}

/// One for an `output_config` carrying a non-null `format` (or a non-object,
/// non-null `output_config`), else none.
fn output_config_format(raw: Option<&RawValue>) -> Result<u64, MessagesError> {
    let Some(raw) = raw.filter(|raw| raw.get().trim() != "null") else {
        return Ok(0);
    };
    if raw.get().trim_start().starts_with('{') {
        let config: OutputConfig<'_> = parse_checked(raw.get(), &["format"])?;
        return Ok(u64::from(
            config
                .format
                .is_some_and(|format| format.get().trim() != "null"),
        ));
    }
    Ok(1)
}

/// One for a `response_format` carrying a `json_schema`, else none.
fn schema(raw: Option<&RawValue>) -> Result<u64, MessagesError> {
    let Some(raw) = raw.filter(|raw| raw.get().trim_start().starts_with('{')) else {
        return Ok(0);
    };
    let format: ResponseFormat<'_> = parse_checked(raw.get(), &["json_schema"])?;
    Ok(u64::from(
        format
            .json_schema
            .is_some_and(|schema| schema.get().trim() != "null"),
    ))
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
    #[serde(borrow, default)]
    content: Option<Content<'a>>,
    /// A participant's name, which some templates render (vLLM, uncapped):
    /// never sent, a non-empty one counted as omitted.
    #[serde(borrow, default)]
    name: Option<&'a RawValue>,
    /// OpenAI's assistant tool calls, the legacy `function_call`, a
    /// `refusal`, a reference to an earlier spoken answer (`audio`) and a
    /// prior turn's reasoning as self-hosted servers read it back
    /// (Ollama's `reasoning`, vLLM's `reasoning_content`): never sent, only
    /// counted as omitted.
    #[serde(borrow, default)]
    tool_calls: Option<&'a RawValue>,
    #[serde(borrow, default)]
    function_call: Option<&'a RawValue>,
    #[serde(borrow, default)]
    refusal: Option<&'a RawValue>,
    #[serde(borrow, default)]
    audio: Option<&'a RawValue>,
    #[serde(borrow, default)]
    reasoning: Option<&'a RawValue>,
    #[serde(borrow, default)]
    reasoning_content: Option<&'a RawValue>,
}

impl Message<'_> {
    /// How many parts beside `content` the message carries.
    fn beside_content(&self) -> Result<u64, MessagesError> {
        let calls = match self.tool_calls {
            Some(calls) => serde_json::from_str::<Vec<&RawValue>>(calls.get())
                .map_err(|_| MessagesError::Malformed)?
                .len(),
            None => 0,
        };
        let named = self.name.is_some_and(|name| {
            let name = name.get().trim();
            name != "null" && name != "\"\""
        });
        let others = usize::from(named)
            + usize::from(self.function_call.is_some())
            + usize::from(self.refusal.is_some())
            + usize::from(self.audio.is_some())
            + usize::from(self.reasoning.is_some())
            + usize::from(self.reasoning_content.is_some());
        Ok(u64::try_from(calls + others).unwrap_or(u64::MAX))
    }
}

/// The text of an Anthropic Messages body: `system` first, then the text
/// blocks of each `user` and `assistant` message. Each tool definition and
/// an `output_format` count in `omitted`, as the model reads them.
pub fn from_messages_body(body: &[u8]) -> Result<Messages, MessagesError> {
    let body: AnthropicBody<'_> = parse_checked(body_text(body)?, ANTHROPIC_BODY_KEYS)?;
    let mut collected = Collected::default();
    collected.omit_n(
        definitions(body.tools)?
            + definitions(body.output_format)?.min(1)
            + output_config_format(body.output_config)?
            + definitions(body.mcp_servers)?
            + definitions(body.container)?.min(1),
    );
    if let Some(system) = body.system {
        push_content(&mut collected, Role::System, system)?;
    }
    for message in body.messages {
        let message: Message<'_> = parse_checked(message.get(), ANTHROPIC_MESSAGE_KEYS)?;
        let role = match message.role.as_ref() {
            "user" => Role::User,
            "assistant" => Role::Assistant,
            _ => return Err(MessagesError::UnknownRole),
        };
        if let Some(content) = message.content {
            push_content(&mut collected, role, content)?;
        }
    }
    Ok(collected.done())
}

/// The text of an OpenAI Chat Completions body: the text parts of each
/// `system`, `developer`, `user` and `assistant` message, in order. `tool`
/// and `function` messages are tool results and are left out; an
/// assistant's `tool_calls`, `function_call`, `refusal`, `audio`,
/// `reasoning` and `reasoning_content` are not content: never sent, each
/// counted in `omitted`. A body with a top-level key a self-hosted server
/// renders into the prompt (`chat_template`, `chat_template_kwargs`,
/// `documents`) is refused, naming it. Each tool and legacy function
/// definition, a `response_format` carrying a `json_schema`, and a
/// message's non-empty `name` count in `omitted`: the model reads them,
/// a callout doesn't.
pub fn from_chat_body(body: &[u8]) -> Result<Messages, MessagesError> {
    let raw = body_text(body)?;
    let rendered = de::DeserializeSeed::deserialize(
        FindsKey(CHAT_RENDERED_UNREAD_KEYS),
        &mut serde_json::Deserializer::from_str(raw),
    )
    .map_err(|_| MessagesError::Malformed)?;
    if let Some(field) = rendered {
        return Err(MessagesError::RenderedUnread { field });
    }
    let body: ChatBody<'_> = parse_checked(raw, CHAT_BODY_KEYS)?;
    let mut collected = Collected::default();
    collected.omit_n(
        definitions(body.tools)?
            + definitions(body.functions)?
            + schema(body.response_format)?
            + definitions(body.structured_outputs)?.min(1)
            + definitions(body.guided_json)?.min(1)
            + definitions(body.guided_regex)?.min(1)
            + definitions(body.guided_choice)?.min(1)
            + definitions(body.guided_grammar)?.min(1),
    );
    for message in body.messages {
        let message: Message<'_> = parse_checked(message.get(), CHAT_MESSAGE_KEYS)?;
        let role = match message.role.as_ref() {
            "system" => Role::System,
            "developer" => Role::Developer,
            "user" => Role::User,
            "assistant" => Role::Assistant,
            "tool" | "function" => {
                collected.omit();
                continue;
            }
            _ => return Err(MessagesError::UnknownRole),
        };
        for _ in 0..message.beside_content()? {
            collected.omit();
        }
        if let Some(content) = message.content {
            push_content(&mut collected, role, content)?;
        }
    }
    Ok(collected.done())
}

#[cfg(test)]
#[path = "messages_tests.rs"]
mod tests;
