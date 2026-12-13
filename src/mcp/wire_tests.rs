use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};

use super::*;

fn headers_from(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for &(name, value) in pairs {
        let header_name = HeaderName::from_bytes(name.as_bytes()).expect("valid header name");
        let header_value = HeaderValue::from_str(value).expect("valid header value");
        map.append(header_name, header_value);
    }
    map
}

// ---------------------------------------------------------------------------
// Inline test vectors from PR #85 fixtures (recorded against
// @modelcontextprotocol/server@2.5.0, revision 2026-07-28)
// ---------------------------------------------------------------------------

#[test]
fn parses_server_discover_fixture_vector() {
    // Arrange: inline vector from #85 server_discover.json
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-method", "server/discover"),
        ("mcp-protocol-version", "2026-07-28"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 101,
        "method": "server/discover",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "traceparent": "00-0d3e31237eb2a43ece0d757deecd21c5-1f417f03ff033213-01"
            }
        }
    }"#;

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[]).expect("valid discover");

    // Assert
    assert_eq!(facts.id(), &JsonRpcId::Number(101.into()));
    assert_eq!(facts.method(), McpMethod::ServerDiscover);
    assert_eq!(facts.target(), &McpTarget::Server);
    assert_eq!(facts.param_header_count(), 0);
}

#[test]
fn parses_tools_call_complete_fixture_vector_and_never_keeps_arguments() {
    // Arrange: inline vector from #85 tools_call_complete.json
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "web"),
        ("mcp-protocol-version", "2026-07-28"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 104,
        "method": "tools/call",
        "params": {
            "name": "web",
            "arguments": {
                "query": "sensitive-query-do-not-log"
            },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "traceparent": "00-adcfb4649cc106360fd43a667b02aa90-f846d09dad1042f4-01"
            }
        }
    }"#;

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[]).expect("valid tools/call");

    // Assert
    assert_eq!(facts.id(), &JsonRpcId::Number(104.into()));
    assert_eq!(facts.method(), McpMethod::ToolsCall);
    assert_eq!(facts.target(), &McpTarget::Tool("web".to_owned()));
    let debug = format!("{facts:?}");
    assert!(
        !debug.contains("sensitive-query-do-not-log"),
        "Debug must never contain argument text: {debug}"
    );
}

#[test]
fn parses_tools_call_with_mcp_param_header_and_never_keeps_its_value() {
    // Arrange: inline vector from #85 tools_call_header_param.json
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read_with_header"),
        ("mcp-param-path", "/private/secret-arg-value.txt"),
        ("mcp-protocol-version", "2026-07-28"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 109,
        "method": "tools/call",
        "params": {
            "name": "read_with_header",
            "arguments": {
                "path": "/private/secret-arg-value.txt"
            }
        }
    }"#;

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[]).expect("valid param header call");

    // Assert
    assert_eq!(facts.id(), &JsonRpcId::Number(109.into()));
    assert_eq!(facts.method(), McpMethod::ToolsCall);
    assert_eq!(
        facts.target(),
        &McpTarget::Tool("read_with_header".to_owned())
    );
    assert_eq!(facts.param_header_count(), 1);
    let debug = format!("{facts:?}");
    assert!(
        !debug.contains("secret-arg-value"),
        "Debug must never contain Mcp-Param-* or argument values: {debug}"
    );
}

#[test]
fn rejects_tools_call_header_mismatch_fixture_vector_with_400_and_minus_32020() {
    // Arrange: inline vector from #85 tools_call_header_mismatch.json
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
        ("mcp-protocol-version", "2026-07-28"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 110,
        "method": "tools/call",
        "params": {
            "name": "delete",
            "arguments": { "path": "/etc/hosts" }
        }
    }"#;

    // Act
    let err = parse_request(&Method::POST, &headers, body, &[]).unwrap_err();

    // Assert
    assert_eq!(
        err,
        WireRejection::HeaderMismatch(HeaderMismatchKind::NameMismatch)
    );
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32020);
}

#[test]
fn rejects_missing_protocol_version_fixture_vector_with_400_and_minus_32020() {
    // Arrange: inline vector from #85 tools_call_missing_version.json
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 111,
        "method": "tools/call",
        "params": {
            "name": "read",
            "arguments": { "path": "/docs/a.md" }
        }
    }"#;

    // Act
    let err = parse_request(&Method::POST, &headers, body, &[]).unwrap_err();

    // Assert
    assert_eq!(err, WireRejection::MissingProtocolVersion);
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32020);
}

