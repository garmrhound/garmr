//! Pure MCP revision `2026-07-28` Streamable HTTP request parser and validator
//! (ADR 0009 sections 1–4 and 7).
//!
//! No I/O, no router wiring, and no argument values kept or logged.

use std::{borrow::Cow, fmt};

use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header::ORIGIN};
use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use crate::provider::json::{Name, is_lookalike};

const TOP_LEVEL_FIELDS: [&str; 4] = ["jsonrpc", "id", "method", "params"];
const PARAMS_FIELDS: [&str; 3] = ["name", "uri", "ref"];
const REF_FIELDS: [&str; 3] = ["type", "name", "uri"];

/// The single MCP protocol revision Garmr serves.
pub const SUPPORTED_PROTOCOL_VERSION: &str = "2026-07-28";

/// Supported protocol versions returned in `-32022` `data.supported`.
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 1] = [SUPPORTED_PROTOCOL_VERSION];

/// `MCP-Protocol-Version` header (lowercase canonical `HeaderName`).
pub const HEADER_PROTOCOL_VERSION: HeaderName = HeaderName::from_static("mcp-protocol-version");

/// `Mcp-Method` header (lowercase canonical `HeaderName`).
pub const HEADER_MCP_METHOD: HeaderName = HeaderName::from_static("mcp-method");

/// `Mcp-Name` header (lowercase canonical `HeaderName`).
pub const HEADER_MCP_NAME: HeaderName = HeaderName::from_static("mcp-name");

/// `Mcp-Session-Id` header, ignored and never forwarded on `2026-07-28`.
pub const HEADER_MCP_SESSION_ID: HeaderName = HeaderName::from_static("mcp-session-id");

/// Prefix of the bounded `Mcp-Param-*` header family (lowercase canonical).
pub const MCP_PARAM_HEADER_PREFIX: &str = "mcp-param-";

/// Maximum number of `Mcp-Param-*` headers permitted on a single request.
pub const MAX_MCP_PARAM_HEADERS: usize = 32;

/// Maximum byte length of any single `Mcp-Param-*` header value (8 KiB).
pub const MAX_MCP_PARAM_VALUE_BYTES: usize = 8 * 1024;

/// JSON-RPC 2.0 parse error.
pub const JSONRPC_PARSE_ERROR: i32 = -32700;

/// JSON-RPC 2.0 invalid request.
pub const JSONRPC_INVALID_REQUEST: i32 = -32600;

/// JSON-RPC 2.0 method not found (also MCP `2026-07-28` removed/undefined methods).
pub const JSONRPC_METHOD_NOT_FOUND: i32 = -32601;

/// MCP `2026-07-28` `HeaderMismatch` (missing required header, malformed sentinel, or body mismatch).
pub const JSONRPC_HEADER_MISMATCH: i32 = -32020;

/// MCP `2026-07-28` `UnsupportedProtocolVersion`.
pub const JSONRPC_UNSUPPORTED_PROTOCOL_VERSION: i32 = -32022;

/// Garmr's own refusal code, outside the JSON-RPC / MCP reserved range (`-32768..=-32000`).
pub const JSONRPC_GARMR_REFUSED: i32 = -31000;

const BASE64_SENTINEL_PREFIX: &str = "=?base64?";
const BASE64_SENTINEL_SUFFIX: &str = "?=";

/// JSON-RPC 2.0 request identifier (string or integer number).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JsonRpcId {
    String(String),
    /// Integer JSON number (`i64` or `u64`); fractional and scientific-notation
    /// numbers are refused so an echoed `id` always matches the one sent.
    Number(serde_json::Number),
}

/// Forwardable MCP `2026-07-28` methods (subject to allowlist checks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum McpMethod {
    ServerDiscover,
    ToolsList,
    ToolsCall,
    ResourcesList,
    ResourcesRead,
    ResourcesTemplatesList,
    PromptsList,
    PromptsGet,
    CompletionComplete,
}

impl McpMethod {
    /// The wire method name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ServerDiscover => "server/discover",
            Self::ToolsList => "tools/list",
            Self::ToolsCall => "tools/call",
            Self::ResourcesList => "resources/list",
            Self::ResourcesRead => "resources/read",
            Self::ResourcesTemplatesList => "resources/templates/list",
            Self::PromptsList => "prompts/list",
            Self::PromptsGet => "prompts/get",
            Self::CompletionComplete => "completion/complete",
        }
    }

    /// Whether MCP `2026-07-28` requires an `Mcp-Name` header for this method.
    #[must_use]
    pub const fn requires_mcp_name(self) -> bool {
        matches!(
            self,
            Self::ToolsCall | Self::ResourcesRead | Self::PromptsGet
        )
    }
}

