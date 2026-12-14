//! What the gateway needs from a request body before sending it, read in one
//! streaming serde pass that keeps no JSON values: memory stays small
//! whatever the body holds (up to 32 MiB).
//!
//! Besides `model`, `max_tokens` and the server tools offered, it notes
//! whether input can arrive from **outside the body**: a file or URL source,
//! MCP servers, a container, or a server-side tool whose results are added
//! to the prompt. Such a request can't be sized from its bytes, so its
//! estimate assumes the whole context window. Keys and values are compared
//! after JSON unescaping, so `"file_id"` is seen as `file_id`.
//!
//! An upstream may match keys case-insensitively, as Go's `encoding/json`
//! does (last match wins), so a key Garmr reads spelled another way
//! (`provider::json::is_lookalike`) could be what the upstream reads. At the
//! top level and in a tool definition, whose fields Anthropic fixes, such a
//! spelling is refused, as on `/v1/chat/completions`. In content, which is
//! the client's own shape at any depth, an odd-case `type` or `file_id` is
//! sized as input from outside the body, and an odd-case `input` is searched
//! like any other field.

use std::fmt;

use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use crate::{
    error::GatewayError,
    model_name,
    provider::json::{Name, is_lookalike, is_too_deep},
};

/// Tool types billed per use, by prefix (`web_search_20260209`, …).
const WEB_SEARCH_TOOL: &str = "web_search_";
const WEB_FETCH_TOOL: &str = "web_fetch_";
/// Anthropic-defined tools that the *client* runs: their results come back
/// in a later request's body, so they add nothing unseen.
const CLIENT_TOOL_PREFIXES: [&str; 4] = ["bash_", "text_editor_", "computer_", "memory_"];
const CUSTOM_TOOL: &str = "custom";
/// Top-level fields that pull input in from elsewhere.
const EXTERNAL_INPUT_FIELDS: [&str; 2] = ["mcp_servers", "container"];
/// Content sources whose bytes aren't in the body.
const EXTERNAL_SOURCE_TYPES: [&str; 2] = ["url", "file"];
const FILE_ID_FIELD: &str = "file_id";
const TYPE_FIELD: &str = "type";
const INPUT_FIELD: &str = "input";
const MODEL_FIELD: &str = "model";
const MAX_TOKENS_FIELD: &str = "max_tokens";
const TOOLS_FIELD: &str = "tools";
const MAX_USES_FIELD: &str = "max_uses";
/// The top-level fields Garmr reads.
const TOP_LEVEL_FIELDS: [&str; 5] = [
    MODEL_FIELD,
    MAX_TOKENS_FIELD,
    TOOLS_FIELD,
    EXTERNAL_INPUT_FIELDS[0],
    EXTERNAL_INPUT_FIELDS[1],
];
/// The tool fields Garmr reads.
const TOOL_FIELDS: [&str; 2] = [TYPE_FIELD, MAX_USES_FIELD];
/// The most `max_uses` a request may give one kind of server tool.
pub const MAX_TOOL_USES: u64 = 1_000;

/// The parts of a Messages request that size its estimate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFacts {
    /// The requested model, as a [`model_name::label`]. Client-supplied:
    /// used to size the estimate, never to price the response.
    pub model: Option<String>,
    /// The most output tokens the request allows. Always above zero.
    pub max_tokens: u64,
    /// Web searches allowed, summed over web-search tools.
    pub web_searches: ToolUses,
    pub web_fetches: ToolUses,
    /// A server-side tool other than web search or fetch (code execution,
    /// tool search, an MCP toolset, or a type Garmr doesn't know).
    pub other_server_tools: bool,
    /// Input can come from outside the body: a file or URL source, MCP
    /// servers, a container, or any server-side tool's results.
    pub external_input: bool,
    /// The request carries `anthropic-beta`, which can raise a model's
    /// context and output limits. Set by the proxy from the headers.
    pub beta: bool,
}