#[test]
fn rejects_2025_11_25_with_session_id_before_checking_mcp_method_or_name() {
    // Arrange: inline vector from #85 tools_call_old_revision.json (note: lacks Mcp-Method/Mcp-Name)
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-protocol-version", "2025-11-25"),
        ("mcp-session-id", "session-legacy-001"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 112,
        "method": "tools/call",
        "params": {
            "name": "read",
            "arguments": { "path": "/docs/a.md" }
        }
    }"#;

    // Act
    let err = parse_request(&Method::POST, &headers, body, &[]).unwrap_err();

    // Assert
    assert_eq!(err, WireRejection::UnsupportedProtocolVersion);
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32022);
    assert_eq!(err.supported_versions(), Some(&["2026-07-28"][..]));
}

#[test]
fn rejects_removed_ping_fixture_vector_with_404_and_minus_32601() {
    // Arrange: inline vector from #85 removed_method_ping.json
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-method", "ping"),
        ("mcp-protocol-version", "2026-07-28"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 113,
        "method": "ping",
        "params": {}
    }"#;

    // Act
    let err = parse_request(&Method::POST, &headers, body, &[]).unwrap_err();

    // Assert
    assert_eq!(err, WireRejection::MethodNotFound);
    assert_eq!(err.http_status(), StatusCode::NOT_FOUND);
    assert_eq!(err.jsonrpc_code(), -32601);
}

#[test]
fn parses_resources_read_fixture_vector() {
    // Arrange: inline vector from #85 resources_read_docs.json
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-method", "resources/read"),
        ("mcp-name", "file:///docs/a.md"),
        ("mcp-protocol-version", "2026-07-28"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 115,
        "method": "resources/read",
        "params": { "uri": "file:///docs/a.md" }
    }"#;

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[]).expect("valid resources/read");

    // Assert
    assert_eq!(facts.id(), &JsonRpcId::Number(115.into()));
    assert_eq!(facts.method(), McpMethod::ResourcesRead);
    assert_eq!(
        facts.target(),
        &McpTarget::Resource("file:///docs/a.md".to_owned())
    );
}

#[test]
fn parses_prompts_get_fixture_vector() {
    // Arrange: inline vector from #85 prompts_get_summarise.json
    let headers = headers_from(&[
        ("accept", "application/json, text/event-stream"),
        ("content-type", "application/json"),
        ("mcp-method", "prompts/get"),
        ("mcp-name", "summarise"),
        ("mcp-protocol-version", "2026-07-28"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 121,
        "method": "prompts/get",
        "params": {
            "name": "summarise",
            "arguments": { "topic": "ADR 0009 secret prompt arg" }
        }
    }"#;

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[]).expect("valid prompts/get");

    // Assert
    assert_eq!(facts.id(), &JsonRpcId::Number(121.into()));
    assert_eq!(facts.method(), McpMethod::PromptsGet);
    assert_eq!(facts.target(), &McpTarget::Prompt("summarise".to_owned()));
    let debug = format!("{facts:?}");
    assert!(!debug.contains("ADR 0009 secret prompt arg"));
}

// ---------------------------------------------------------------------------
// Origin check (ruling 5 — checked FIRST before anything else)
// ---------------------------------------------------------------------------

#[test]
fn rejects_unlisted_origin_with_403_before_http_method_or_version() {
    // Arrange: GET with no version header, plus an unlisted Origin.
    let headers = headers_from(&[("origin", "https://evil.example")]);

    // Act
    let err = parse_request(&Method::GET, &headers, b"", &[]).unwrap_err();

    // Assert
    assert_eq!(err, WireRejection::OriginForbidden);
    assert_eq!(err.http_status(), StatusCode::FORBIDDEN);
}

#[test]
fn allows_listed_origin_and_refuses_different_origin() {
    // Arrange
    let allowed = vec!["https://app.example".to_owned()];
    let ok_headers = headers_from(&[
        ("origin", "https://app.example"),
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/list"),
    ]);
    let bad_headers = headers_from(&[
        ("origin", "https://evil.example"),
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/list"),
    ]);
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

    // Act
    let ok = parse_request(&Method::POST, &ok_headers, body, &allowed);
    let bad = parse_request(&Method::POST, &bad_headers, body, &allowed);

    // Assert
    assert!(ok.is_ok());
    assert_eq!(bad.unwrap_err(), WireRejection::OriginForbidden);
}

#[test]
fn rejects_duplicate_origin_headers_with_403() {
    // Arrange
    let allowed = vec!["https://app.example".to_owned()];
    let headers = headers_from(&[
        ("origin", "https://app.example"),
        ("origin", "https://app.example"),
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/list"),
    ]);
    let body = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;

    // Act
    let err = parse_request(&Method::POST, &headers, body, &allowed).unwrap_err();

    // Assert
    assert_eq!(err, WireRejection::OriginForbidden);
}

// ---------------------------------------------------------------------------
// HTTP method check (ruling 3)
// ---------------------------------------------------------------------------

#[test]
fn rejects_get_delete_and_other_non_post_methods_with_405_and_allow_post() {
    // Arrange
    let headers = HeaderMap::new();

    // Act + Assert
    for method in [Method::GET, Method::DELETE, Method::PUT, Method::PATCH] {
        let err = parse_request(&method, &headers, b"", &[]).unwrap_err();
        assert_eq!(err, WireRejection::HttpMethodNotAllowed);
        assert_eq!(err.http_status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(err.allow_header(), Some("POST"));
    }
}

// ---------------------------------------------------------------------------
// Mcp-Session-Id ignored on 2026-07-28 (ruling 3)
// ---------------------------------------------------------------------------

#[test]
fn ignores_mcp_session_id_on_2026_07_28_request() {
    // Arrange
    let headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
        ("mcp-session-id", "stale-session-42"),
    ]);
    let body = br#"{"jsonrpc":"2.0","id":"req-1","method":"tools/call","params":{"name":"read"}}"#;

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[]).expect("session id ignored");

    // Assert
    assert_eq!(facts.id(), &JsonRpcId::String("req-1".to_owned()));
    assert_eq!(facts.method(), McpMethod::ToolsCall);
    assert_eq!(facts.target(), &McpTarget::Tool("read".to_owned()));
}