/// Target named by an MCP request, without any argument values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpTarget {
    /// Server-level operation (`server/discover` and list methods).
    Server,
    /// Tool name (`tools/call`).
    Tool(String),
    /// Resource URI (`resources/read` or `completion/complete` for `ref/resource`).
    Resource(String),
    /// Prompt name (`prompts/get` or `completion/complete` for `ref/prompt`).
    Prompt(String),
}

impl McpTarget {
    fn header_name_value(&self) -> Option<&str> {
        match self {
            Self::Server => None,
            Self::Tool(name) | Self::Resource(name) | Self::Prompt(name) => Some(name.as_str()),
        }
    }
}

/// Validated facts extracted from an MCP `2026-07-28` POST request.
///
/// Argument values (`params.arguments`, `params.argument`, `Mcp-Param-*` values)
/// are never stored here and never appear in `Debug` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpRequestFacts {
    id: JsonRpcId,
    method: McpMethod,
    target: McpTarget,
    param_header_count: usize,
}

impl McpRequestFacts {
    /// JSON-RPC request `id`.
    #[must_use]
    pub fn id(&self) -> &JsonRpcId {
        &self.id
    }

    /// Validated MCP method.
    #[must_use]
    pub const fn method(&self) -> McpMethod {
        self.method
    }

    /// Validated target (server, tool, resource URI, or prompt).
    #[must_use]
    pub fn target(&self) -> &McpTarget {
        &self.target
    }

    /// Number of `Mcp-Param-*` headers present on the request.
    #[must_use]
    pub const fn param_header_count(&self) -> usize {
        self.param_header_count
    }
}

/// Cause of an MCP `-32020` `HeaderMismatch` rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeaderMismatchKind {
    MissingMethod,
    MissingName,
    UnexpectedName,
    MethodMismatch,
    NameMismatch,
    DuplicateHeader,
    InvalidHeaderValue,
    MalformedBase64,
}

/// Cause of an `Mcp-Param-*` bound rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamHeaderLimitKind {
    TooManyHeaders,
    ValueTooLarge,
}

/// Cause of a JSON-RPC 2.0 structural rejection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidJsonRpcKind {
    NotAnObject,
    InvalidVersion,
    MissingMethod,
    InvalidId,
    MissingId,
    InvalidParams,
    MissingTarget,
    DuplicateKey,
    LookalikeKey,
}

/// Typed refusal produced by [`parse_request`].
///
/// Carries only static error metadata; never echoes request text, header values,
/// or secrets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireRejection {
    OriginForbidden,
    HttpMethodNotAllowed,
    MissingProtocolVersion,
    UnsupportedProtocolVersion,
    HeaderMismatch(HeaderMismatchKind),
    ParamHeaderLimitExceeded(ParamHeaderLimitKind),
    MalformedJson,
    InvalidJsonRpc(InvalidJsonRpcKind),
    MethodNotAllowed,
    MethodNotFound,
}

impl WireRejection {
    /// HTTP status code required by ADR 0009 and MCP `2026-07-28`.
    #[must_use]
    pub const fn http_status(self) -> StatusCode {
        match self {
            Self::OriginForbidden | Self::MethodNotAllowed => StatusCode::FORBIDDEN,
            Self::HttpMethodNotAllowed => StatusCode::METHOD_NOT_ALLOWED,
            Self::MissingProtocolVersion
            | Self::UnsupportedProtocolVersion
            | Self::HeaderMismatch(_)
            | Self::ParamHeaderLimitExceeded(_)
            | Self::MalformedJson
            | Self::InvalidJsonRpc(_) => StatusCode::BAD_REQUEST,
            Self::MethodNotFound => StatusCode::NOT_FOUND,
        }
    }

    /// JSON-RPC 2.0 / MCP error code required by ADR 0009 and MCP `2026-07-28`.
    #[must_use]
    pub const fn jsonrpc_code(self) -> i32 {
        match self {
            Self::OriginForbidden | Self::MethodNotAllowed => JSONRPC_GARMR_REFUSED,
            Self::HttpMethodNotAllowed
            | Self::ParamHeaderLimitExceeded(_)
            | Self::InvalidJsonRpc(_) => JSONRPC_INVALID_REQUEST,
            Self::MissingProtocolVersion | Self::HeaderMismatch(_) => JSONRPC_HEADER_MISMATCH,
            Self::UnsupportedProtocolVersion => JSONRPC_UNSUPPORTED_PROTOCOL_VERSION,
            Self::MalformedJson => JSONRPC_PARSE_ERROR,
            Self::MethodNotFound => JSONRPC_METHOD_NOT_FOUND,
        }
    }