/// How many times a server tool may run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolUses {
    /// The tool isn't offered.
    None,
    /// At most this many uses, from `max_uses`.
    AtMost(u64),
    /// Offered without a usable `max_uses`: the configured default applies.
    Unlimited,
}

/// Why a body can't be sent. Each maps to a 400 with a static message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FactsError {
    #[error("request body is not a JSON object")]
    NotJson,
    #[error("max_tokens is required and must be a positive integer")]
    MaxTokens,
    /// Garmr and Anthropic might read different copies of a repeated field.
    #[error("request body repeats a field")]
    RepeatedField,
    /// A top-level or tool field Garmr reads, spelled another way: an
    /// upstream matching keys case-insensitively might read it instead.
    #[error("request body spells a known field in another case")]
    OddCaseField,
    #[error("tool max_uses is too large")]
    TooManyToolUses,
    /// Past serde_json's 128 levels of nesting.
    #[error("request body is nested too deeply")]
    TooDeep,
}

impl From<FactsError> for GatewayError {
    fn from(error: FactsError) -> Self {
        Self::BadRequest(match error {
            FactsError::NotJson => "request body is not a JSON object",
            FactsError::MaxTokens => "max_tokens is required and must be a positive integer",
            FactsError::RepeatedField => "request body repeats a field",
            FactsError::OddCaseField => "request body spells a known field in another case",
            FactsError::TooManyToolUses => "tool max_uses must be at most 1000",
            FactsError::TooDeep => "request body is nested too deeply",
        })
    }
}

impl RequestFacts {
    /// # Errors
    /// [`FactsError::NotJson`] unless the body is one JSON object;
    /// [`FactsError::RepeatedField`] for a repeated top-level or tool field;
    /// [`FactsError::OddCaseField`] for another spelling of one;
    /// [`FactsError::MaxTokens`] unless `max_tokens` is a positive integer;
    /// [`FactsError::TooManyToolUses`] past [`MAX_TOOL_USES`].
    pub fn parse(body: &[u8]) -> Result<Self, FactsError> {
        let mut deserializer = serde_json::Deserializer::from_slice(body);
        let top = deserializer
            .deserialize_map(TopVisitor)
            .and_then(|top| deserializer.end().map(|()| top))
            .map_err(|error| {
                if is_too_deep(&error) {
                    FactsError::TooDeep
                } else {
                    FactsError::NotJson
                }
            })?;
        if top.repeated {
            return Err(FactsError::RepeatedField);
        }
        if top.odd_case || top.tools.is_some_and(|tools| tools.odd_case) {
            return Err(FactsError::OddCaseField);
        }
        let max_tokens = top.max_tokens.flatten().ok_or(FactsError::MaxTokens)?;
        let tools = top.tools.unwrap_or_default();
        let too_many = |uses: ToolUses| matches!(uses, ToolUses::AtMost(n) if n > MAX_TOOL_USES);
        if tools.oversized || too_many(tools.web_searches) || too_many(tools.web_fetches) {
            return Err(FactsError::TooManyToolUses);
        }
        let server_tools = tools.web_searches != ToolUses::None
            || tools.web_fetches != ToolUses::None
            || tools.other_server;
        Ok(Self {
            model: top.model.flatten(),
            max_tokens,
            web_searches: tools.web_searches,
            web_fetches: tools.web_fetches,
            other_server_tools: tools.other_server,
            external_input: top.external_input || server_tools,
            beta: false,
        })
    }
}

impl ToolUses {
    /// Adds one tool's `max_uses`; a tool without one (or with a malformed
    /// one) is unlimited.
    fn plus(self, max_uses: Option<u64>) -> Self {
        match (self, max_uses) {
            (Self::Unlimited, _) | (_, None) => Self::Unlimited,
            (Self::None, Some(uses)) => Self::AtMost(uses),
            (Self::AtMost(total), Some(uses)) => Self::AtMost(total.saturating_add(uses)),
        }
    }