// ---------------------------------------------------------------------------
// Base64 sentinel decoding (ruling 4)
// ---------------------------------------------------------------------------

#[test]
fn decodes_base64_sentinel_on_mcp_name_and_mcp_method() {
    // Arrange: "read" -> "cmVhZA==", "tools/call" -> "dG9vbHMvY2FsbA=="
    let headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "=?base64?dG9vbHMvY2FsbA==?="),
        ("mcp-name", "=?base64?cmVhZA==?="),
    ]);
    let body = br#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"read"}}"#;

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[]).expect("base64 decoded");

    // Assert
    assert_eq!(facts.method(), McpMethod::ToolsCall);
    assert_eq!(facts.target(), &McpTarget::Tool("read".to_owned()));
}

#[test]
fn decodes_base64_sentinel_with_non_ascii_utf8_tool_name() {
    // Arrange: "café" in UTF-8 is [99, 97, 102, 195, 169] -> base64 "Y2Fmw6k="
    let headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "=?base64?Y2Fmw6k=?="),
    ]);
    let body =
        "{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"tools/call\",\"params\":{\"name\":\"café\"}}"
            .as_bytes();

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[]).expect("utf8 base64 decoded");

    // Assert
    assert_eq!(facts.target(), &McpTarget::Tool("café".to_owned()));
}

#[test]
fn rejects_malformed_base64_sentinel_or_invalid_utf8_with_400_and_minus_32020() {
    // Arrange
    let body = br#"{"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"read"}}"#;
    let bad_sentinels = [
        "=?base64?cmVhZA==",    // missing closing ?=
        "=?base64?not*valid?=", // invalid base64 char
        "=?base64?abc?=",       // length not a multiple of 4
        "=?base64?cmVhZB==?=",  // non-canonical trailing bits
        "=?base64?//8=?=",      // valid base64, invalid UTF-8 ([0xFF, 0xFF])
    ];

    // Act + Assert
    for sentinel in bad_sentinels {
        let headers = headers_from(&[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", "tools/call"),
            ("mcp-name", sentinel),
        ]);
        let err = parse_request(&Method::POST, &headers, body, &[]).unwrap_err();
        assert_eq!(
            err,
            WireRejection::HeaderMismatch(HeaderMismatchKind::MalformedBase64),
            "sentinel: {sentinel}"
        );
        assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.jsonrpc_code(), -32020);
    }
}