    /// `Allow` response header when required (`405 Method Not Allowed`).
    #[must_use]
    pub const fn allow_header(self) -> Option<&'static str> {
        match self {
            Self::HttpMethodNotAllowed => Some("POST"),
            _ => None,
        }
    }

    /// Supported protocol versions for `-32022` `data.supported`.
    #[must_use]
    pub const fn supported_versions(self) -> Option<&'static [&'static str]> {
        match self {
            Self::UnsupportedProtocolVersion => Some(&SUPPORTED_PROTOCOL_VERSIONS),
            _ => None,
        }
    }

    /// Static client-facing error message.
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::OriginForbidden => "origin is not allowed",
            Self::HttpMethodNotAllowed => "method not allowed: use POST",
            Self::MissingProtocolVersion => "missing required MCP-Protocol-Version header",
            Self::UnsupportedProtocolVersion => "unsupported MCP protocol version",
            Self::HeaderMismatch(HeaderMismatchKind::MissingMethod) => {
                "missing required Mcp-Method header"
            }
            Self::HeaderMismatch(HeaderMismatchKind::MissingName) => {
                "missing required Mcp-Name header"
            }
            Self::HeaderMismatch(HeaderMismatchKind::UnexpectedName) => {
                "unexpected Mcp-Name header for this MCP method"
            }
            Self::HeaderMismatch(HeaderMismatchKind::MethodMismatch) => {
                "Mcp-Method header does not match request body"
            }
            Self::HeaderMismatch(HeaderMismatchKind::NameMismatch) => {
                "Mcp-Name header does not match request body"
            }
            Self::HeaderMismatch(HeaderMismatchKind::DuplicateHeader) => "duplicate MCP header",
            Self::HeaderMismatch(HeaderMismatchKind::InvalidHeaderValue) => {
                "invalid MCP header value"
            }
            Self::HeaderMismatch(HeaderMismatchKind::MalformedBase64) => {
                "malformed Base64 MCP header value"
            }
            Self::ParamHeaderLimitExceeded(ParamHeaderLimitKind::TooManyHeaders) => {
                "too many Mcp-Param-* headers"
            }
            Self::ParamHeaderLimitExceeded(ParamHeaderLimitKind::ValueTooLarge) => {
                "Mcp-Param-* header value exceeds maximum length"
            }
            Self::MalformedJson => "malformed JSON request body",
            Self::InvalidJsonRpc(_) => "invalid JSON-RPC 2.0 request",
            Self::MethodNotAllowed => "MCP method is not allowed",
            Self::MethodNotFound => "method not found",
        }
    }

    /// Product-approved `x-garmr-reason` / `error.garmr.reason` string
    /// (ADR 0009 section 7, point 3).
    #[must_use]
    pub const fn proposed_reason_code(self) -> &'static str {
        match self {
            Self::OriginForbidden => "mcp_origin_not_allowed",
            Self::HttpMethodNotAllowed => "mcp_http_method_not_allowed",
            Self::MissingProtocolVersion | Self::HeaderMismatch(_) => "mcp_invalid_header",
            Self::UnsupportedProtocolVersion => "mcp_unsupported_protocol_version",
            Self::ParamHeaderLimitExceeded(_) => "mcp_param_headers_too_large",
            Self::MalformedJson | Self::InvalidJsonRpc(_) => "invalid_request",
            Self::MethodNotAllowed => "mcp_not_allowed",
            Self::MethodNotFound => "mcp_method_not_found",
        }
    }
}

/// Parse and validate an incoming MCP `2026-07-28` Streamable HTTP request.
///
/// Validation order follows ADR 0009 sections 1–4 and 7 (PR #96):
/// 1. `Origin` header check against `allowed_origins` (`403`).
/// 2. HTTP method check (`POST` only; else `405` with `Allow: POST`).
/// 3. `MCP-Protocol-Version` check before `Mcp-Method`/`Mcp-Name` (`400 -32020`
///    when missing; `400 -32022` when unsupported).
/// 4. `Mcp-Param-*` family bounds (`<= 32` headers, `<= 8 KiB` each; `400`).
/// 5. `Mcp-Method` and optional `Mcp-Name` Base64 sentinel decoding.
/// 6. Streaming JSON-RPC 2.0 body parse (dropping all argument values).
/// 7. `Mcp-Method` agreement, method classification, request `id`, and
///    `Mcp-Name` target agreement.
///
/// # Errors
/// Returns a [`WireRejection`] with the HTTP status and JSON-RPC error code
/// required by ADR 0009 and MCP `2026-07-28`.
pub fn parse_request(
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    allowed_origins: &[String],
) -> Result<McpRequestFacts, WireRejection> {
    check_origin(headers, allowed_origins)?;

    if method != Method::POST {
        return Err(WireRejection::HttpMethodNotAllowed);
    }

    check_protocol_version(headers)?;
    let param_header_count = check_param_headers(headers)?;

    let header_method = single_decoded_header(headers, &HEADER_MCP_METHOD)?;
    let header_name = single_decoded_header(headers, &HEADER_MCP_NAME)?;

    let parsed: ParsedBody =
        serde_json::from_slice(body).map_err(|_| WireRejection::MalformedJson)?;
    if let Some(kind) = parsed.error {
        return Err(WireRejection::InvalidJsonRpc(kind));
    }

    if parsed.jsonrpc.as_deref() != Some("2.0") {
        return Err(WireRejection::InvalidJsonRpc(
            InvalidJsonRpcKind::InvalidVersion,
        ));
    }

    let body_method = parsed.method.ok_or(WireRejection::InvalidJsonRpc(
        InvalidJsonRpcKind::MissingMethod,
    ))?;

    match header_method.as_deref() {
        Some(actual) if actual != body_method.as_str() => {
            return Err(WireRejection::HeaderMismatch(
                HeaderMismatchKind::MethodMismatch,
            ));
        }
        None => {
            // ADR 0009 section 7 point 2: any client notification (no `id` and
            // not a defined request method) is refused 404 -32601 even without
            // an `Mcp-Method` header.
            if parsed.id.is_none()
                && matches!(
                    classify_method(&body_method),
                    Err(WireRejection::MethodNotFound)
                )
            {
                return Err(WireRejection::MethodNotFound);
            }
            return Err(WireRejection::HeaderMismatch(
                HeaderMismatchKind::MissingMethod,
            ));
        }
        Some(_) => {}
    }

    let mcp_method = classify_method(&body_method)?;

    let id = parsed
        .id
        .ok_or(WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::MissingId))?;

    let target = extract_and_check_target(mcp_method, parsed.params, header_name.as_deref())?;

    Ok(McpRequestFacts {
        id,
        method: mcp_method,
        target,
        param_header_count,
    })
}

