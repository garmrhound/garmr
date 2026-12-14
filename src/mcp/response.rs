//! MCP Streamable HTTP response transformation: list filtering by caller
//! grants and `cacheScope: "private"` rewriting on JSON and SSE answers
//! (ADR 0009 section 3 and section 7 point 7).
//!
//! Fails closed on any 2xx response that cannot be framed or parsed as valid
//! JSON-RPC 2.0 objects so ungranted entries and `"cacheScope": "public"` never
//! reach a caller unaltered.
//!
//! Never logs or stores tool results or resource contents.

use serde_json::Value;

use crate::{
    mcp::{
        grants::{self, PrincipalGrants},
        uri::UriResourceMatcher,
        wire::McpMethod,
    },
    provider::sse::{Frame, SseFramer},
};

/// Why a 2xx upstream MCP response could not be safely transformed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformError {
    /// The JSON response was not a single valid JSON-RPC object (e.g. malformed
    /// JSON, leading UTF-8 BOM, or a top-level array/scalar).
    InvalidJson,
    /// The SSE stream was not valid UTF-8, contained an oversized event, or had
    /// a `data:` event that was not a valid JSON-RPC object.
    InvalidSse,
    /// A list method's 2xx answer did not carry a valid JSON-RPC response
    /// shape (`result` object with an array list field, or `error`).
    InvalidListShape,
    /// Serialising the transformed JSON-RPC object failed.
    SerialiseFailed,
}

/// Transforms a forwarded 2xx JSON-RPC response body (`application/json` or
/// `text/event-stream`):
/// - For list methods (`tools/list`, `resources/list`,
///   `resources/templates/list`, `prompts/list`), removes every entry the
///   caller's grants do not allow.
/// - Sets `result.cacheScope` to `"private"` on every forwarded answer whose
///   `result` object carries `cacheScope` (leaving `ttlMs` unchanged).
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
    if is_sse {
        transform_sse(body, method, server, grants)
    } else {
        transform_json(body, method, server, grants)
    }
}

fn transform_json(
    body: &[u8],
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> Result<Vec<u8>, TransformError> {
    let mut value: Value = serde_json::from_slice(body).map_err(|_| TransformError::InvalidJson)?;
    if !value.is_object() {
        return Err(TransformError::InvalidJson);
    }
    let changed = transform_value(&mut value, method, server, grants)?;
    if changed {
        serde_json::to_vec(&value).map_err(|_| TransformError::SerialiseFailed)
    } else {
        Ok(body.to_vec())
    }
}

/// Frames an SSE stream using the shared [`SseFramer`] (handling `\n`, `\r\n`,
/// lone `\r`, leading UTF-8 BOM, multi-line `data:` joining, and the 64 KiB
/// event cap), validates and transforms every event, and re-emits canonical
/// LF-framed SSE events.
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

    let mut handle_frame = |frame: Frame<'_>| {
        if error.is_some() {
            return;
        }
        match frame {
            Frame::Skipped => {
                error = Some(TransformError::InvalidSse);
            }
            Frame::Data(data) => {
                let Ok(mut value) = serde_json::from_slice::<Value>(data) else {
                    error = Some(TransformError::InvalidSse);
                    return;
                };
                if !value.is_object() {
                    error = Some(TransformError::InvalidSse);
                    return;
                }
                if let Err(err) = transform_value(&mut value, method, server, grants) {
                    error = Some(err);
                    return;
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

    let mut framer = SseFramer::new(None);
    framer.feed(body, &mut handle_frame);
    framer.finish(&mut handle_frame);

    if let Some(err) = error {
        return Err(err);
    }
    Ok(out)
}

/// Applies list filtering and `cacheScope: "private"` rewriting to one parsed
/// JSON-RPC message. Returns `Ok(true)` if `value` was modified.
fn transform_value(
    value: &mut Value,
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> Result<bool, TransformError> {
    let is_list = is_list_method(method);
    let Some(obj) = value.as_object_mut() else {
        return Err(TransformError::InvalidJson);
    };

    let Some(result_val) = obj.get_mut("result") else {
        // A JSON-RPC error object or server-to-client notification (e.g.
        // `notifications/progress` inside an SSE stream) has no `result`.
        if is_list && !obj.contains_key("error") && !obj.contains_key("method") {
            return Err(TransformError::InvalidListShape);
        }
        return Ok(false);
    };

    let Some(result) = result_val.as_object_mut() else {
        return Err(TransformError::InvalidListShape);
    };

    let mut changed = false;

    // ADR 0009 section 7 point 7: set `cacheScope` to `"private"` on every
    // forwarded answer whose `result` carries `cacheScope`; `ttlMs` unchanged.
    if let Some(scope) = result.get_mut("cacheScope")
        && scope.as_str() != Some("private")
    {
        *scope = Value::String("private".to_owned());
        changed = true;
    }

    match method {
        McpMethod::ToolsList => {
            if let Some(field) = result.get_mut("tools") {
                let Some(items) = field.as_array_mut() else {
                    return Err(TransformError::InvalidListShape);
                };
                let original_len = items.len();
                let owned = std::mem::take(items);
                *items = grants::filter_tools(grants, server, owned, |item| {
                    item.get("name").and_then(Value::as_str).unwrap_or("")
                });
                if items.len() != original_len {
                    changed = true;
                }
            }
        }
        McpMethod::ResourcesList => {
            if let Some(field) = result.get_mut("resources") {
                let Some(items) = field.as_array_mut() else {
                    return Err(TransformError::InvalidListShape);
                };
                let original_len = items.len();
                let owned = std::mem::take(items);
                *items = grants::filter_resources(
                    grants,
                    server,
                    owned,
                    |item| item.get("uri").and_then(Value::as_str).unwrap_or(""),
                    &UriResourceMatcher,
                );
                if items.len() != original_len {
                    changed = true;
                }
            }
        }
        McpMethod::ResourcesTemplatesList => {
            if let Some(field) = result.get_mut("resourceTemplates") {
                let Some(items) = field.as_array_mut() else {
                    return Err(TransformError::InvalidListShape);
                };
                let original_len = items.len();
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
                if items.len() != original_len {
                    changed = true;
                }
            }
        }
        McpMethod::PromptsList => {
            if let Some(field) = result.get_mut("prompts") {
                let Some(items) = field.as_array_mut() else {
                    return Err(TransformError::InvalidListShape);
                };
                let original_len = items.len();
                let owned = std::mem::take(items);
                *items = grants::filter_prompts(grants, server, owned, |item| {
                    item.get("name").and_then(Value::as_str).unwrap_or("")
                });
                if items.len() != original_len {
                    changed = true;
                }
            }
        }
        McpMethod::ServerDiscover
        | McpMethod::ToolsCall
        | McpMethod::ResourcesRead
        | McpMethod::PromptsGet
        | McpMethod::CompletionComplete => {}
    }

    Ok(changed)
}

const fn is_list_method(method: McpMethod) -> bool {
    matches!(
        method,
        McpMethod::ToolsList
            | McpMethod::ResourcesList
            | McpMethod::ResourcesTemplatesList
            | McpMethod::PromptsList
    )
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
}