// ---------------------------------------------------------------------------
// Mcp-Param-* bounded family (ruling 4: <= 32 headers, <= 8192 bytes each)
// ---------------------------------------------------------------------------

#[test]
fn accepts_32_mcp_param_headers_and_refuses_33rd_with_400() {
    // Arrange
    let body = br#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"read"}}"#;
    let mut headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
    ]);
    for i in 0..32 {
        let name = HeaderName::from_bytes(format!("mcp-param-p{i}").as_bytes()).unwrap();
        headers.insert(name, HeaderValue::from_static("v"));
    }

    // Act: 32 headers
    let ok = parse_request(&Method::POST, &headers, body, &[]).expect("32 param headers allowed");
    assert_eq!(ok.param_header_count(), 32);

    // Act: 33rd header
    headers.insert(
        HeaderName::from_static("mcp-param-p32"),
        HeaderValue::from_static("v"),
    );
    let err = parse_request(&Method::POST, &headers, body, &[]).unwrap_err();

    // Assert
    assert_eq!(
        err,
        WireRejection::ParamHeaderLimitExceeded(ParamHeaderLimitKind::TooManyHeaders)
    );
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
}

#[test]
fn accepts_8192_byte_mcp_param_value_and_refuses_8193_bytes_with_400() {
    // Arrange
    let body = br#"{"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"read"}}"#;
    let exact = "a".repeat(8192);
    let too_big = "a".repeat(8193);

    let ok_headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
        ("mcp-param-data", &exact),
    ]);
    let bad_headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
        ("mcp-param-data", &too_big),
    ]);

    // Act + Assert
    let ok = parse_request(&Method::POST, &ok_headers, body, &[]).expect("8192 bytes allowed");
    assert_eq!(ok.param_header_count(), 1);

    let err = parse_request(&Method::POST, &bad_headers, body, &[]).unwrap_err();
    assert_eq!(
        err,
        WireRejection::ParamHeaderLimitExceeded(ParamHeaderLimitKind::ValueTooLarge)
    );
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
}

#[test]
fn does_not_compare_mcp_param_header_values_against_body() {
    // Arrange: ruling 4 — upstream server checks Mcp-Param-* agreement, not Garmr.
    let headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
        ("mcp-param-path", "/different/from/body"),
    ]);
    let body = br#"{
        "jsonrpc": "2.0",
        "id": 12,
        "method": "tools/call",
        "params": { "name": "read", "arguments": { "path": "/docs/a.md" } }
    }"#;

    // Act
    let facts = parse_request(&Method::POST, &headers, body, &[])
        .expect("Garmr does not reject Mcp-Param-* mismatch");

    // Assert
    assert_eq!(facts.param_header_count(), 1);
}

// ---------------------------------------------------------------------------
// Method classification (rulings 1–3)
// ---------------------------------------------------------------------------

#[test]
fn classifies_all_list_and_discover_methods_as_server_target() {
    // Arrange
    let cases = [
        ("server/discover", McpMethod::ServerDiscover),
        ("tools/list", McpMethod::ToolsList),
        ("resources/list", McpMethod::ResourcesList),
        (
            "resources/templates/list",
            McpMethod::ResourcesTemplatesList,
        ),
        ("prompts/list", McpMethod::PromptsList),
    ];

    // Act + Assert
    for (wire_name, expected) in cases {
        let headers = headers_from(&[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", wire_name),
        ]);
        let body = format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{wire_name}"}}"#);
        let facts = parse_request(&Method::POST, &headers, body.as_bytes(), &[]).expect(wire_name);
        assert_eq!(facts.method(), expected);
        assert_eq!(facts.target(), &McpTarget::Server);
    }
}

#[test]
fn parses_completion_complete_for_prompt_and_resource_without_keeping_argument_value() {
    // Arrange: prompt completion
    let headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "completion/complete"),
    ]);
    let prompt_body = br#"{
        "jsonrpc": "2.0",
        "id": 20,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/prompt", "name": "summarise" },
            "argument": { "name": "topic", "value": "top-secret-completion-input" }
        }
    }"#;
    let resource_body = br#"{
        "jsonrpc": "2.0",
        "id": 21,
        "method": "completion/complete",
        "params": {
            "ref": { "type": "ref/resource", "uri": "file:///docs/{name}" },
            "argument": { "name": "name", "value": "another-secret-input" }
        }
    }"#;

    // Act
    let prompt_facts =
        parse_request(&Method::POST, &headers, prompt_body, &[]).expect("prompt completion");
    let resource_facts =
        parse_request(&Method::POST, &headers, resource_body, &[]).expect("resource completion");

    // Assert
    assert_eq!(prompt_facts.method(), McpMethod::CompletionComplete);
    assert_eq!(
        prompt_facts.target(),
        &McpTarget::Prompt("summarise".to_owned())
    );
    assert!(!format!("{prompt_facts:?}").contains("top-secret-completion-input"));

    assert_eq!(resource_facts.method(), McpMethod::CompletionComplete);
    assert_eq!(
        resource_facts.target(),
        &McpTarget::Resource("file:///docs/{name}".to_owned())
    );
    assert!(!format!("{resource_facts:?}").contains("another-secret-input"));
}