fn check_origin(headers: &HeaderMap, allowed_origins: &[String]) -> Result<(), WireRejection> {
    let mut origins = headers.get_all(ORIGIN).iter();
    let Some(first) = origins.next() else {
        return Ok(());
    };
    if origins.next().is_some() {
        return Err(WireRejection::OriginForbidden);
    }
    let Ok(origin) = first.to_str() else {
        return Err(WireRejection::OriginForbidden);
    };
    if allowed_origins.iter().any(|allowed| allowed == origin) {
        Ok(())
    } else {
        Err(WireRejection::OriginForbidden)
    }
}

fn check_protocol_version(headers: &HeaderMap) -> Result<(), WireRejection> {
    let mut versions = headers.get_all(&HEADER_PROTOCOL_VERSION).iter();
    let Some(first) = versions.next() else {
        return Err(WireRejection::MissingProtocolVersion);
    };
    if versions.next().is_some() {
        return Err(WireRejection::HeaderMismatch(
            HeaderMismatchKind::DuplicateHeader,
        ));
    }
    let Ok(version) = first.to_str() else {
        return Err(WireRejection::UnsupportedProtocolVersion);
    };
    if version.is_empty() {
        return Err(WireRejection::MissingProtocolVersion);
    }
    if version == SUPPORTED_PROTOCOL_VERSION {
        Ok(())
    } else {
        Err(WireRejection::UnsupportedProtocolVersion)
    }
}

fn check_param_headers(headers: &HeaderMap) -> Result<usize, WireRejection> {
    let mut count = 0usize;
    for (name, value) in headers {
        if name.as_str().starts_with(MCP_PARAM_HEADER_PREFIX) {
            count += 1;
            if count > MAX_MCP_PARAM_HEADERS {
                return Err(WireRejection::ParamHeaderLimitExceeded(
                    ParamHeaderLimitKind::TooManyHeaders,
                ));
            }
            if value.as_bytes().len() > MAX_MCP_PARAM_VALUE_BYTES {
                return Err(WireRejection::ParamHeaderLimitExceeded(
                    ParamHeaderLimitKind::ValueTooLarge,
                ));
            }
        }
    }
    Ok(count)
}

fn single_decoded_header<'a>(
    headers: &'a HeaderMap,
    name: &HeaderName,
) -> Result<Option<Cow<'a, str>>, WireRejection> {
    let mut values = headers.get_all(name).iter();
    let Some(first) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(WireRejection::HeaderMismatch(
            HeaderMismatchKind::DuplicateHeader,
        ));
    }
    let raw = first
        .to_str()
        .map_err(|_| WireRejection::HeaderMismatch(HeaderMismatchKind::InvalidHeaderValue))?;
    decode_header_sentinel(raw)
        .map(Some)
        .map_err(WireRejection::HeaderMismatch)
}

/// Decodes an MCP `2026-07-28` `=?base64?...?=` header value sentinel into UTF-8.
///
/// Values that do not begin with `=?base64?` are returned unchanged.
fn decode_header_sentinel(raw: &str) -> Result<Cow<'_, str>, HeaderMismatchKind> {
    let Some(rest) = raw.strip_prefix(BASE64_SENTINEL_PREFIX) else {
        return Ok(Cow::Borrowed(raw));
    };
    let Some(encoded) = rest.strip_suffix(BASE64_SENTINEL_SUFFIX) else {
        return Err(HeaderMismatchKind::MalformedBase64);
    };
    let bytes =
        decode_standard_base64(encoded.as_bytes()).ok_or(HeaderMismatchKind::MalformedBase64)?;
    let decoded = String::from_utf8(bytes).map_err(|_| HeaderMismatchKind::MalformedBase64)?;
    Ok(Cow::Owned(decoded))
}