    /// The number of uses to assume, with `default` for an unlimited tool.
    #[must_use]
    pub fn or_default(self, default: u64) -> u64 {
        match self {
            Self::None => 0,
            Self::AtMost(uses) => uses,
            Self::Unlimited => default,
        }
    }
}

// ---- The streaming pass ----
//
// Each visitor below reads only what it needs and skips the rest with
// `IgnoredAny`, which allocates nothing. A field seen twice sets `repeated`
// rather than failing the parse, so the caller can say why.

/// The top level of the body.
#[derive(Default)]
struct Top {
    /// `Some(None)`: present but not a string.
    model: Option<Option<String>>,
    /// `Some(None)`: present but not a positive integer.
    max_tokens: Option<Option<u64>>,
    tools: Option<Tools>,
    external_input: bool,
    repeated: bool,
    /// Another spelling of a top-level field Garmr reads.
    odd_case: bool,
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
            match key.as_ref() {
                MODEL_FIELD => {
                    let Label(model) = map.next_value()?;
                    top.repeated |= top.model.replace(model).is_some();
                }
                MAX_TOKENS_FIELD => {
                    let Count(max_tokens) = map.next_value()?;
                    let positive = max_tokens.filter(|&count| count > 0);
                    top.repeated |= top.max_tokens.replace(positive).is_some();
                }
                TOOLS_FIELD => {
                    let tools: Tools = map.next_value()?;
                    top.repeated |= tools.repeated;
                    top.repeated |= top.tools.replace(tools).is_some();
                }
                key if EXTERNAL_INPUT_FIELDS.contains(&key) => {
                    map.next_value::<IgnoredAny>()?;
                    top.external_input = true;
                }
                key if TOP_LEVEL_FIELDS
                    .iter()
                    .any(|field| is_lookalike(key, field)) =>
                {
                    map.next_value::<IgnoredAny>()?;
                    top.odd_case = true;
                }
                _ => {
                    let Scan(external) = map.next_value()?;
                    top.external_input |= external;
                }
            }
        }
        Ok(top)
    }
}

/// Defines a lenient visitor: `$on_str` for a string, `$on_u64` for a
/// non-negative integer, `$other` for anything else (drained unread).
macro_rules! lenient {
    ($name:ident, $value:ty, $other:expr, str => $on_str:expr, u64 => $on_u64:expr) => {
        lenient!($name, $value, $other, str => $on_str, u64 => $on_u64, null => $other);
    };
    ($name:ident, $value:ty, $other:expr, str => $on_str:expr, u64 => $on_u64:expr, null => $on_null:expr) => {
        struct $name($value);

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> Visitor<'de> for V {
                    type Value = $name;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("any JSON value")
                    }
                    fn visit_str<E: de::Error>(self, value: &str) -> Result<$name, E> {
                        Ok($name(($on_str)(value)))
                    }
                    fn visit_u64<E: de::Error>(self, value: u64) -> Result<$name, E> {
                        Ok($name(($on_u64)(value)))
                    }
                    fn visit_i64<E: de::Error>(self, _: i64) -> Result<$name, E> {
                        Ok($name($other))
                    }
                    fn visit_f64<E: de::Error>(self, _: f64) -> Result<$name, E> {
                        Ok($name($other))
                    }
                    fn visit_bool<E: de::Error>(self, _: bool) -> Result<$name, E> {
                        Ok($name($other))
                    }
                    fn visit_unit<E: de::Error>(self) -> Result<$name, E> {
                        Ok($name($on_null))
                    }
                    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<$name, A::Error> {
                        while seq.next_element::<IgnoredAny>()?.is_some() {}
                        Ok($name($other))
                    }
                    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<$name, A::Error> {
                        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                        Ok($name($other))
                    }
                }
                deserializer.deserialize_any(V)
            }
        }
    };
}

