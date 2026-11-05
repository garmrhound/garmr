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

use std::{borrow::Cow, fmt};

use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use crate::{error::GatewayError, model_name};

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
            FactsError::TooManyToolUses => "tool max_uses must be at most 1000",
            FactsError::TooDeep => "request body is nested too deeply",
        })
    }
}

impl RequestFacts {
    /// # Errors
    /// [`FactsError::NotJson`] unless the body is one JSON object;
    /// [`FactsError::RepeatedField`] for a repeated top-level or tool field;
    /// [`FactsError::MaxTokens`] unless `max_tokens` is a positive integer;
    /// [`FactsError::TooManyToolUses`] past [`MAX_TOOL_USES`].
    pub fn parse(body: &[u8]) -> Result<Self, FactsError> {
        let mut deserializer = serde_json::Deserializer::from_slice(body);
        let top = deserializer
            .deserialize_map(TopVisitor)
            .and_then(|top| deserializer.end().map(|()| top))
            .map_err(|error| {
                // serde_json's own wording; it is the only error that
                // reaches past 128 levels of nesting.
                if error.to_string().starts_with("recursion limit exceeded") {
                    FactsError::TooDeep
                } else {
                    FactsError::NotJson
                }
            })?;
        if top.repeated {
            return Err(FactsError::RepeatedField);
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
                "model" => {
                    let Label(model) = map.next_value()?;
                    top.repeated |= top.model.replace(model).is_some();
                }
                "max_tokens" => {
                    let Count(max_tokens) = map.next_value()?;
                    let positive = max_tokens.filter(|&count| count > 0);
                    top.repeated |= top.max_tokens.replace(positive).is_some();
                }
                "tools" => {
                    let tools: Tools = map.next_value()?;
                    top.repeated |= tools.repeated;
                    top.repeated |= top.tools.replace(tools).is_some();
                }
                key if EXTERNAL_INPUT_FIELDS.contains(&key) => {
                    map.next_value::<IgnoredAny>()?;
                    top.external_input = true;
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

/// A key, borrowed from the body unless it had escapes.
struct Name<'de>(Cow<'de, str>);

impl<'de> Deserialize<'de> for Name<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NameVisitor;
        impl<'de> Visitor<'de> for NameVisitor {
            type Value = Name<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Name<'de>, E> {
                Ok(Name(Cow::Borrowed(value)))
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Name<'de>, E> {
                Ok(Name(Cow::Owned(value.to_owned())))
            }
        }
        deserializer.deserialize_str(NameVisitor)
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
}

impl Default for Tools {
    fn default() -> Self {
        Self {
            web_searches: ToolUses::None,
            web_fetches: ToolUses::None,
            other_server: false,
            repeated: false,
            oversized: false,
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
                        "type" => {
                            let ToolType(kind) = map.next_value()?;
                            tool.repeated |= tool.kind.replace(kind).is_some();
                        }
                        "max_uses" => {
                            let Count(uses) = map.next_value()?;
                            tool.repeated |= seen_max_uses;
                            seen_max_uses = true;
                            tool.max_uses = uses;
                        }
                        _ => {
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
/// `file_id`, or with a `type` of `url` or `file`.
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
                        "type" => map.next_value::<ExternalType>()?.0,
                        // A tool call's arguments are the client's own JSON,
                        // not content: `{"type":"file"}` there is no file.
                        "input" => {
                            map.next_value::<IgnoredAny>()?;
                            false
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

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(json: &str) -> Result<RequestFacts, FactsError> {
        RequestFacts::parse(json.as_bytes())
    }

    #[test]
    fn reads_the_model_and_max_tokens() {
        // Act
        let facts = parse(r#"{"model":"claude-sonnet-5-5","max_tokens":1024,"messages":[]}"#);

        // Assert
        let expected = RequestFacts {
            model: Some("claude-sonnet-5-5".into()),
            max_tokens: 1024,
            web_searches: ToolUses::None,
            web_fetches: ToolUses::None,
            other_server_tools: false,
            external_input: false,
            beta: false,
        };
        assert_eq!(facts, Ok(expected));
    }

    #[test]
    fn the_model_is_only_a_label() {
        // Act
        let odd = parse(r#"{"model":"bad model\n","max_tokens":1}"#).unwrap();
        let number = parse(r#"{"model":7,"max_tokens":1}"#).unwrap();
        let null = parse(r#"{"model":null,"max_tokens":1}"#).unwrap();
        let missing = parse(r#"{"max_tokens":1}"#).unwrap();

        // Assert
        assert_eq!(odd.model.as_deref(), Some("invalid"));
        assert_eq!(number.model.as_deref(), Some("invalid"));
        assert_eq!(null.model, None);
        assert_eq!(missing.model, None);
    }

    #[test]
    fn max_tokens_must_be_a_positive_integer() {
        for body in [
            r#"{"model":"m"}"#,
            r#"{"max_tokens":0}"#,
            r#"{"max_tokens":-5}"#,
            r#"{"max_tokens":1.5}"#,
            r#"{"max_tokens":"10"}"#,
            r#"{"max_tokens":null}"#,
            r#"{"max_tokens":[1]}"#,
            r#"{"max_tokens":18446744073709551616}"#,
        ] {
            assert_eq!(parse(body), Err(FactsError::MaxTokens), "{body}");
        }
    }

    #[test]
    fn anything_but_one_json_object_is_refused() {
        let bom = "\u{feff}{\"max_tokens\":1}";
        for body in [
            "",
            "not json",
            "[1,2]",
            "\"text\"",
            "{\"max_tokens\":1",
            "null",
            "{} {}",
            bom,
        ] {
            assert_eq!(parse(body), Err(FactsError::NotJson), "{body:?}");
        }
        assert!(
            parse(" \n {\"max_tokens\":1} \n").is_ok(),
            "whitespace is fine"
        );
    }

    #[test]
    fn a_repeated_field_is_refused_rather_than_guessed() {
        // Garmr and Anthropic might each read a different copy.
        for body in [
            r#"{"max_tokens":1,"max_tokens":2}"#,
            r#"{"max_tokens":1,"model":"a","model":"b"}"#,
            r#"{"max_tokens":1,"tools":[],"tools":[]}"#,
            r#"{"max_tokens":1,"tools":[{"type":"web_search_1","max_uses":100,"max_uses":1}]}"#,
            r#"{"max_tokens":1,"tools":[{"type":"custom","type":"web_search_1"}]}"#,
        ] {
            assert_eq!(parse(body), Err(FactsError::RepeatedField), "{body}");
        }
    }

    #[test]
    fn server_tool_limits_are_summed_by_kind() {
        // Arrange
        let body = r#"{"max_tokens":1,"tools":[
            {"type":"web_search_20260209","name":"web_search","max_uses":3},
            {"type":"web_search_20250305","name":"search_two","max_uses":2},
            {"type":"web_fetch_20260209","name":"web_fetch"},
            {"name":"get_weather","input_schema":{"type":"object"}}
        ]}"#;

        // Act
        let facts = parse(body).unwrap();

        // Assert
        assert_eq!(facts.web_searches, ToolUses::AtMost(5));
        assert_eq!(facts.web_fetches, ToolUses::Unlimited);
        assert!(!facts.other_server_tools);
        assert!(facts.external_input, "search and fetch results add input");
    }

    #[test]
    fn one_unlimited_tool_makes_the_kind_unlimited() {
        // Arrange
        let body = r#"{"max_tokens":1,"tools":[
            {"type":"web_search_20260209","max_uses":3},
            {"type":"web_search_20250305"}
        ]}"#;

        // Act + Assert
        assert_eq!(parse(body).unwrap().web_searches, ToolUses::Unlimited);
    }

    #[test]
    fn malformed_max_uses_count_as_unlimited_and_huge_ones_are_refused() {
        // Act
        let malformed =
            parse(r#"{"max_tokens":1,"tools":[{"type":"web_search_1","max_uses":"lots"}]}"#);
        let huge = parse(
            r#"{"max_tokens":1,"tools":[{"type":"web_search_1","max_uses":18000000000000000000}]}"#,
        );
        let summed = parse(
            r#"{"max_tokens":1,"tools":[{"type":"web_fetch_1","max_uses":600},{"type":"web_fetch_2","max_uses":600}]}"#,
        );
        let at_limit =
            parse(r#"{"max_tokens":1,"tools":[{"type":"web_fetch_1","max_uses":1000}]}"#);

        // Assert
        assert_eq!(malformed.unwrap().web_searches, ToolUses::Unlimited);
        assert_eq!(huge, Err(FactsError::TooManyToolUses));
        assert_eq!(summed, Err(FactsError::TooManyToolUses));
        assert_eq!(at_limit.unwrap().web_fetches, ToolUses::AtMost(1000));
    }

    #[test]
    fn tool_kinds_are_told_apart() {
        // Arrange
        let with = |kind: &str| format!(r#"{{"max_tokens":1,"tools":[{{"type":"{kind}"}}]}}"#);

        for kind in [
            "custom",
            "bash_20250124",
            "text_editor_20250728",
            "computer_20251124",
            "memory_20250818",
        ] {
            // Act
            let facts = parse(&with(kind)).unwrap();

            // Assert
            assert!(
                !facts.other_server_tools && !facts.external_input,
                "{kind} is client-run"
            );
        }
        for kind in [
            "code_execution_20250825",
            "tool_search_tool_regex_20251119",
            "mcp_toolset",
            "brand_new_tool_20270101",
        ] {
            let facts = parse(&with(kind)).unwrap();

            assert!(
                facts.other_server_tools && facts.external_input,
                "{kind} is server-run"
            );
        }
    }

    #[test]
    fn input_from_outside_the_body_is_noticed_however_it_is_spelled() {
        // Arrange
        let cases = [
            r#"{"type":"document","source":{"type":"file","file_id":"file_1"}}"#,
            r#"{"type":"image","source":{"type":"url","url":"https://x/y.png"}}"#,
            r#"{"type":"document","source":{"type":"url","url":"https://x"}}"#,
            r#"{"type":"tool_result","content":[{"type":"document","source":{"file_id":"f"}}]}"#,
        ];

        for block in cases {
            let body =
                format!(r#"{{"max_tokens":1,"messages":[{{"role":"user","content":[{block}]}}]}}"#);

            // Act + Assert
            assert!(parse(&body).unwrap().external_input, "{block}");
        }
        for body in [
            r#"{"max_tokens":1,"mcp_servers":[]}"#,
            r#"{"max_tokens":1,"container":"c"}"#,
            r#"{"max_tokens":1,"system":[{"type":"text","text":"x","citations":{"type":"url"}}]}"#,
        ] {
            assert!(parse(body).unwrap().external_input, "{body}");
        }
    }

    #[test]
    fn inline_content_is_not_external() {
        // Arrange: base64 and text sources, and "url" as a mere value.
        let body = r#"{"max_tokens":1,"system":"see url","messages":[{"role":"user","content":[
            {"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}},
            {"type":"document","source":{"type":"text","media_type":"text/plain","data":"hi"}},
            {"type":"text","text":"url file file_id"}
        ]}]}"#;

        // Act + Assert
        assert!(!parse(body).unwrap().external_input);
    }

    #[test]
    fn a_wide_tools_array_is_summarised_without_keeping_it() {
        // Arrange: about 2 million non-tool elements.
        let body = format!(
            r#"{{"max_tokens":1,"tools":[{}0]}}"#,
            "0,".repeat(2_000_000)
        );

        // Act
        let facts = parse(&body).unwrap();

        // Assert
        assert_eq!(facts.web_searches, ToolUses::None);
        assert!(!facts.external_input);
    }

    #[test]
    fn every_json_type_is_accepted_where_a_field_is_read() {
        // Arrange: odd but valid JSON in each position the parser reads.
        let values = [
            r#"true"#,
            r#"null"#,
            r#"1.5"#,
            r#"-3"#,
            r#""s""#,
            r#"[1,{"a":[]}]"#,
            r#"{"a":{"b":1}}"#,
            r#"7"#,
        ];

        for value in values {
            let bodies = [
                format!(r#"{{"max_tokens":1,"model":{value}}}"#),
                format!(r#"{{"max_tokens":1,"tools":{value}}}"#),
                format!(r#"{{"max_tokens":1,"tools":[{value}]}}"#),
                format!(r#"{{"max_tokens":1,"tools":[{{"type":{value},"max_uses":{value}}}]}}"#),
                format!(r#"{{"max_tokens":1,"messages":[{{"type":{value},"x":{value}}}]}}"#),
                format!(r#"{{"max_tokens":1,"system":{value}}}"#),
            ];
            for body in bodies {
                // Act
                let facts = parse(&body);

                // Assert: it parses (or is a clear 400), never panics.
                assert!(facts.is_ok(), "{body}: {facts:?}");
            }
        }
    }

    #[test]
    fn a_tool_type_that_is_not_a_string_is_treated_as_server_side() {
        for kind in ["7", "true", "{}", "[]"] {
            // Act
            let facts = parse(&format!(
                r#"{{"max_tokens":1,"tools":[{{"type":{kind}}}]}}"#
            ))
            .unwrap();

            // Assert: never assumed free.
            assert!(facts.other_server_tools, "{kind}");
        }
    }

    #[test]
    fn a_tool_call_input_is_not_mistaken_for_content() {
        // Arrange: an agent replays a call whose arguments look like a source.
        let body = r#"{"max_tokens":1,"messages":[{"role":"assistant","content":[
            {"type":"tool_use","id":"t1","name":"open","input":{"type":"file","file_id":"x"}}
        ]}]}"#;

        // Act + Assert
        assert!(!parse(body).unwrap().external_input);
    }

    #[test]
    fn an_oversized_max_uses_is_refused_even_beside_an_unlimited_tool() {
        // Act
        let facts = parse(
            r#"{"max_tokens":1,"tools":[{"type":"web_search_1","max_uses":5000},{"type":"web_search_2"}]}"#,
        );

        // Assert
        assert_eq!(facts, Err(FactsError::TooManyToolUses));
    }

    #[test]
    fn nesting_past_the_limit_has_its_own_message() {
        // Arrange
        let deep = format!(
            r#"{{"max_tokens":1,"system":{}0{}}}"#,
            "[".repeat(200),
            "]".repeat(200)
        );

        // Act + Assert
        assert_eq!(parse(&deep), Err(FactsError::TooDeep));
    }
}