/// Strict RFC 4648 standard Base64 decoder (with `=` padding and canonical
/// zero trailing bits, no whitespace).
fn decode_standard_base64(input: &[u8]) -> Option<Vec<u8>> {
    let (quads, remainder) = input.as_chunks::<4>();
    if !remainder.is_empty() {
        return None;
    }
    if quads.is_empty() {
        return Some(Vec::new());
    }

    let mut out = Vec::with_capacity(quads.len() * 3);
    let mut chunks = quads.iter().peekable();

    while let Some(&[a, b, c, d]) = chunks.next() {
        let is_last = chunks.peek().is_none();

        let v0 = base64_sextet(a)?;
        let v1 = base64_sextet(b)?;

        if c == b'=' {
            if !is_last || d != b'=' || (v1 & 0x0f) != 0 {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
        } else if d == b'=' {
            if !is_last {
                return None;
            }
            let v2 = base64_sextet(c)?;
            if (v2 & 0x03) != 0 {
                return None;
            }
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
        } else {
            let v2 = base64_sextet(c)?;
            let v3 = base64_sextet(d)?;
            out.push((v0 << 2) | (v1 >> 4));
            out.push((v1 << 4) | (v2 >> 2));
            out.push((v2 << 6) | v3);
        }
    }

    Some(out)
}

const fn base64_sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn classify_method(method: &str) -> Result<McpMethod, WireRejection> {
    match method {
        "server/discover" => Ok(McpMethod::ServerDiscover),
        "tools/list" => Ok(McpMethod::ToolsList),
        "tools/call" => Ok(McpMethod::ToolsCall),
        "resources/list" => Ok(McpMethod::ResourcesList),
        "resources/read" => Ok(McpMethod::ResourcesRead),
        "resources/templates/list" => Ok(McpMethod::ResourcesTemplatesList),
        "prompts/list" => Ok(McpMethod::PromptsList),
        "prompts/get" => Ok(McpMethod::PromptsGet),
        "completion/complete" => Ok(McpMethod::CompletionComplete),
        "subscriptions/listen" => Err(WireRejection::MethodNotAllowed),
        _ => Err(WireRejection::MethodNotFound),
    }
}

fn extract_and_check_target(
    method: McpMethod,
    params: Option<ParsedParams>,
    header_name: Option<&str>,
) -> Result<McpTarget, WireRejection> {
    let target = match method {
        McpMethod::ServerDiscover
        | McpMethod::ToolsList
        | McpMethod::ResourcesList
        | McpMethod::ResourcesTemplatesList
        | McpMethod::PromptsList => McpTarget::Server,
        McpMethod::ToolsCall => {
            let name = params
                .and_then(|p| p.name)
                .filter(|n| !n.is_empty())
                .ok_or(WireRejection::InvalidJsonRpc(
                    InvalidJsonRpcKind::MissingTarget,
                ))?;
            McpTarget::Tool(name)
        }
        McpMethod::PromptsGet => {
            let name = params
                .and_then(|p| p.name)
                .filter(|n| !n.is_empty())
                .ok_or(WireRejection::InvalidJsonRpc(
                    InvalidJsonRpcKind::MissingTarget,
                ))?;
            McpTarget::Prompt(name)
        }
        McpMethod::ResourcesRead => {
            let uri = params.and_then(|p| p.uri).filter(|u| !u.is_empty()).ok_or(
                WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::MissingTarget),
            )?;
            McpTarget::Resource(uri)
        }
        McpMethod::CompletionComplete => {
            let reference =
                params
                    .and_then(|p| p.completion_ref)
                    .ok_or(WireRejection::InvalidJsonRpc(
                        InvalidJsonRpcKind::MissingTarget,
                    ))?;
            match reference.kind.as_deref() {
                Some("ref/prompt") => {
                    let name = reference.name.filter(|n| !n.is_empty()).ok_or(
                        WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::MissingTarget),
                    )?;
                    McpTarget::Prompt(name)
                }
                Some("ref/resource") => {
                    let uri = reference.uri.filter(|u| !u.is_empty()).ok_or(
                        WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::MissingTarget),
                    )?;
                    McpTarget::Resource(uri)
                }
                _ => {
                    return Err(WireRejection::InvalidJsonRpc(
                        InvalidJsonRpcKind::MissingTarget,
                    ));
                }
            }
        }
    };

    if method.requires_mcp_name() {
        if let Some(expected) = target.header_name_value() {
            check_mcp_name(header_name, expected)?;
        }
    } else if header_name.is_some() {
        return Err(WireRejection::HeaderMismatch(
            HeaderMismatchKind::UnexpectedName,
        ));
    }

    Ok(target)
}

