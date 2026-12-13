//! Fixture-driven tests for `garmr::mcp::wire` and `garmr::mcp::uri`.
//!
//! Drives the pure MCP `2026-07-28` Streamable HTTP wire parser and resource
//! URI normaliser/matcher directly from the recorded exchanges under
//! `tests/it/mcp/fixtures/`, plus mutated copies of those fixtures for ADR 0009
//! sections 1–3 and section 7 refusals that have no dedicated fixture file.

use std::{collections::BTreeSet, fs};

use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header::ORIGIN};
use garmr::mcp::{
    uri::{ResourceGrant, ResourceUri, UriError, matches_template},
    wire::{
        HEADER_MCP_METHOD, HEADER_MCP_NAME, HEADER_MCP_SESSION_ID, HeaderMismatchKind, JsonRpcId,
        MAX_MCP_PARAM_HEADERS, MAX_MCP_PARAM_VALUE_BYTES, McpMethod, McpTarget,
        ParamHeaderLimitKind, SUPPORTED_PROTOCOL_VERSIONS, WireRejection, parse_request,
    },
};
use serde_json::{Value, json};

use super::fixtures::{self, EXPECTED_FIXTURES, RecordedExchange, RecordedRequest};

/// Recorded fixtures whose request is valid under MCP revision `2026-07-28`.
const ACCEPTED_FIXTURES: &[&str] = &[
    "server_discover.json",
    "tools_list_search.json",
    "tools_list_files.json",
    "tools_call_complete.json",
    "tools_call_is_error.json",
    "tools_call_protocol_error.json",
    "tools_call_input_required.json",
    "tools_call_input_followup.json",
    "tools_call_header_param.json",
    "tools_call_sse_complete.json",
    "resources_list_docs.json",
    "resources_read_docs.json",
    "resources_templates_list_docs.json",
    "resources_list_spelling.json",
    "resources_read_spelling_mixed.json",
    "resources_read_spelling_upper.json",
    "prompts_list.json",
    "prompts_get_summarise.json",
];

/// Recorded fixtures whose request must be refused by `garmr::mcp::wire`.
const REFUSED_FIXTURES: &[&str] = &[
    "tools_call_header_mismatch.json",
    "tools_call_missing_version.json",
    "tools_call_old_revision.json",
    "removed_method_ping.json",
];

fn request_parts(request: &RecordedRequest) -> (Method, HeaderMap, Vec<u8>) {
    let method = Method::from_bytes(request.method.as_bytes()).expect("valid HTTP method");
    let mut headers = HeaderMap::new();
    for (name, value) in &request.headers {
        let header_name = HeaderName::from_bytes(name.as_bytes()).expect("valid header name");
        let header_value = HeaderValue::from_str(value).expect("valid header value");
        headers.append(header_name, header_value);
    }
    let body = serde_json::to_vec(&request.body).expect("serialise fixture request body");
    (method, headers, body)
}

fn load_parts(name: &str) -> (RecordedExchange, Method, HeaderMap, Vec<u8>) {
    let exchange = fixtures::load(name);
    let (method, headers, body) = request_parts(&exchange.request);
    (exchange, method, headers, body)
}

fn encode_base64_sentinel(input: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let bytes = input.as_bytes();
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    let (chunks, remainder) = bytes.as_chunks::<3>();
    for &[a, b, c] in chunks {
        let n = (u32::from(a) << 16) | (u32::from(b) << 8) | u32::from(c);
        encoded.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
        encoded.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
        encoded.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
        encoded.push(char::from(TABLE[(n & 0x3f) as usize]));
    }
    match *remainder {
        [a] => {
            let n = u32::from(a) << 16;
            encoded.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
            encoded.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
            encoded.push_str("==");
        }
        [a, b] => {
            let n = (u32::from(a) << 16) | (u32::from(b) << 8);
            encoded.push(char::from(TABLE[((n >> 18) & 0x3f) as usize]));
            encoded.push(char::from(TABLE[((n >> 12) & 0x3f) as usize]));
            encoded.push(char::from(TABLE[((n >> 6) & 0x3f) as usize]));
            encoded.push('=');
        }
        _ => {}
    }
    format!("=?base64?{encoded}?=")
}

