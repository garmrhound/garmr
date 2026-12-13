//! MCP Streamable HTTP response transformation: list filtering by caller
//! grants and `cacheScope: "private"` rewriting on JSON and SSE answers
//! (ADR 0009 section 3 and section 7 point 7).
//!
//! Never logs or stores tool results or resource contents.

use serde_json::Value;

use crate::mcp::{
    grants::{self, PrincipalGrants},
    uri::UriResourceMatcher,
    wire::McpMethod,
};

/// Transforms a forwarded JSON-RPC response body (when `content_type` is JSON
/// or `text/event-stream`):
/// - For list methods (`tools/list`, `resources/list`,
///   `resources/templates/list`, `prompts/list`), removes every entry the
///   caller's grants do not allow.
/// - Sets `result.cacheScope` to `"private"` on every forwarded answer whose
///   `result` object carries `cacheScope` (leaving `ttlMs` unchanged).
///
/// Unparseable or non-JSON bodies pass through unaltered so upstream errors or
/// unexpected payloads are never silently corrupted.
#[must_use]
pub fn transform_body(
    body: &[u8],
    is_sse: bool,
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> Vec<u8> {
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
) -> Vec<u8> {
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return body.to_vec();
    };
    if transform_value(&mut value, method, server, grants) {
        serde_json::to_vec(&value).unwrap_or_else(|_| body.to_vec())
    } else {
        body.to_vec()
    }
}

/// Rewrites each SSE event whose `data:` payload is a JSON-RPC message.
fn transform_sse(
    body: &[u8],
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(body) else {
        return body.to_vec();
    };

    let mut out = String::with_capacity(text.len());
    let mut non_data_lines: Vec<&str> = Vec::new();
    let mut data_lines: Vec<&str> = Vec::new();
    let mut any_changed = false;

    let flush_event =
        |non_data: &mut Vec<&str>, data: &mut Vec<&str>, out: &mut String, changed: &mut bool| {
            if non_data.is_empty() && data.is_empty() {
                return;
            }
            for line in non_data.drain(..) {
                out.push_str(line);
                out.push('\n');
            }
            if !data.is_empty() {
                let joined = data.join("\n");
                data.clear();
                if let Ok(mut value) = serde_json::from_str::<Value>(&joined)
                    && transform_value(&mut value, method, server, grants)
                    && let Ok(serialised) = serde_json::to_string(&value)
                {
                    *changed = true;
                    out.push_str("data: ");
                    out.push_str(&serialised);
                    out.push('\n');
                } else {
                    for line in joined.split('\n') {
                        out.push_str("data: ");
                        out.push_str(line);
                        out.push('\n');
                    }
                }
            }
            out.push('\n');
        };

    for raw_line in text.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            flush_event(
                &mut non_data_lines,
                &mut data_lines,
                &mut out,
                &mut any_changed,
            );
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest));
        } else {
            non_data_lines.push(line);
        }
    }
    flush_event(
        &mut non_data_lines,
        &mut data_lines,
        &mut out,
        &mut any_changed,
    );

    if any_changed {
        out.into_bytes()
    } else {
        body.to_vec()
    }
}

/// Applies list filtering and `cacheScope: "private"` rewriting to one parsed
/// JSON-RPC message. Returns `true` if `value` was modified.
fn transform_value(
    value: &mut Value,
    method: McpMethod,
    server: &str,
    grants: &PrincipalGrants,
) -> bool {
    let Some(result) = value.get_mut("result").and_then(Value::as_object_mut) else {
        return false;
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
            if let Some(Value::Array(items)) = result.get_mut("tools") {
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
            if let Some(Value::Array(items)) = result.get_mut("resources") {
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
            if let Some(Value::Array(items)) = result.get_mut("resourceTemplates") {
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
            if let Some(Value::Array(items)) = result.get_mut("prompts") {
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

    changed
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
        );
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
}
