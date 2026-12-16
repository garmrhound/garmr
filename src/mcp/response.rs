//! MCP Streamable HTTP response transformation: list filtering by caller
//! grants and `cacheScope: "private"` rewriting on JSON and SSE answers
//! (ADR 0009 section 3 and section 7 point 7).
//!
//! Fails closed on any 2xx response that cannot be framed or parsed as valid
//! JSON-RPC 2.0 objects so ungranted entries and `"cacheScope": "public"` never
//! reach a caller unaltered.
//!
//! Never logs or stores tool results or resource contents.

use std::fmt;

use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;

use crate::{
    mcp::{
        endpoint::MAX_RESPONSE_BODY_BYTES,
        grants::{self, PrincipalGrants},
        uri::UriResourceMatcher,
        wire::McpMethod,
    },
    provider::{
        json::is_lookalike,
        sse::{Frame, SseFramer},
    },
};

/// Whether a method's 2xx response requires filtering or `cacheScope: "private"`
/// rewriting (the four list methods plus `server/discover` and `resources/read`,
/// ADR 0009 section 3 and section 7 point 7).
///
/// `tools/call`, `prompts/get`, and `completion/complete` carry neither filtered
/// lists nor `cacheScope` and pass through byte for byte unaltered (ADR 0009
/// section 1).
#[must_use]
pub(crate) const fn needs_response_transform(method: McpMethod) -> bool {
    matches!(
        method,
        McpMethod::ServerDiscover
            | McpMethod::ToolsList
            | McpMethod::ResourcesList
            | McpMethod::ResourcesTemplatesList
            | McpMethod::PromptsList
            | McpMethod::ResourcesRead
    )
}

/// Why a 2xx upstream MCP response could not be safely transformed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformError {
    /// The JSON response was not a single valid JSON-RPC object with unique
    /// keys (e.g. malformed JSON, duplicate keys, leading UTF-8 BOM, or a
    /// top-level array/scalar).
    InvalidJson,
    /// The SSE stream was not valid UTF-8, contained an oversized event, or had
    /// a `data:` event that was not a valid JSON-RPC object with unique keys.
    InvalidSse,
    /// A list or `cacheScope` method's 2xx answer did not carry a valid
    /// JSON-RPC response shape (`result` object with the required array list
    /// field unless `input_required`, or `error`, or an SSE notification), or
    /// contained a case-variant lookalike key.
    InvalidListShape,
    /// Serialising the transformed JSON-RPC object failed.
    SerialiseFailed,
}

/// Transforms a forwarded 2xx JSON-RPC response body (`application/json` or
/// `text/event-stream`):
/// - For methods outside the six list/`cacheScope` methods (`tools/call`,
///   `prompts/get`, `completion/complete`), returns the bytes unaltered.
/// - For list methods (`tools/list`, `resources/list`,
///   `resources/templates/list`, `prompts/list`), removes every entry the
///   caller's grants do not allow and requires the expected list array field
///   unless `resultType` is `"input_required"`.
/// - Sets `result.cacheScope` to `"private"` on every forwarded answer whose
///   `result` object carries `cacheScope` (leaving `ttlMs` unchanged).
/// - Rejects duplicate JSON keys and case-variant lookalike keys, and always
///   re-serialises transformed JSON answers.
///
/// Fails closed with [`TransformError`] if the body cannot be framed or parsed
/// cleanly; callers must turn this into `502 upstream_unavailable` and never
/// forward the raw bytes.
///
/// # Errors
/// Returns [`TransformError`] if framing, parsing, validation, or serialisation
/// fails.
pub fn transform_body(
    body: &[u8],
    is_sse: bool,
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> Result<Vec<u8>, TransformError> {
    if !needs_response_transform(method) {
        return Ok(body.to_vec());
    }
    if is_sse {
        transform_sse(body, method, server, grants)
    } else {
        transform_json(body, method, server, grants)
    }
}

/// Deserialises a JSON value while rejecting duplicate object keys at any
/// nesting depth so first-key-wins and last-key-wins parsers can never disagree.
struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct StrictVisitor;

        impl<'de> Visitor<'de> for StrictVisitor {
            type Value = StrictValue;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any valid JSON value without duplicate object keys")
            }

            fn visit_bool<E>(self, v: bool) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Bool(v)))
            }

            fn visit_i64<E>(self, v: i64) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Number(v.into())))
            }

            fn visit_u64<E>(self, v: u64) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Number(v.into())))
            }

            fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
                serde_json::Number::from_f64(v)
                    .map(|n| StrictValue(Value::Number(n)))
                    .ok_or_else(|| E::custom("non-finite JSON number"))
            }

            fn visit_str<E>(self, v: &str) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(v.to_owned())))
            }

            fn visit_string<E>(self, v: String) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::String(v)))
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E> {
                Ok(StrictValue(Value::Null))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut vec = Vec::new();
                while let Some(elem) = seq.next_element::<StrictValue>()? {
                    vec.push(elem.0);
                }
                Ok(StrictValue(Value::Array(vec)))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = serde_json::Map::new();
                while let Some((key, val)) = map.next_entry::<String, StrictValue>()? {
                    if out.contains_key(&key) {
                        return Err(de::Error::custom("duplicate object key"));
                    }
                    out.insert(key, val.0);
                }
                Ok(StrictValue(Value::Object(out)))
            }
        }

        deserializer.deserialize_any(StrictVisitor)
    }
}