// `model`: a string becomes its label (computed on the text as read, so a
// huge string is never kept); `null` is no model; anything else `invalid`.
lenient!(Label, Option<String>, Some(model_name::label("")),
    str => |model: &str| Some(model_name::label(model)),
    u64 => |_| Some(model_name::label("")),
    null => None);

// A count: a non-negative integer, or `None` for anything else.
lenient!(Count, Option<u64>, None, str => |_: &str| None, u64 => Some);

// Whether a `type` value names a content source that isn't in the body.
lenient!(ExternalType, bool, false,
    str => |kind: &str| EXTERNAL_SOURCE_TYPES.contains(&kind),
    u64 => |_| false);

// What kind of tool a `type` names.
lenient!(ToolType, ToolKind, ToolKind::OtherServer,
    str => ToolKind::of,
    u64 => |_| ToolKind::OtherServer);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolKind {
    Client,
    WebSearch,
    WebFetch,
    /// Any other server-side tool, including types Garmr doesn't know:
    /// assumed to add input, never assumed free.
    OtherServer,
}

impl ToolKind {
    fn of(kind: &str) -> Self {
        if kind == CUSTOM_TOOL || CLIENT_TOOL_PREFIXES.iter().any(|p| kind.starts_with(p)) {
            Self::Client
        } else if kind.starts_with(WEB_SEARCH_TOOL) {
            Self::WebSearch
        } else if kind.starts_with(WEB_FETCH_TOOL) {
            Self::WebFetch
        } else {
            Self::OtherServer
        }
    }
}

/// The `tools` array, summarised.
#[derive(Debug, Clone, Copy)]
struct Tools {
    web_searches: ToolUses,
    web_fetches: ToolUses,
    other_server: bool,
    repeated: bool,
    /// One tool's own `max_uses` is over the cap (checked per tool, so an
    /// unlimited tool beside it can't hide it).
    oversized: bool,
    /// Another spelling of a tool field Garmr reads.
    odd_case: bool,
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            web_searches: ToolUses::None,
            web_fetches: ToolUses::None,
            other_server: false,
            repeated: false,
            oversized: false,
            odd_case: false,
        }
    }
}