#[test]
fn every_recorded_fixture_is_accounted_for_in_accepted_or_refused_lists() {
    // Arrange
    let dir = fixtures::fixtures_dir();
    let accepted: BTreeSet<&str> = ACCEPTED_FIXTURES.iter().copied().collect();
    let refused: BTreeSet<&str> = REFUSED_FIXTURES.iter().copied().collect();
    let expected: BTreeSet<&str> = EXPECTED_FIXTURES.iter().copied().collect();

    // Act
    let on_disk: BTreeSet<String> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .into_string()
                .expect("UTF-8 fixture filename")
        })
        .filter(|name| name.ends_with(".json"))
        .collect();
    let accounted: BTreeSet<String> = accepted
        .union(&refused)
        .map(|name| (*name).to_owned())
        .collect();

    // Assert
    assert_eq!(
        accepted.len(),
        ACCEPTED_FIXTURES.len(),
        "duplicate entry in ACCEPTED_FIXTURES"
    );
    assert_eq!(
        refused.len(),
        REFUSED_FIXTURES.len(),
        "duplicate entry in REFUSED_FIXTURES"
    );
    assert!(
        accepted.is_disjoint(&refused),
        "fixture listed as both accepted and refused"
    );
    assert_eq!(
        accounted, on_disk,
        "every .json fixture on disk must be in ACCEPTED_FIXTURES or REFUSED_FIXTURES"
    );
    assert_eq!(
        accepted.union(&refused).copied().collect::<BTreeSet<_>>(),
        expected,
        "accounted fixtures must match fixtures::EXPECTED_FIXTURES"
    );
}

#[test]
fn every_accepted_fixture_parses_cleanly_through_wire() {
    // Arrange & Act & Assert
    for name in ACCEPTED_FIXTURES {
        let (exchange, method, headers, body) = load_parts(name);

        let facts = parse_request(&method, &headers, &body, &[])
            .unwrap_or_else(|err| panic!("{name}: expected wire::parse_request Ok, got {err:?}"));

        let rpc_method = exchange
            .request
            .rpc_method()
            .unwrap_or_else(|| panic!("{name}: missing JSON-RPC method"));
        assert_eq!(
            facts.method().as_str(),
            rpc_method,
            "{name}: parsed method must match fixture body.method"
        );
        assert_eq!(
            exchange.request.header("mcp-method"),
            Some(facts.method().as_str()),
            "{name}: parsed method must match Mcp-Method header"
        );

        let expected_id = exchange
            .request
            .body
            .get("id")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| panic!("{name}: missing integer id"));
        assert_eq!(
            facts.id(),
            &JsonRpcId::Number(serde_json::Number::from(expected_id)),
            "{name}: parsed id must match fixture body.id"
        );

        match facts.method() {
            McpMethod::ServerDiscover
            | McpMethod::ToolsList
            | McpMethod::ResourcesList
            | McpMethod::ResourcesTemplatesList
            | McpMethod::PromptsList => {
                assert_eq!(facts.target(), &McpTarget::Server, "{name}: server target");
                assert!(
                    !facts.method().requires_mcp_name(),
                    "{name}: server-level method must not require Mcp-Name"
                );
            }
            McpMethod::ToolsCall => {
                let tool = exchange
                    .request
                    .body
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .expect("tools/call params.name");
                assert_eq!(
                    facts.target(),
                    &McpTarget::Tool(tool.to_owned()),
                    "{name}: tool target"
                );
            }
            McpMethod::ResourcesRead => {
                let uri = exchange
                    .request
                    .body
                    .pointer("/params/uri")
                    .and_then(Value::as_str)
                    .expect("resources/read params.uri");
                assert_eq!(
                    facts.target(),
                    &McpTarget::Resource(uri.to_owned()),
                    "{name}: resource target"
                );
            }
            McpMethod::PromptsGet => {
                let prompt = exchange
                    .request
                    .body
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .expect("prompts/get params.name");
                assert_eq!(
                    facts.target(),
                    &McpTarget::Prompt(prompt.to_owned()),
                    "{name}: prompt target"
                );
            }
            McpMethod::CompletionComplete => {
                panic!("{name}: unexpected completion/complete in current accepted list");
            }
        }

        let expected_param_headers = exchange
            .request
            .headers
            .keys()
            .filter(|k| k.to_ascii_lowercase().starts_with("mcp-param-"))
            .count();
        assert_eq!(
            facts.param_header_count(),
            expected_param_headers,
            "{name}: Mcp-Param-* count mismatch"
        );
    }
}