fn check_mcp_name(header_name: Option<&str>, expected: &str) -> Result<(), WireRejection> {
    let Some(actual) = header_name else {
        return Err(WireRejection::HeaderMismatch(
            HeaderMismatchKind::MissingName,
        ));
    };
    if actual == expected {
        Ok(())
    } else {
        Err(WireRejection::HeaderMismatch(
            HeaderMismatchKind::NameMismatch,
        ))
    }
}

// ---------------------------------------------------------------------------
// Streaming JSON-RPC 2.0 body parser (drops argument values during parse)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct ParsedBody {
    jsonrpc: Option<String>,
    id: Option<JsonRpcId>,
    method: Option<String>,
    params: Option<ParsedParams>,
    error: Option<InvalidJsonRpcKind>,
}

impl ParsedBody {
    fn err(kind: InvalidJsonRpcKind) -> Self {
        Self {
            error: Some(kind),
            ..Self::default()
        }
    }

    fn record_error(&mut self, kind: InvalidJsonRpcKind) {
        if self.error.is_none() {
            self.error = Some(kind);
        }
    }
}

#[derive(Default)]
struct ParsedParams {
    name: Option<String>,
    uri: Option<String>,
    completion_ref: Option<ParsedCompletionRef>,
    error: Option<InvalidJsonRpcKind>,
}

impl ParsedParams {
    fn record_error(&mut self, kind: InvalidJsonRpcKind) {
        if self.error.is_none() {
            self.error = Some(kind);
        }
    }
}

#[derive(Default)]
struct ParsedCompletionRef {
    kind: Option<String>,
    name: Option<String>,
    uri: Option<String>,
    error: Option<InvalidJsonRpcKind>,
}

impl ParsedCompletionRef {
    fn record_error(&mut self, kind: InvalidJsonRpcKind) {
        if self.error.is_none() {
            self.error = Some(kind);
        }
    }
}

/// Optional string field that returns `None` instead of failing on non-strings
/// so structural errors map to `-32600` (`InvalidRequest`) rather than `-32700`.
enum MaybeString {
    Str(String),
    Other,
}

impl<'de> Deserialize<'de> for MaybeString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MaybeStringVisitor;
        impl<'de> Visitor<'de> for MaybeStringVisitor {
            type Value = MaybeString;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(MaybeString::Str(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(MaybeString::Str(v))
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaybeString::Other)
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(MaybeString::Other)
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(MaybeString::Other)
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaybeString::Other)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(MaybeString::Other)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(MaybeString::Other)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeString::Other)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MaybeString::Other)
            }
        }
        deserializer.deserialize_any(MaybeStringVisitor)
    }
}

/// Maximum byte length accepted for a string JSON-RPC `id`. Larger strings
/// are refused so an error response never echoes a multi-megabyte `id`.
pub const MAX_JSONRPC_ID_BYTES: usize = 256;

enum MaybeId {
    Valid(JsonRpcId),
    Invalid,
}

impl<'de> Deserialize<'de> for MaybeId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MaybeIdVisitor;
        impl<'de> Visitor<'de> for MaybeIdVisitor {
            type Value = MaybeId;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC string or number id")
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                if v.len() > MAX_JSONRPC_ID_BYTES {
                    return Ok(MaybeId::Invalid);
                }
                Ok(MaybeId::Valid(JsonRpcId::String(v.to_owned())))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                if v.len() > MAX_JSONRPC_ID_BYTES {
                    return Ok(MaybeId::Invalid);
                }
                Ok(MaybeId::Valid(JsonRpcId::String(v)))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(MaybeId::Valid(JsonRpcId::Number(v.into())))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(MaybeId::Valid(JsonRpcId::Number(v.into())))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(MaybeId::Invalid)
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(MaybeId::Invalid)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(MaybeId::Invalid)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(MaybeId::Invalid)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(MaybeId::Invalid)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(MaybeId::Invalid)
            }
        }
        deserializer.deserialize_any(MaybeIdVisitor)
    }
}