#[test]
fn rejects_subscriptions_listen_with_403_and_minus_31000_mcp_not_allowed() {
    // Arrange
    let headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "subscriptions/listen"),
    ]);
    let body = br#"{"jsonrpc":"2.0","id":30,"method":"subscriptions/listen","params":{}}"#;

    // Act
    let err = parse_request(&Method::POST, &headers, body, &[]).unwrap_err();

    // Assert
    assert_eq!(err, WireRejection::MethodNotAllowed);
    assert_eq!(err.http_status(), StatusCode::FORBIDDEN);
    assert_eq!(err.jsonrpc_code(), -31000);
    assert_eq!(err.proposed_reason_code(), "mcp_not_allowed");
}

#[test]
fn rejects_removed_notification_and_unknown_methods_with_404_and_minus_32601() {
    // Arrange: notifications/cancelled has no `id` (JSON-RPC notification shape).
    let methods = [
        ("ping", true),
        ("logging/setLevel", true),
        ("notifications/roots/list_changed", false),
        ("resources/subscribe", true),
        ("resources/unsubscribe", true),
        ("notifications/cancelled", false),
        ("notifications/progress", false),
        ("custom/unknown_method", true),
    ];

    // Act + Assert
    for (method_name, has_id) in methods {
        let headers = headers_from(&[
            ("mcp-protocol-version", "2026-07-28"),
            ("mcp-method", method_name),
        ]);
        let body = if has_id {
            format!(r#"{{"jsonrpc":"2.0","id":1,"method":"{method_name}"}}"#)
        } else {
            format!(r#"{{"jsonrpc":"2.0","method":"{method_name}","params":{{}}}}"#)
        };
        let err = parse_request(&Method::POST, &headers, body.as_bytes(), &[]).unwrap_err();
        assert_eq!(err, WireRejection::MethodNotFound, "method: {method_name}");
        assert_eq!(err.http_status(), StatusCode::NOT_FOUND);
        assert_eq!(err.jsonrpc_code(), -32601);
    }
}

// ---------------------------------------------------------------------------
// Header/body agreement and JSON-RPC structural checks
// ---------------------------------------------------------------------------

#[test]
fn rejects_missing_or_mismatched_mcp_method_and_missing_mcp_name() {
    // Arrange
    let body = br#"{"jsonrpc":"2.0","id":40,"method":"tools/call","params":{"name":"read"}}"#;

    // Missing Mcp-Method
    let no_method = headers_from(&[("mcp-protocol-version", "2026-07-28"), ("mcp-name", "read")]);
    assert_eq!(
        parse_request(&Method::POST, &no_method, body, &[]).unwrap_err(),
        WireRejection::HeaderMismatch(HeaderMismatchKind::MissingMethod)
    );

    // Mismatched Mcp-Method
    let wrong_method = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/list"),
        ("mcp-name", "read"),
    ]);
    assert_eq!(
        parse_request(&Method::POST, &wrong_method, body, &[]).unwrap_err(),
        WireRejection::HeaderMismatch(HeaderMismatchKind::MethodMismatch)
    );

    // Missing Mcp-Name on tools/call
    let no_name = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
    ]);
    assert_eq!(
        parse_request(&Method::POST, &no_name, body, &[]).unwrap_err(),
        WireRejection::HeaderMismatch(HeaderMismatchKind::MissingName)
    );
}