#[test]
fn header_param_fixture_counts_param_header_and_never_retains_argument_value() {
    // Arrange
    let (exchange, method, headers, body) = load_parts("tools_call_header_param.json");
    let secret_arg = exchange
        .request
        .header("mcp-param-path")
        .expect("mcp-param-path header");

    // Act
    let facts = parse_request(&method, &headers, &body, &[]).expect("valid header_param fixture");
    let debug = format!("{facts:?}");

    // Assert
    assert_eq!(facts.method(), McpMethod::ToolsCall);
    assert_eq!(
        facts.target(),
        &McpTarget::Tool("read_with_header".to_owned())
    );
    assert_eq!(facts.param_header_count(), 1);
    assert!(
        !debug.contains(secret_arg),
        "McpRequestFacts Debug must never contain argument values: {debug}"
    );
}

#[test]
fn valid_fixture_with_mcp_session_id_is_still_accepted() {
    // Arrange: ADR 0009 section 1 and section 7 point 3 — ignore Mcp-Session-Id on 2026-07-28.
    let (_, method, mut headers, body) = load_parts("tools_call_complete.json");
    headers.insert(
        HEADER_MCP_SESSION_ID,
        HeaderValue::from_static("session-ignored-on-2026-07-28"),
    );

    // Act
    let facts = parse_request(&method, &headers, &body, &[]).expect("session id ignored");

    // Assert
    assert_eq!(facts.method(), McpMethod::ToolsCall);
}

#[test]
fn valid_fixture_with_base64_encoded_method_and_name_headers_is_accepted() {
    // Arrange: ADR 0009 section 1 and section 7 point 4 — decode =?base64?...?= before comparison.
    let (exchange, method, mut headers, body) = load_parts("resources_read_spelling_mixed.json");
    let expected_uri = exchange
        .request
        .body
        .pointer("/params/uri")
        .and_then(Value::as_str)
        .expect("params.uri");
    headers.insert(
        HEADER_MCP_METHOD,
        HeaderValue::from_str(&encode_base64_sentinel("resources/read")).expect("valid header"),
    );
    headers.insert(
        HEADER_MCP_NAME,
        HeaderValue::from_str(&encode_base64_sentinel(expected_uri)).expect("valid header"),
    );

    // Act
    let facts = parse_request(&method, &headers, &body, &[]).expect("base64 headers accepted");

    // Assert
    assert_eq!(facts.method(), McpMethod::ResourcesRead);
    assert_eq!(
        facts.target(),
        &McpTarget::Resource(expected_uri.to_owned())
    );
}

#[test]
fn recorded_refusal_fixtures_produce_expected_status_and_jsonrpc_code() {
    // Arrange
    let cases: [(&str, WireRejection, StatusCode, i32, &str); 4] = [
        (
            "tools_call_header_mismatch.json",
            WireRejection::HeaderMismatch(HeaderMismatchKind::NameMismatch),
            StatusCode::BAD_REQUEST,
            -32020,
            "mcp_invalid_header",
        ),
        (
            "tools_call_missing_version.json",
            WireRejection::MissingProtocolVersion,
            StatusCode::BAD_REQUEST,
            -32020,
            "mcp_invalid_header",
        ),
        (
            "tools_call_old_revision.json",
            WireRejection::UnsupportedProtocolVersion,
            StatusCode::BAD_REQUEST,
            -32022,
            "mcp_unsupported_protocol_version",
        ),
        (
            "removed_method_ping.json",
            WireRejection::MethodNotFound,
            StatusCode::NOT_FOUND,
            -32601,
            "mcp_method_not_found",
        ),
    ];

    // Act & Assert
    for (name, expected_err, expected_status, expected_code, expected_reason) in cases {
        let (exchange, method, headers, body) = load_parts(name);

        let err = parse_request(&method, &headers, &body, &[])
            .expect_err(&format!("{name}: expected WireRejection"));

        assert_eq!(err, expected_err, "{name}: unexpected WireRejection");
        assert_eq!(err.http_status(), expected_status, "{name}: HTTP status");
        assert_eq!(err.jsonrpc_code(), expected_code, "{name}: JSON-RPC code");
        assert_eq!(
            err.proposed_reason_code(),
            expected_reason,
            "{name}: reason code"
        );
        // Cross-check against the SDK server's recorded response status and error code.
        assert_eq!(
            err.http_status().as_u16(),
            exchange.response.status,
            "{name}: HTTP status must match recorded SDK response"
        );
        assert_eq!(
            i64::from(err.jsonrpc_code()),
            exchange
                .response
                .body
                .pointer("/error/code")
                .and_then(Value::as_i64)
                .expect("recorded error.code"),
            "{name}: JSON-RPC code must match recorded SDK response"
        );

        if matches!(err, WireRejection::UnsupportedProtocolVersion) {
            assert_eq!(
                err.supported_versions(),
                Some(&SUPPORTED_PROTOCOL_VERSIONS[..]),
                "{name}: supported_versions must list 2026-07-28"
            );
            let recorded_supported: Vec<&str> = exchange
                .response
                .body
                .pointer("/error/data/supported")
                .and_then(Value::as_array)
                .expect("recorded data.supported")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert_eq!(
                recorded_supported, SUPPORTED_PROTOCOL_VERSIONS,
                "{name}: data.supported must match recorded SDK response"
            );
        }
    }
}