impl<'de> Deserialize<'de> for Tools {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ToolsVisitor;
        impl<'de> Visitor<'de> for ToolsVisitor {
            type Value = Tools;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an array of tools")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Tools, A::Error> {
                let mut tools = Tools::default();
                while let Some(tool) = seq.next_element::<Tool>()? {
                    tools.repeated |= tool.repeated;
                    tools.odd_case |= tool.odd_case;
                    tools.oversized |= tool.max_uses.is_some_and(|uses| uses > MAX_TOOL_USES);
                    // A tool without a type is a client tool. Tool
                    // definitions aren't searched for external input: none
                    // takes a file or URL today, and every server-side tool
                    // already counts as external. Revisit if one gains one.
                    match tool.kind.unwrap_or(ToolKind::Client) {
                        ToolKind::Client => {}
                        ToolKind::WebSearch => {
                            tools.web_searches = tools.web_searches.plus(tool.max_uses);
                        }
                        ToolKind::WebFetch => {
                            tools.web_fetches = tools.web_fetches.plus(tool.max_uses);
                        }
                        ToolKind::OtherServer => tools.other_server = true,
                    }
                }
                Ok(tools)
            }
            // Anything but an array offers no tools (Anthropic rejects it).
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Tools, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(Tools::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Tools, E> {
                Ok(Tools::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Tools, E> {
                Ok(Tools::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Tools, E> {
                Ok(Tools::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Tools, E> {
                Ok(Tools::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Tools, E> {
                Ok(Tools::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Tools, E> {
                Ok(Tools::default())
            }
        }
        deserializer.deserialize_any(ToolsVisitor)
    }
}

/// One tool definition: only `type` and `max_uses` are read.
#[derive(Default)]
struct Tool {
    kind: Option<ToolKind>,
    /// `None`: missing or unusable, so unlimited.
    max_uses: Option<u64>,
    repeated: bool,
    /// Another spelling of `type` or `max_uses`.
    odd_case: bool,
}

impl<'de> Deserialize<'de> for Tool {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ToolVisitor;
        impl<'de> Visitor<'de> for ToolVisitor {
            type Value = Tool;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a tool")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Tool, A::Error> {
                let mut tool = Tool::default();
                let mut seen_max_uses = false;
                while let Some(Name(key)) = map.next_key()? {
                    match key.as_ref() {
                        TYPE_FIELD => {
                            let ToolType(kind) = map.next_value()?;
                            tool.repeated |= tool.kind.replace(kind).is_some();
                        }
                        MAX_USES_FIELD => {
                            let Count(uses) = map.next_value()?;
                            tool.repeated |= seen_max_uses;
                            seen_max_uses = true;
                            tool.max_uses = uses;
                        }
                        key => {
                            tool.odd_case |=
                                TOOL_FIELDS.iter().any(|field| is_lookalike(key, field));
                            map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(tool)
            }
            // A tool that isn't an object: Anthropic rejects it; count it as
            // a client tool.
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Tool, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(Tool::default())
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Tool, E> {
                Ok(Tool::default())
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Tool, E> {
                Ok(Tool::default())
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Tool, E> {
                Ok(Tool::default())
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Tool, E> {
                Ok(Tool::default())
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Tool, E> {
                Ok(Tool::default())
            }
            fn visit_unit<E: de::Error>(self) -> Result<Tool, E> {
                Ok(Tool::default())
            }
        }
        deserializer.deserialize_any(ToolVisitor)
    }
}

/// Any value, searched for input from outside the body: an object with a
/// `file_id`, or with a `type` of `url` or `file`, or with another spelling
/// of either key (an upstream might read it: assume the worst).
struct Scan(bool);

impl<'de> Deserialize<'de> for Scan {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ScanVisitor;
        impl<'de> Visitor<'de> for ScanVisitor {
            type Value = Scan;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Scan, A::Error> {
                let mut external = false;
                while let Some(Name(key)) = map.next_key()? {
                    external |= match key.as_ref() {
                        FILE_ID_FIELD => {
                            map.next_value::<IgnoredAny>()?;
                            true
                        }
                        TYPE_FIELD => map.next_value::<ExternalType>()?.0,
                        // A tool call's arguments are the client's own JSON,
                        // not content: `{"type":"file"}` there is no file.
                        // Only the exact spelling: an odd-case `input` is
                        // searched below like any other field.
                        INPUT_FIELD => {
                            map.next_value::<IgnoredAny>()?;
                            false
                        }
                        key if is_lookalike(key, TYPE_FIELD)
                            || is_lookalike(key, FILE_ID_FIELD) =>
                        {
                            map.next_value::<IgnoredAny>()?;
                            true
                        }
                        _ => map.next_value::<Scan>()?.0,
                    };
                }
                Ok(Scan(external))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Scan, A::Error> {
                let mut external = false;
                while let Some(Scan(inner)) = seq.next_element()? {
                    external |= inner;
                }
                Ok(Scan(external))
            }
            fn visit_str<E: de::Error>(self, _: &str) -> Result<Scan, E> {
                Ok(Scan(false))
            }
            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Scan, E> {
                Ok(Scan(false))
            }
            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Scan, E> {
                Ok(Scan(false))
            }
            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Scan, E> {
                Ok(Scan(false))
            }
            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Scan, E> {
                Ok(Scan(false))
            }
            fn visit_unit<E: de::Error>(self) -> Result<Scan, E> {
                Ok(Scan(false))
            }
        }
        deserializer.deserialize_any(ScanVisitor)
    }
}
