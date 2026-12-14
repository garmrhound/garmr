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

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::value::RawValue;

use super::projection::{MAX_PROJECTION_BYTES, MessageText, Messages, Role};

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
        self.omitted = self.omitted.saturating_add(1);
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
                let typed: TypedPart<'_> =
                    serde_json::from_str(part.get()).map_err(|_| MessagesError::Malformed)?;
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

#[derive(Deserialize)]
struct AnthropicBody<'a> {
    #[serde(borrow, default)]
    system: Option<Content<'a>>,
    #[serde(borrow)]
    messages: Vec<Message<'a>>,
}

#[derive(Deserialize)]
struct ChatBody<'a> {
    #[serde(borrow)]
    messages: Vec<Message<'a>>,
}

#[derive(Deserialize)]
struct Message<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
    #[serde(borrow, default)]
    content: Option<Content<'a>>,
    /// OpenAI's assistant tool calls, the legacy `function_call`, a
    /// `refusal` and an earlier audio answer (`audio`, an ID): never sent,
    /// only counted as omitted.
    #[serde(borrow, default)]
    tool_calls: Option<&'a RawValue>,
    #[serde(borrow, default)]
    function_call: Option<&'a RawValue>,
    #[serde(borrow, default)]
    refusal: Option<&'a RawValue>,
    #[serde(borrow, default)]
    audio: Option<&'a RawValue>,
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
        let others = usize::from(self.function_call.is_some())
            + usize::from(self.refusal.is_some())
            + usize::from(self.audio.is_some());
        Ok(u64::try_from(calls + others).unwrap_or(u64::MAX))
    }
}

/// The text of an Anthropic Messages body: `system` first, then the text
/// blocks of each `user` and `assistant` message.
pub fn from_messages_body(body: &[u8]) -> Result<Messages, MessagesError> {
    let body: AnthropicBody<'_> =
        serde_json::from_slice(body).map_err(|_| MessagesError::Malformed)?;
    let mut collected = Collected::default();
    if let Some(system) = body.system {
        push_content(&mut collected, Role::System, system)?;
    }
    for message in body.messages {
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
/// assistant's `tool_calls`, `function_call` and `refusal` are not
/// content: never sent, each counted in `omitted`.
pub fn from_chat_body(body: &[u8]) -> Result<Messages, MessagesError> {
    let body: ChatBody<'_> = serde_json::from_slice(body).map_err(|_| MessagesError::Malformed)?;
    let mut collected = Collected::default();
    for message in body.messages {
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