/// Best-effort streaming extraction of the top-level JSON-RPC `id` for error
/// responses when [`parse_request`] rejected the request.
///
/// Uses a streaming visitor that skips every other field via [`IgnoredAny`]
/// (never building a `serde_json::Value` DOM), bounds string `id` length to
/// [`MAX_JSONRPC_ID_BYTES`], and returns `None` if `"id"` is absent, invalid,
/// or appears more than once.
#[must_use]
pub fn extract_jsonrpc_id(body: &[u8]) -> Option<JsonRpcId> {
    struct IdOnly(Option<JsonRpcId>);

    impl<'de> Deserialize<'de> for IdOnly {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            struct IdOnlyVisitor;
            impl<'de> Visitor<'de> for IdOnlyVisitor {
                type Value = IdOnly;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a JSON object")
                }

                fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                    let mut found: Option<MaybeId> = None;
                    let mut duplicate = false;
                    while let Some(key) = map.next_key::<String>()? {
                        if key == "id" {
                            if found.is_some() {
                                duplicate = true;
                                let _ = map.next_value::<IgnoredAny>()?;
                            } else {
                                found = Some(map.next_value::<MaybeId>()?);
                            }
                        } else {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                    if duplicate {
                        return Ok(IdOnly(None));
                    }
                    match found {
                        Some(MaybeId::Valid(id)) => Ok(IdOnly(Some(id))),
                        _ => Ok(IdOnly(None)),
                    }
                }
            }
            deserializer.deserialize_map(IdOnlyVisitor)
        }
    }

    serde_json::from_slice::<IdOnly>(body)
        .ok()
        .and_then(|parsed| parsed.0)
}

impl<'de> Deserialize<'de> for ParsedBody {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BodyVisitor;
        impl<'de> Visitor<'de> for BodyVisitor {
            type Value = ParsedBody;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON-RPC 2.0 object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut body = ParsedBody::default();
                let mut seen_jsonrpc = false;
                let mut seen_id = false;
                let mut seen_method = false;
                let mut seen_params = false;

                while let Some(Name(key)) = map.next_key::<Name<'de>>()? {
                    match key.as_ref() {
                        "jsonrpc" => {
                            if seen_jsonrpc {
                                let _ = map.next_value::<IgnoredAny>()?;
                                body.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_jsonrpc = true;
                            match map.next_value::<MaybeString>()? {
                                MaybeString::Str(s) => body.jsonrpc = Some(s),
                                MaybeString::Other => {
                                    body.record_error(InvalidJsonRpcKind::InvalidVersion);
                                }
                            }
                        }
                        "id" => {
                            if seen_id {
                                let _ = map.next_value::<IgnoredAny>()?;
                                body.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_id = true;
                            match map.next_value::<MaybeId>()? {
                                MaybeId::Valid(id) => body.id = Some(id),
                                MaybeId::Invalid => {
                                    body.record_error(InvalidJsonRpcKind::InvalidId);
                                }
                            }
                        }
                        "method" => {
                            if seen_method {
                                let _ = map.next_value::<IgnoredAny>()?;
                                body.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_method = true;
                            match map.next_value::<MaybeString>()? {
                                MaybeString::Str(s) => body.method = Some(s),
                                MaybeString::Other => {
                                    body.record_error(InvalidJsonRpcKind::MissingMethod);
                                }
                            }
                        }
                        "params" => {
                            if seen_params {
                                let _ = map.next_value::<IgnoredAny>()?;
                                body.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_params = true;
                            let params = map.next_value::<ParsedParams>()?;
                            if let Some(err) = params.error {
                                body.record_error(err);
                            }
                            body.params = Some(params);
                        }
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            if TOP_LEVEL_FIELDS
                                .iter()
                                .any(|field| is_lookalike(other, field))
                            {
                                body.record_error(InvalidJsonRpcKind::LookalikeKey);
                            }
                        }
                    }
                }
                Ok(body)
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ParsedBody::err(InvalidJsonRpcKind::NotAnObject))
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ParsedBody::err(InvalidJsonRpcKind::NotAnObject))
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ParsedBody::err(InvalidJsonRpcKind::NotAnObject))
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ParsedBody::err(InvalidJsonRpcKind::NotAnObject))
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ParsedBody::err(InvalidJsonRpcKind::NotAnObject))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedBody::err(InvalidJsonRpcKind::NotAnObject))
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedBody::err(InvalidJsonRpcKind::NotAnObject))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ParsedBody::err(InvalidJsonRpcKind::NotAnObject))
            }
        }
        deserializer.deserialize_any(BodyVisitor)
    }
}

impl<'de> Deserialize<'de> for ParsedParams {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ParamsVisitor;
        impl<'de> Visitor<'de> for ParamsVisitor {
            type Value = ParsedParams;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a params object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut params = ParsedParams::default();
                let mut seen_name = false;
                let mut seen_uri = false;
                let mut seen_ref = false;