#[test]
fn rejects_malformed_json_and_invalid_jsonrpc_requests() {
    // Arrange
    let headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/list"),
    ]);

    // Malformed JSON -> 400 -32700
    let err = parse_request(&Method::POST, &headers, b"{not json", &[]).unwrap_err();
    assert_eq!(err, WireRejection::MalformedJson);
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32700);

    // Wrong jsonrpc version -> 400 -32600
    let err = parse_request(
        &Method::POST,
        &headers,
        br#"{"jsonrpc":"1.0","id":1,"method":"tools/list"}"#,
        &[],
    )
    .unwrap_err();
    assert_eq!(
        err,
        WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::InvalidVersion)
    );
    assert_eq!(err.jsonrpc_code(), -32600);

    // Missing id on forwardable request -> 400 -32600
    let err = parse_request(
        &Method::POST,
        &headers,
        br#"{"jsonrpc":"2.0","method":"tools/list"}"#,
        &[],
    )
    .unwrap_err();
    assert_eq!(
        err,
        WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::MissingId)
    );

    // Duplicate method key -> 400 -32600
    let err = parse_request(
        &Method::POST,
        &headers,
        br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","method":"tools/list"}"#,
        &[],
    )
    .unwrap_err();
    assert_eq!(
        err,
        WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::DuplicateKey)
    );
}

#[test]
fn rejects_duplicate_mcp_headers_with_400_and_minus_32020() {
    // Arrange
    let body = br#"{"jsonrpc":"2.0","id":50,"method":"tools/call","params":{"name":"read"}}"#;

    let dup_version = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
    ]);
    let dup_method = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
    ]);
    let dup_name = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "tools/call"),
        ("mcp-name", "read"),
        ("mcp-name", "read"),
    ]);

    // Act + Assert
    for headers in [dup_version, dup_method, dup_name] {
        let err = parse_request(&Method::POST, &headers, body, &[]).unwrap_err();
        assert_eq!(
            err,
            WireRejection::HeaderMismatch(HeaderMismatchKind::DuplicateHeader)
        );
        assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.jsonrpc_code(), -32020);
    }
}

#[test]
fn rejects_missing_or_mismatched_mcp_name_on_resources_read_and_prompts_get() {
    // Arrange
    let resource_body =
        br#"{"jsonrpc":"2.0","id":51,"method":"resources/read","params":{"uri":"file:///docs/a.md"}}"#;
    let prompt_body =
        br#"{"jsonrpc":"2.0","id":52,"method":"prompts/get","params":{"name":"summarise"}}"#;

    let res_missing = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "resources/read"),
    ]);
    let res_mismatch = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "resources/read"),
        ("mcp-name", "file:///docs/other.md"),
    ]);
    let prompt_missing = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "prompts/get"),
    ]);
    let prompt_mismatch = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "prompts/get"),
        ("mcp-name", "other"),
    ]);

    // Act + Assert
    assert_eq!(
        parse_request(&Method::POST, &res_missing, resource_body, &[]).unwrap_err(),
        WireRejection::HeaderMismatch(HeaderMismatchKind::MissingName)
    );
    assert_eq!(
        parse_request(&Method::POST, &res_mismatch, resource_body, &[]).unwrap_err(),
        WireRejection::HeaderMismatch(HeaderMismatchKind::NameMismatch)
    );
    assert_eq!(
        parse_request(&Method::POST, &prompt_missing, prompt_body, &[]).unwrap_err(),
        WireRejection::HeaderMismatch(HeaderMismatchKind::MissingName)
    );
    assert_eq!(
        parse_request(&Method::POST, &prompt_mismatch, prompt_body, &[]).unwrap_err(),
        WireRejection::HeaderMismatch(HeaderMismatchKind::NameMismatch)
    );
}

#[test]
fn rejects_completion_complete_with_missing_or_unknown_ref_type() {
    // Arrange
    let headers = headers_from(&[
        ("mcp-protocol-version", "2026-07-28"),
        ("mcp-method", "completion/complete"),
    ]);
    let missing_ref = br#"{"jsonrpc":"2.0","id":60,"method":"completion/complete","params":{}}"#;
    let unknown_ref = br#"{"jsonrpc":"2.0","id":61,"method":"completion/complete","params":{"ref":{"type":"ref/tool","name":"web"}}}"#;

    // Act + Assert
    assert_eq!(
        parse_request(&Method::POST, &headers, missing_ref, &[]).unwrap_err(),
        WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::MissingTarget)
    );
    assert_eq!(
        parse_request(&Method::POST, &headers, unknown_ref, &[]).unwrap_err(),
        WireRejection::InvalidJsonRpc(InvalidJsonRpcKind::MissingTarget)
    );
}