#[test]
fn origin_validation_refuses_unlisted_and_accepts_listed_origin() {
    // Arrange
    let (_, method, mut headers, body) = load_parts("tools_call_complete.json");
    headers.insert(ORIGIN, HeaderValue::from_static("https://evil.example"));
    let allowlist = vec!["https://app.example".to_owned()];

    // Act & Assert: empty allowlist refuses any Origin with 403 / -31000.
    let err_empty = parse_request(&method, &headers, &body, &[]).expect_err("unlisted origin");
    assert_eq!(err_empty, WireRejection::OriginForbidden);
    assert_eq!(err_empty.http_status(), StatusCode::FORBIDDEN);
    assert_eq!(err_empty.jsonrpc_code(), -31000);
    assert_eq!(err_empty.proposed_reason_code(), "mcp_origin_not_allowed");

    // Act & Assert: non-matching allowlist still refuses 403 / -31000.
    let err_unlisted =
        parse_request(&method, &headers, &body, &allowlist).expect_err("non-matching origin");
    assert_eq!(err_unlisted, WireRejection::OriginForbidden);

    // Act & Assert: Origin check runs before HTTP method and version checks.
    let (_, _, mut old_headers, old_body) = load_parts("tools_call_old_revision.json");
    old_headers.insert(ORIGIN, HeaderValue::from_static("https://evil.example"));
    let err_first = parse_request(&Method::GET, &old_headers, &old_body, &[])
        .expect_err("origin checked first");
    assert_eq!(err_first, WireRejection::OriginForbidden);

    // Act & Assert: listed Origin is accepted.
    headers.insert(ORIGIN, HeaderValue::from_static("https://app.example"));
    let facts = parse_request(&method, &headers, &body, &allowlist).expect("listed origin");
    assert_eq!(facts.method(), McpMethod::ToolsCall);
}

#[test]
fn get_and_delete_on_mcp_endpoint_are_refused_405_with_allow_post() {
    // Arrange
    let (_, _, headers, body) = load_parts("server_discover.json");

    // Act & Assert
    for http_method in [Method::GET, Method::DELETE] {
        let err = parse_request(&http_method, &headers, &body, &[])
            .expect_err("non-POST must be refused");
        assert_eq!(err, WireRejection::HttpMethodNotAllowed);
        assert_eq!(err.http_status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(err.allow_header(), Some("POST"));
        assert_eq!(err.jsonrpc_code(), -32600);
        assert_eq!(err.proposed_reason_code(), "mcp_http_method_not_allowed");
    }
}

#[test]
fn removed_methods_and_client_notifications_are_refused_404_method_not_found() {
    // Arrange: ADR 0009 section 1 and section 7 points 1–3.
    let (base, method, base_headers, _) = load_parts("removed_method_ping.json");
    let removed = [
        "logging/setLevel",
        "notifications/roots/list_changed",
        "resources/subscribe",
        "resources/unsubscribe",
    ];

    // Act & Assert: removed methods with matching Mcp-Method header.
    for removed_method in removed {
        let mut headers = base_headers.clone();
        headers.insert(
            HEADER_MCP_METHOD,
            HeaderValue::from_str(removed_method).expect("valid header"),
        );
        let mut body_json = base.request.body.clone();
        body_json["method"] = json!(removed_method);
        let body = serde_json::to_vec(&body_json).expect("serialise mutated body");

        let err = parse_request(&method, &headers, &body, &[])
            .expect_err("removed method must be refused");
        assert_eq!(err, WireRejection::MethodNotFound, "{removed_method}");
        assert_eq!(err.http_status(), StatusCode::NOT_FOUND, "{removed_method}");
        assert_eq!(err.jsonrpc_code(), -32601, "{removed_method}");
        assert_eq!(err.proposed_reason_code(), "mcp_method_not_found");
    }

    // Act & Assert: client-to-server notification (no `id`), with and without Mcp-Method header.
    let notif_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": { "requestId": 113 }
    }))
    .expect("serialise notification");

    let mut headers_with_method = base_headers.clone();
    headers_with_method.insert(
        HEADER_MCP_METHOD,
        HeaderValue::from_static("notifications/cancelled"),
    );
    let err_with_hdr = parse_request(&method, &headers_with_method, &notif_body, &[])
        .expect_err("notification with header");
    assert_eq!(err_with_hdr, WireRejection::MethodNotFound);
    assert_eq!(err_with_hdr.http_status(), StatusCode::NOT_FOUND);
    assert_eq!(err_with_hdr.jsonrpc_code(), -32601);

    let mut headers_without_method = base_headers;
    headers_without_method.remove(&HEADER_MCP_METHOD);
    let err_without_hdr = parse_request(&method, &headers_without_method, &notif_body, &[])
        .expect_err("notification without header");
    assert_eq!(err_without_hdr, WireRejection::MethodNotFound);
    assert_eq!(err_without_hdr.http_status(), StatusCode::NOT_FOUND);
    assert_eq!(err_without_hdr.jsonrpc_code(), -32601);
}