                while let Some(Name(key)) = map.next_key::<Name<'de>>()? {
                    match key.as_ref() {
                        "name" => {
                            if seen_name {
                                let _ = map.next_value::<IgnoredAny>()?;
                                params.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_name = true;
                            match map.next_value::<MaybeString>()? {
                                MaybeString::Str(s) => params.name = Some(s),
                                MaybeString::Other => {
                                    params.record_error(InvalidJsonRpcKind::InvalidParams);
                                }
                            }
                        }
                        "uri" => {
                            if seen_uri {
                                let _ = map.next_value::<IgnoredAny>()?;
                                params.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_uri = true;
                            match map.next_value::<MaybeString>()? {
                                MaybeString::Str(s) => params.uri = Some(s),
                                MaybeString::Other => {
                                    params.record_error(InvalidJsonRpcKind::InvalidParams);
                                }
                            }
                        }
                        "ref" => {
                            if seen_ref {
                                let _ = map.next_value::<IgnoredAny>()?;
                                params.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_ref = true;
                            let reference = map.next_value::<ParsedCompletionRef>()?;
                            if let Some(err) = reference.error {
                                params.record_error(err);
                            }
                            params.completion_ref = Some(reference);
                        }
                        // Explicitly drop `arguments`, `argument`, `_meta`, and any
                        // unknown field without allocating or keeping their values;
                        // refuse lookalikes of fields read at this level.
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            if PARAMS_FIELDS.iter().any(|field| is_lookalike(other, field)) {
                                params.record_error(InvalidJsonRpcKind::LookalikeKey);
                            }
                        }
                    }
                }
                Ok(params)
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedParams::default())
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedParams::default())
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ParsedParams {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedParams::default()
                })
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ParsedParams {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedParams::default()
                })
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ParsedParams {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedParams::default()
                })
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ParsedParams {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedParams::default()
                })
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ParsedParams {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedParams::default()
                })
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ParsedParams {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedParams::default()
                })
            }
        }
        deserializer.deserialize_any(ParamsVisitor)
    }
}

impl<'de> Deserialize<'de> for ParsedCompletionRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RefVisitor;
        impl<'de> Visitor<'de> for RefVisitor {
            type Value = ParsedCompletionRef;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a completion ref object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut reference = ParsedCompletionRef::default();
                let mut seen_type = false;
                let mut seen_name = false;
                let mut seen_uri = false;

                while let Some(Name(key)) = map.next_key::<Name<'de>>()? {
                    match key.as_ref() {
                        "type" => {
                            if seen_type {
                                let _ = map.next_value::<IgnoredAny>()?;
                                reference.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_type = true;
                            match map.next_value::<MaybeString>()? {
                                MaybeString::Str(s) => reference.kind = Some(s),
                                MaybeString::Other => {
                                    reference.record_error(InvalidJsonRpcKind::InvalidParams);
                                }
                            }
                        }
                        "name" => {
                            if seen_name {
                                let _ = map.next_value::<IgnoredAny>()?;
                                reference.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_name = true;
                            match map.next_value::<MaybeString>()? {
                                MaybeString::Str(s) => reference.name = Some(s),
                                MaybeString::Other => {
                                    reference.record_error(InvalidJsonRpcKind::InvalidParams);
                                }
                            }
                        }
                        "uri" => {
                            if seen_uri {
                                let _ = map.next_value::<IgnoredAny>()?;
                                reference.record_error(InvalidJsonRpcKind::DuplicateKey);
                                continue;
                            }
                            seen_uri = true;
                            match map.next_value::<MaybeString>()? {
                                MaybeString::Str(s) => reference.uri = Some(s),
                                MaybeString::Other => {
                                    reference.record_error(InvalidJsonRpcKind::InvalidParams);
                                }
                            }
                        }
                        other => {
                            let _ = map.next_value::<IgnoredAny>()?;
                            if REF_FIELDS.iter().any(|field| is_lookalike(other, field)) {
                                reference.record_error(InvalidJsonRpcKind::LookalikeKey);
                            }
                        }
                    }
                }
                Ok(reference)
            }

            fn visit_bool<E>(self, _: bool) -> Result<Self::Value, E> {
                Ok(ParsedCompletionRef {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedCompletionRef::default()
                })
            }

            fn visit_i64<E>(self, _: i64) -> Result<Self::Value, E> {
                Ok(ParsedCompletionRef {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedCompletionRef::default()
                })
            }

            fn visit_u64<E>(self, _: u64) -> Result<Self::Value, E> {
                Ok(ParsedCompletionRef {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedCompletionRef::default()
                })
            }

            fn visit_f64<E>(self, _: f64) -> Result<Self::Value, E> {
                Ok(ParsedCompletionRef {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedCompletionRef::default()
                })
            }

            fn visit_str<E>(self, _: &str) -> Result<Self::Value, E> {
                Ok(ParsedCompletionRef {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedCompletionRef::default()
                })
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedCompletionRef {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedCompletionRef::default()
                })
            }

            fn visit_none<E>(self) -> Result<Self::Value, E> {
                Ok(ParsedCompletionRef {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedCompletionRef::default()
                })
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(ParsedCompletionRef {
                    error: Some(InvalidJsonRpcKind::InvalidParams),
                    ..ParsedCompletionRef::default()
                })
            }
        }
        deserializer.deserialize_any(RefVisitor)
    }
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod tests;