fn parse_strict_object(bytes: &[u8]) -> Option<Value> {
    let StrictValue(value) = serde_json::from_slice::<StrictValue>(bytes).ok()?;
    value.is_object().then_some(value)
}

fn transform_json(
    body: &[u8],
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> Result<Vec<u8>, TransformError> {
    let mut value = parse_strict_object(body).ok_or(TransformError::InvalidJson)?;
    transform_value(&mut value, false, method, server, grants)?;
    // Always re-serialise transformed list/cacheScope JSON answers rather than
    // forwarding raw upstream bytes.
    serde_json::to_vec(&value).map_err(|_| TransformError::SerialiseFailed)
}

/// Frames an SSE stream using the shared [`SseFramer`] with an event cap up to
/// [`MAX_RESPONSE_BODY_BYTES`] (handling `\n`, `\r\n`, lone `\r`, leading UTF-8
/// BOM, and multi-line `data:` joining), validates and transforms every event,
/// and re-emits canonical LF-framed SSE events.
fn transform_sse(
    body: &[u8],
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> Result<Vec<u8>, TransformError> {
    // Per the WHATWG SSE specification, an event stream is UTF-8. Rejecting
    // non-UTF-8 bytes anywhere (including comments) ensures malformed streams
    // fail closed.
    if std::str::from_utf8(body).is_err() {
        return Err(TransformError::InvalidSse);
    }

    let mut out = Vec::with_capacity(body.len());
    let mut error: Option<TransformError> = None;
    let mut saw_response = false;

    let mut handle_frame = |frame: Frame<'_>| {
        if error.is_some() {
            return;
        }
        match frame {
            Frame::Skipped => {
                error = Some(TransformError::InvalidSse);
            }
            Frame::Data(data) => {
                let Some(mut value) = parse_strict_object(data) else {
                    error = Some(TransformError::InvalidSse);
                    return;
                };
                if let Err(err) = transform_value(&mut value, true, method, server, grants) {
                    error = Some(err);
                    return;
                }
                if value.get("result").is_some() || value.get("error").is_some() {
                    saw_response = true;
                }
                let Ok(serialised) = serde_json::to_vec(&value) else {
                    error = Some(TransformError::SerialiseFailed);
                    return;
                };
                out.extend_from_slice(b"event: message\ndata: ");
                out.extend_from_slice(&serialised);
                out.extend_from_slice(b"\n\n");
            }
        }
    };

    let mut framer = SseFramer::with_max_event_bytes(None, MAX_RESPONSE_BODY_BYTES);
    framer.feed(body, &mut handle_frame);
    framer.finish(&mut handle_frame);

    if let Some(err) = error {
        return Err(err);
    }
    if !saw_response {
        return Err(TransformError::InvalidListShape);
    }
    Ok(out)
}

fn has_lookalike_key(obj: &serde_json::Map<String, Value>, names: &[&str]) -> bool {
    obj.keys()
        .any(|key| names.iter().any(|name| is_lookalike(key, name)))
}

fn reject_item_lookalike_keys(items: &[Value], id_field: &str) -> Result<(), TransformError> {
    for item in items {
        if let Some(obj) = item.as_object()
            && has_lookalike_key(obj, &[id_field])
        {
            return Err(TransformError::InvalidListShape);
        }
    }
    Ok(())
}

/// Applies list filtering and `cacheScope: "private"` rewriting to one parsed
/// JSON-RPC message for the six list/`cacheScope` methods.
fn transform_value(
    value: &mut Value,
    is_sse: bool,
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> Result<(), TransformError> {
    let Some(obj) = value.as_object_mut() else {
        return Err(TransformError::InvalidJson);
    };
    if has_lookalike_key(obj, &["result", "error", "method"]) {
        return Err(TransformError::InvalidListShape);
    }

    let Some(result_val) = obj.get_mut("result") else {
        // A JSON-RPC error object has no `result`. Inside an SSE stream, a
        // server-to-client notification (e.g. `notifications/progress`) also
        // carries `method` without `result`; non-SSE `application/json`
        // responses must never carry top-level `method` notifications.
        if obj.contains_key("error") || (is_sse && obj.contains_key("method")) {
            return Ok(());
        }
        return Err(TransformError::InvalidListShape);
    };

    let Some(result) = result_val.as_object_mut() else {
        return Err(TransformError::InvalidListShape);
    };

    if has_lookalike_key(result, &["cacheScope", "resultType"]) {
        return Err(TransformError::InvalidListShape);
    }

    // ADR 0009 section 7 point 7: set `cacheScope` to `"private"` on every
    // forwarded answer whose `result` carries `cacheScope`; `ttlMs` unchanged.
    if let Some(scope) = result.get_mut("cacheScope")
        && scope.as_str() != Some("private")
    {
        *scope = Value::String("private".to_owned());
    }

    let is_input_required =
        result.get("resultType").and_then(Value::as_str) == Some("input_required");

    match method {
        McpMethod::ToolsList => {
            if has_lookalike_key(result, &["tools"]) {
                return Err(TransformError::InvalidListShape);
            }
            let Some(field) = result.get_mut("tools") else {
                return if is_input_required {
                    Ok(())
                } else {
                    Err(TransformError::InvalidListShape)
                };
            };
            let Some(items) = field.as_array_mut() else {
                return Err(TransformError::InvalidListShape);
            };
            reject_item_lookalike_keys(items, "name")?;
            let owned = std::mem::take(items);
            *items = grants::filter_tools(grants, server, owned, |item| {
                item.get("name").and_then(Value::as_str).unwrap_or("")
            });
        }
        McpMethod::ResourcesList => {
            if has_lookalike_key(result, &["resources"]) {
                return Err(TransformError::InvalidListShape);
            }
            let Some(field) = result.get_mut("resources") else {
                return if is_input_required {
                    Ok(())
                } else {
                    Err(TransformError::InvalidListShape)
                };
            };
            let Some(items) = field.as_array_mut() else {
                return Err(TransformError::InvalidListShape);
            };
            reject_item_lookalike_keys(items, "uri")?;
            let owned = std::mem::take(items);
            *items = grants::filter_resources(
                grants,
                server,
                owned,
                |item| item.get("uri").and_then(Value::as_str).unwrap_or(""),
                &UriResourceMatcher,
            );
        }
        McpMethod::ResourcesTemplatesList => {
            if has_lookalike_key(result, &["resourceTemplates"]) {
                return Err(TransformError::InvalidListShape);
            }
            let Some(field) = result.get_mut("resourceTemplates") else {
                return if is_input_required {
                    Ok(())
                } else {
                    Err(TransformError::InvalidListShape)
                };
            };
            let Some(items) = field.as_array_mut() else {
                return Err(TransformError::InvalidListShape);
            };
            reject_item_lookalike_keys(items, "uriTemplate")?;
            let owned = std::mem::take(items);
            *items = grants::filter_resource_templates(
                grants,
                server,
                owned,
                |item| {
                    item.get("uriTemplate")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                },
                &UriResourceMatcher,
            );
        }
        McpMethod::PromptsList => {
            if has_lookalike_key(result, &["prompts"]) {
                return Err(TransformError::InvalidListShape);
            }
            let Some(field) = result.get_mut("prompts") else {
                return if is_input_required {
                    Ok(())
                } else {
                    Err(TransformError::InvalidListShape)
                };
            };
            let Some(items) = field.as_array_mut() else {
                return Err(TransformError::InvalidListShape);
            };
            reject_item_lookalike_keys(items, "name")?;
            let owned = std::mem::take(items);
            *items = grants::filter_prompts(grants, server, owned, |item| {
                item.get("name").and_then(Value::as_str).unwrap_or("")
            });
        }
        McpMethod::ServerDiscover
        | McpMethod::ToolsCall
        | McpMethod::ResourcesRead
        | McpMethod::PromptsGet
        | McpMethod::CompletionComplete => {}
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::mcp::grants::{Grant, McpTarget, PrincipalLevel};

    fn grants_with(targets: impl IntoIterator<Item = McpTarget>) -> PrincipalGrants {
        PrincipalGrants::from_grants(
            targets
                .into_iter()
                .map(|target| Grant::mcp(PrincipalLevel::Org, target)),
        )
    }

    #[test]
    fn rewrites_cache_scope_to_private_on_sse_event() {
        // Arrange
        let sse = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"web\"},{\"name\":\"secret\"}],\"cacheScope\":\"public\",\"ttlMs\":60000}}\n\n",
        );
        let grants = grants_with([McpTarget::tool("search", "web")]);

        // Act
        let out = transform_body(
            sse.as_bytes(),
            true,
            McpMethod::ToolsList,
            "search",
            &grants,
        )
        .expect("valid SSE");
        let text = String::from_utf8(out).unwrap();

        // Assert
        assert!(text.contains("event: message\n"), "{text}");
        let data_line = text
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("data line");
        let parsed: Value = serde_json::from_str(data_line).unwrap();
        assert_eq!(parsed["result"]["cacheScope"], "private");
        assert_eq!(parsed["result"]["ttlMs"], 60000);
        assert_eq!(parsed["result"]["tools"], json!([{"name": "web"}]));
    }

    #[test]
    fn frames_cr_only_and_bom_sse_events_and_filters_ungranted_tools() {
        // Arrange
        let sse = b"\xEF\xBB\xBFevent: message\rdata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"web\"},{\"name\":\"secret\"}],\"cacheScope\":\"public\",\"ttlMs\":60000}}\r\r";
        let grants = grants_with([McpTarget::tool("search", "web")]);

        // Act
        let out = transform_body(sse, true, McpMethod::ToolsList, "search", &grants)
            .expect("CR + BOM SSE should frame cleanly");
        let text = String::from_utf8(out).unwrap();

        // Assert
        assert!(!text.contains("secret"));
        let data_line = text
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("data line");
        let parsed: Value = serde_json::from_str(data_line).unwrap();
        assert_eq!(parsed["result"]["cacheScope"], "private");
        assert_eq!(parsed["result"]["tools"], json!([{"name": "web"}]));
    }

    #[test]
    fn fails_closed_on_bom_json_array_non_json_sse_and_non_utf8_sse() {
        let grants = grants_with([McpTarget::tool("search", "web")]);

        assert_eq!(
            transform_body(
                b"\xEF\xBB\xBF{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"secret\"}]}}",
                false,
                McpMethod::ToolsList,
                "search",
                &grants,
            ),
            Err(TransformError::InvalidJson)
        );
        assert_eq!(
            transform_body(
                b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"secret\"}]}}]",
                false,
                McpMethod::ToolsList,
                "search",
                &grants,
            ),
            Err(TransformError::InvalidJson)
        );
        assert_eq!(
            transform_body(
                b"event: message\ndata: not-json\n\n",
                true,
                McpMethod::ToolsList,
                "search",
                &grants,
            ),
            Err(TransformError::InvalidSse)
        );
        assert_eq!(
            transform_body(
                b": \xff\xfe\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[]}}\n\n",
                true,
                McpMethod::ToolsList,
                "search",
                &grants,
            ),
            Err(TransformError::InvalidSse)
        );
    }

    #[test]
    fn allows_input_required_without_list_field_and_sse_notifications_and_passes_tools_call_unaltered()
     {
        let grants = grants_with([McpTarget::tool("search", "web")]);

        // input_required on tools/list has no `tools` field.
        let input_req = br#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"input_required","cacheScope":"public","ttlMs":0}}"#;
        let out = transform_body(input_req, false, McpMethod::ToolsList, "search", &grants)
            .expect("input_required without tools field is valid");
        let parsed: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(parsed["result"]["cacheScope"], "private");

        // SSE notification alongside a valid tools/list result.
        let sse = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":50}}\n\n",
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"tools\":[{\"name\":\"web\"}],\"cacheScope\":\"public\"}}\n\n",
        );
        let out_sse = transform_body(
            sse.as_bytes(),
            true,
            McpMethod::ToolsList,
            "search",
            &grants,
        )
        .expect("SSE notification + result is valid");
        let text = String::from_utf8(out_sse).unwrap();
        assert!(text.contains("notifications/progress"));
        assert!(text.contains("\"cacheScope\":\"private\""));

        // tools/call passes through byte-for-byte unaltered (preserving key order).
        let raw_tool =
            br#"{"jsonrpc":"2.0","id":1,"result":{"z":1,"a":2,"resultType":"complete"}}"#;
        let out_tool = transform_body(raw_tool, false, McpMethod::ToolsCall, "search", &grants)
            .expect("tools/call passthrough");
        assert_eq!(out_tool, raw_tool);
    }

    #[test]
    fn fails_closed_on_sse_stream_without_jsonrpc_response_frame() {
        // Arrange
        let grants = grants_with([McpTarget::tool("search", "web")]);
        let comment_only = b": keepalive\n\n";
        let notification_only = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":50}}\n\n",
        );

        // Act + Assert
        assert_eq!(
            transform_body(comment_only, true, McpMethod::ToolsList, "search", &grants),
            Err(TransformError::InvalidListShape)
        );
        assert_eq!(
            transform_body(
                notification_only.as_bytes(),
                true,
                McpMethod::ToolsList,
                "search",
                &grants,
            ),
            Err(TransformError::InvalidListShape)
        );
    }
}