#[test]
fn subscriptions_listen_is_refused_403_mcp_not_allowed() {
    // Arrange: ADR 0009 section 1 and section 7 point 1.
    let (base, method, mut headers, _) = load_parts("server_discover.json");
    headers.insert(
        HEADER_MCP_METHOD,
        HeaderValue::from_static("subscriptions/listen"),
    );
    let mut body_json = base.request.body;
    body_json["method"] = json!("subscriptions/listen");
    let body = serde_json::to_vec(&body_json).expect("serialise body");

    // Act
    let err = parse_request(&method, &headers, &body, &[]).expect_err("subscriptions/listen");

    // Assert
    assert_eq!(err, WireRejection::MethodNotAllowed);
    assert_eq!(err.http_status(), StatusCode::FORBIDDEN);
    assert_eq!(err.jsonrpc_code(), -31000);
    assert_eq!(err.proposed_reason_code(), "mcp_not_allowed");
}

#[test]
fn mutated_header_disagreements_and_malformed_base64_return_400_header_mismatch() {
    // Arrange
    let (_, method, base_headers, base_body) = load_parts("tools_call_complete.json");

    // Missing Mcp-Method
    let mut missing_method = base_headers.clone();
    missing_method.remove(&HEADER_MCP_METHOD);
    let err = parse_request(&method, &missing_method, &base_body, &[]).expect_err("missing method");
    assert_eq!(
        err,
        WireRejection::HeaderMismatch(HeaderMismatchKind::MissingMethod)
    );
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32020);

    // Mcp-Method disagrees with body
    let mut wrong_method = base_headers.clone();
    wrong_method.insert(HEADER_MCP_METHOD, HeaderValue::from_static("tools/list"));
    let err = parse_request(&method, &wrong_method, &base_body, &[]).expect_err("method mismatch");
    assert_eq!(
        err,
        WireRejection::HeaderMismatch(HeaderMismatchKind::MethodMismatch)
    );
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32020);

    // Missing Mcp-Name on tools/call, resources/read, and prompts/get
    for name in [
        "tools_call_complete.json",
        "resources_read_docs.json",
        "prompts_get_summarise.json",
    ] {
        let (_, m, mut hdrs, b) = load_parts(name);
        hdrs.remove(&HEADER_MCP_NAME);
        let err = parse_request(&m, &hdrs, &b, &[]).expect_err("missing Mcp-Name");
        assert_eq!(
            err,
            WireRejection::HeaderMismatch(HeaderMismatchKind::MissingName),
            "{name}"
        );
        assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
        assert_eq!(err.jsonrpc_code(), -32020);
    }

    // Unexpected Mcp-Name on server/discover
    let (_, disc_method, mut disc_headers, disc_body) = load_parts("server_discover.json");
    disc_headers.insert(HEADER_MCP_NAME, HeaderValue::from_static("unexpected"));
    let err = parse_request(&disc_method, &disc_headers, &disc_body, &[])
        .expect_err("unexpected Mcp-Name");
    assert_eq!(
        err,
        WireRejection::HeaderMismatch(HeaderMismatchKind::UnexpectedName)
    );
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32020);

    // Base64 sentinel mismatch and malformed Base64 sentinel
    let mut b64_mismatch = base_headers.clone();
    b64_mismatch.insert(
        HEADER_MCP_NAME,
        HeaderValue::from_str(&encode_base64_sentinel("delete")).expect("valid header"),
    );
    let err =
        parse_request(&method, &b64_mismatch, &base_body, &[]).expect_err("base64 name mismatch");
    assert_eq!(
        err,
        WireRejection::HeaderMismatch(HeaderMismatchKind::NameMismatch)
    );
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32020);

    let mut b64_bad = base_headers;
    b64_bad.insert(
        HEADER_MCP_NAME,
        HeaderValue::from_static("=?base64?not-valid"),
    );
    let err = parse_request(&method, &b64_bad, &base_body, &[]).expect_err("malformed base64");
    assert_eq!(
        err,
        WireRejection::HeaderMismatch(HeaderMismatchKind::MalformedBase64)
    );
    assert_eq!(err.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err.jsonrpc_code(), -32020);
}

#[test]
fn mcp_param_headers_enforce_count_and_size_bounds_and_do_not_compare_with_body() {
    // Arrange: ADR 0009 section 4 and section 7 point 4.
    let (_, method, base_headers, body) = load_parts("tools_call_header_param.json");

    // Act & Assert: mismatched Mcp-Param-* value is accepted by Garmr (upstream judges it).
    let mut disagreed = base_headers.clone();
    disagreed.insert(
        HeaderName::from_static("mcp-param-path"),
        HeaderValue::from_static("/other/value.txt"),
    );
    let facts = parse_request(&method, &disagreed, &body, &[])
        .expect("Garmr forwards Mcp-Param-* without comparing to body");
    assert_eq!(facts.param_header_count(), 1);

    // Act & Assert: exactly MAX_MCP_PARAM_HEADERS (32) headers at MAX_MCP_PARAM_VALUE_BYTES (8 KiB) passes.
    let max_val = HeaderValue::from_str(&"a".repeat(MAX_MCP_PARAM_VALUE_BYTES)).expect("8 KiB val");
    let mut at_limit = base_headers.clone();
    // Fixture already has 1 `mcp-param-path` header, so add 31 more to hit 32.
    for idx in 1..MAX_MCP_PARAM_HEADERS {
        let name = HeaderName::from_bytes(format!("mcp-param-p{idx}").as_bytes()).expect("name");
        at_limit.insert(name, max_val.clone());
    }
    let facts_at_limit =
        parse_request(&method, &at_limit, &body, &[]).expect("32 param headers at 8 KiB");
    assert_eq!(facts_at_limit.param_header_count(), MAX_MCP_PARAM_HEADERS);

    // Act & Assert: 33rd Mcp-Param-* header is refused 400.
    let mut over_count = at_limit;
    over_count.insert(
        HeaderName::from_static("mcp-param-extra"),
        HeaderValue::from_static("x"),
    );
    let err_count = parse_request(&method, &over_count, &body, &[]).expect_err("33rd param header");
    assert_eq!(
        err_count,
        WireRejection::ParamHeaderLimitExceeded(ParamHeaderLimitKind::TooManyHeaders)
    );
    assert_eq!(err_count.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err_count.jsonrpc_code(), -32600);
    assert_eq!(
        err_count.proposed_reason_code(),
        "mcp_param_headers_too_large"
    );

    // Act & Assert: value exceeding 8 KiB is refused 400.
    let mut over_size = base_headers;
    let oversized =
        HeaderValue::from_str(&"b".repeat(MAX_MCP_PARAM_VALUE_BYTES + 1)).expect("8 KiB + 1 val");
    over_size.insert(HeaderName::from_static("mcp-param-path"), oversized);
    let err_size = parse_request(&method, &over_size, &body, &[]).expect_err("oversized param");
    assert_eq!(
        err_size,
        WireRejection::ParamHeaderLimitExceeded(ParamHeaderLimitKind::ValueTooLarge)
    );
    assert_eq!(err_size.http_status(), StatusCode::BAD_REQUEST);
    assert_eq!(err_size.jsonrpc_code(), -32600);
    assert_eq!(
        err_size.proposed_reason_code(),
        "mcp_param_headers_too_large"
    );
}

#[test]
fn docs_resource_fixtures_preserve_as_sent_and_filter_against_prefix_grant() {
    // Arrange
    let list_exchange = fixtures::load("resources_list_docs.json");
    let read_exchange = fixtures::load("resources_read_docs.json");
    let grant = ResourceGrant::parse("file:///docs/").expect("valid prefix grant");

    let listed_uris: Vec<&str> = list_exchange
        .response
        .body
        .pointer("/result/resources")
        .and_then(Value::as_array)
        .expect("resources array")
        .iter()
        .map(|entry| entry["uri"].as_str().expect("resource uri"))
        .collect();
    let req_uri = read_exchange
        .request
        .body
        .pointer("/params/uri")
        .and_then(Value::as_str)
        .expect("request params.uri");
    let echoed_uri = read_exchange
        .response
        .body
        .pointer("/result/contents/0/uri")
        .and_then(Value::as_str)
        .expect("response contents[0].uri");

    // Act
    let kept: Vec<&str> = listed_uris
        .iter()
        .copied()
        .filter(|raw| ResourceUri::parse(raw).is_ok_and(|u| grant.matches(&u)))
        .collect();
    let parsed_read = ResourceUri::parse(req_uri).expect("valid docs read URI");

    // Assert
    assert!(grant.is_prefix());
    assert_eq!(
        listed_uris,
        vec!["file:///docs/a.md", "file:///secrets/keys.txt"]
    );
    assert_eq!(kept, vec!["file:///docs/a.md"]);
    assert_eq!(parsed_read.as_sent(), req_uri);
    assert_eq!(parsed_read.as_sent(), echoed_uri);
    assert!(grant.matches(&parsed_read));
}

#[test]
fn spelling_resource_fixtures_preserve_as_sent_and_normalise_to_exact_grant() {
    // Arrange
    let list_exchange = fixtures::load("resources_list_spelling.json");
    let mixed_exchange = fixtures::load("resources_read_spelling_mixed.json");
    let upper_exchange = fixtures::load("resources_read_spelling_upper.json");
    let grant = ResourceGrant::parse("x://host/a~b").expect("exact grant");

    let listed_raw = list_exchange
        .response
        .body
        .pointer("/result/resources/0/uri")
        .and_then(Value::as_str)
        .expect("listed uri");
    let mixed_req = mixed_exchange
        .request
        .body
        .pointer("/params/uri")
        .and_then(Value::as_str)
        .expect("mixed request uri");
    let mixed_echoed = mixed_exchange
        .response
        .body
        .pointer("/result/contents/0/uri")
        .and_then(Value::as_str)
        .expect("mixed response uri");
    let upper_req = upper_exchange
        .request
        .body
        .pointer("/params/uri")
        .and_then(Value::as_str)
        .expect("upper request uri");
    let upper_echoed = upper_exchange
        .response
        .body
        .pointer("/result/contents/0/uri")
        .and_then(Value::as_str)
        .expect("upper response uri");

    // Act
    let listed = ResourceUri::parse(listed_raw).expect("parse listed spelling URI");
    let mixed = ResourceUri::parse(mixed_req).expect("parse mixed spelling URI");
    let upper = ResourceUri::parse(upper_req).expect("parse upper spelling URI");
    let sibling = ResourceUri::parse("x://host/a~c").expect("parse sibling URI");

    // Assert
    assert!(!grant.is_prefix());
    assert_eq!(listed.as_sent(), "x://Host/a%7Eb");
    assert_eq!(mixed.as_sent(), mixed_req);
    assert_eq!(mixed.as_sent(), mixed_echoed);
    assert_eq!(upper.as_sent(), upper_req);
    assert_eq!(upper.as_sent(), upper_echoed);
    assert_ne!(mixed.as_sent(), upper.as_sent());

    assert_eq!(listed.normalised(), "x://host/a~b");
    assert_eq!(mixed.normalised(), "x://host/a~b");
    assert_eq!(upper.normalised(), "x://host/a~b");
    assert!(grant.matches(&listed));
    assert!(grant.matches(&mixed));
    assert!(grant.matches(&upper));
    assert!(!grant.matches(&sibling));
}

#[test]
fn templates_fixture_filters_recorded_templates_against_grants() {
    // Arrange
    let templates_exchange = fixtures::load("resources_templates_list_docs.json");
    let prefix_grant = ResourceGrant::parse("file:///docs/").expect("prefix grant");
    let exact_grant = ResourceGrant::parse("file:///docs/a.md").expect("exact grant");

    let templates: Vec<&str> = templates_exchange
        .response
        .body
        .pointer("/result/resourceTemplates")
        .and_then(Value::as_array)
        .expect("resourceTemplates array")
        .iter()
        .map(|entry| entry["uriTemplate"].as_str().expect("uriTemplate"))
        .collect();

    // Act
    let kept_prefix: Vec<&str> = templates
        .iter()
        .copied()
        .filter(|template| matches_template(&prefix_grant, template))
        .collect();
    let kept_exact: Vec<&str> = templates
        .iter()
        .copied()
        .filter(|template| exact_grant.matches_template(template))
        .collect();

    // Assert
    assert_eq!(
        templates,
        vec!["file:///docs/{name}", "file:///secrets/{name}"]
    );
    assert_eq!(kept_prefix, vec!["file:///docs/{name}"]);
    assert_eq!(kept_exact, vec!["file:///docs/{name}"]);
}

#[test]
fn adr_0009_scenario_20_refused_uri_shapes_are_rejected_with_named_rules() {
    // Arrange: mutate resources_read_docs.json with every refused URI shape from ADR 0009
    // section 3 and scenario 20.
    let (base, method, base_headers, _) = load_parts("resources_read_docs.json");
    let cases: [(&str, UriError, &str); 14] = [
        (
            "file:///docs/../secrets",
            UriError::DotSegment,
            "dot_segment",
        ),
        (
            "file:///docs/%2e%2e/secrets",
            UriError::DotSegment,
            "dot_segment",
        ),
        (
            "file:///docs/..%2fsecrets",
            UriError::EncodedSlash,
            "encoded_slash",
        ),
        ("file:///docs/./a.md", UriError::DotSegment, "dot_segment"),
        (
            "file:///docs/%252e%252e/secrets",
            UriError::DoubleEncoding,
            "double_encoding",
        ),
        (
            "file:///docs/a%2541.md",
            UriError::DoubleEncoding,
            "double_encoding",
        ),
        (
            "file:///docs/%25%32%45%25%32%45/secrets",
            UriError::DoubleEncoding,
            "double_encoding",
        ),
        (
            "file:///docs/%25%32%46secrets",
            UriError::DoubleEncoding,
            "double_encoding",
        ),
        (
            "file:///docs/a.md?p=..%2Fsecrets",
            UriError::EncodedSlash,
            "encoded_slash",
        ),
        (
            "file:///docs/a.md?p=../secrets",
            UriError::DotSegment,
            "dot_segment",
        ),
        (
            "file:///docs//etc/passwd",
            UriError::EmptySegment,
            "empty_segment",
        ),
        (
            "file:///docs/..;/secrets",
            UriError::DotSegment,
            "dot_segment",
        ),
        (
            "file:///docs/..%20/secrets",
            UriError::DotSegment,
            "dot_segment",
        ),
        (
            "file:///docs/..%00/secrets",
            UriError::DisallowedEncoding,
            "disallowed_encoding",
        ),
    ];

    // Act & Assert
    for (raw_uri, expected_err, expected_rule) in cases {
        let mut headers = base_headers.clone();
        headers.insert(
            HEADER_MCP_NAME,
            HeaderValue::from_str(raw_uri).expect("ASCII URI fits in header"),
        );
        let mut body_json = base.request.body.clone();
        body_json["params"]["uri"] = json!(raw_uri);
        let body = serde_json::to_vec(&body_json).expect("serialise body");

        let facts = parse_request(&method, &headers, &body, &[]).unwrap_or_else(|e| {
            panic!("{raw_uri}: wire parser should pass raw URI to uri module, got {e:?}")
        });
        let McpTarget::Resource(parsed_raw) = facts.target() else {
            panic!("{raw_uri}: expected McpTarget::Resource");
        };
        assert_eq!(parsed_raw, raw_uri);

        let err = ResourceUri::parse(parsed_raw)
            .expect_err(&format!("{raw_uri}: ResourceUri::parse must refuse"));
        assert_eq!(err, expected_err, "{raw_uri}: unexpected UriError");
        assert_eq!(err.rule(), expected_rule, "{raw_uri}: unexpected rule name");
    }
}
