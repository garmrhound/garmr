//! Recorded MCP revision 2026-07-28 exchanges under `tests/fixtures/mcp/`.
//!
//! Each fixture is an HTTP request/response pair recorded against a local
//! MCP 2026-07-28 Streamable HTTP server. The tests below pin the fixture
//! inventory, wire envelopes, header rules, and absence of credentials.

use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;

pub(crate) const PROTOCOL_VERSION: &str = "2026-07-28";

/// Every recorded MCP fixture file expected under `tests/fixtures/mcp/`.
pub(crate) const EXPECTED_FIXTURES: &[&str] = &[
    "server_discover.json",
    "tools_list_search.json",
    "tools_list_files.json",
    "tools_call_complete.json",
    "tools_call_is_error.json",
    "tools_call_protocol_error.json",
    "tools_call_input_required.json",
    "tools_call_input_followup.json",
    "tools_call_header_param.json",
    "tools_call_header_mismatch.json",
    "tools_call_missing_version.json",
    "tools_call_old_revision.json",
    "removed_method_ping.json",
    "resources_list_docs.json",
    "resources_read_docs.json",
    "resources_templates_list_docs.json",
    "resources_list_spelling.json",
    "resources_read_spelling_mixed.json",
    "resources_read_spelling_upper.json",
    "prompts_list.json",
    "prompts_get_summarise.json",
    "tools_call_sse_complete.json",
];

#[derive(Debug, Deserialize)]
pub(crate) struct RecordedExchange {
    pub(crate) protocol_version: String,
    pub(crate) recorded_against: String,
    pub(crate) server: String,
    pub(crate) description: String,
    pub(crate) request: RecordedRequest,
    pub(crate) response: RecordedResponse,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecordedRequest {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Value,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RecordedResponse {
    pub(crate) status: u16,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) body: Value,
}

pub(crate) fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("mcp")
}

pub(crate) fn load(name: &str) -> RecordedExchange {
    let path = fixtures_dir().join(name);
    let raw = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("read MCP fixture {}: {error}", path.display()));
    serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("parse MCP fixture {}: {error}", path.display()))
}

impl RecordedRequest {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn rpc_method(&self) -> Option<&str> {
        self.body.get("method").and_then(Value::as_str)
    }
}

impl RecordedResponse {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        let lower = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower)
            .map(|(_, v)| v.as_str())
    }
}

#[test]
fn every_expected_fixture_exists_and_matches_directory_inventory() {
    // Arrange
    let dir = fixtures_dir();
    let expected: Vec<String> = {
        let mut names: Vec<String> = EXPECTED_FIXTURES.iter().map(|s| (*s).to_owned()).collect();
        names.sort();
        names
    };

    // Act
    let mut found: Vec<String> = fs::read_dir(&dir)
        .unwrap_or_else(|error| panic!("read {}: {error}", dir.display()))
        .map(|entry| {
            entry
                .expect("directory entry")
                .file_name()
                .into_string()
                .expect("UTF-8 fixture filename")
        })
        .collect();
    found.sort();

    // Assert
    assert_eq!(found, expected);
}

#[test]
fn every_fixture_uses_jsonrpc_2_0_and_contains_no_real_credentials() {
    // Arrange & Act
    for name in EXPECTED_FIXTURES {
        let exchange = load(name);

        // Assert
        assert_eq!(
            exchange.protocol_version, PROTOCOL_VERSION,
            "{name}: unexpected protocol_version"
        );
        assert!(
            !exchange.recorded_against.is_empty(),
            "{name}: recorded_against must name the local server"
        );
        assert!(
            !exchange.server.is_empty(),
            "{name}: server slug must not be empty"
        );
        assert!(
            !exchange.description.is_empty(),
            "{name}: description must not be empty"
        );
        assert_eq!(
            exchange.request.method, "POST",
            "{name}: Streamable HTTP MCP requests use POST"
        );
        assert!(
            exchange.request.path.starts_with('/'),
            "{name}: request path must start with '/'"
        );
        assert_eq!(
            exchange.request.body.get("jsonrpc").and_then(Value::as_str),
            Some("2.0"),
            "{name}: request must be JSON-RPC 2.0"
        );
        assert!(
            exchange.request.header("authorization").is_none(),
            "{name}: recorded fixtures must not carry an Authorization header"
        );
    }
}

#[test]
fn valid_2026_07_28_requests_mirror_method_and_target_headers() {
    // Arrange: fixtures that represent valid 2026-07-28 requests (not the negative header/version fixtures).
    let negative = [
        "tools_call_header_mismatch.json",
        "tools_call_missing_version.json",
        "tools_call_old_revision.json",
        "removed_method_ping.json",
    ];

    // Act & Assert
    for name in EXPECTED_FIXTURES
        .iter()
        .copied()
        .filter(|n| !negative.contains(n))
    {
        let exchange = load(name);
        assert_eq!(
            exchange.request.header("mcp-protocol-version"),
            Some(PROTOCOL_VERSION),
            "{name}: missing or wrong MCP-Protocol-Version"
        );
        let rpc_method = exchange
            .request
            .rpc_method()
            .unwrap_or_else(|| panic!("{name}: missing JSON-RPC method"));
        assert_eq!(
            exchange.request.header("mcp-method"),
            Some(rpc_method),
            "{name}: Mcp-Method must match body.method"
        );
        match rpc_method {
            "tools/call" | "prompts/get" => {
                let target = exchange
                    .request
                    .body
                    .pointer("/params/name")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| panic!("{name}: missing params.name"));
                assert_eq!(
                    exchange.request.header("mcp-name"),
                    Some(target),
                    "{name}: Mcp-Name must match params.name"
                );
            }
            "resources/read" => {
                let target = exchange
                    .request
                    .body
                    .pointer("/params/uri")
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| panic!("{name}: missing params.uri"));
                assert_eq!(
                    exchange.request.header("mcp-name"),
                    Some(target),
                    "{name}: Mcp-Name must match params.uri"
                );
            }
            _ => {}
        }
    }
}

#[test]
fn recorded_responses_cover_required_2026_07_28_wire_shapes() {
    // Arrange & Act
    let discover = load("server_discover.json");
    let tools_list = load("tools_list_search.json");
    let complete = load("tools_call_complete.json");
    let is_error = load("tools_call_is_error.json");
    let proto_err = load("tools_call_protocol_error.json");
    let input_req = load("tools_call_input_required.json");
    let followup = load("tools_call_input_followup.json");
    let header_param = load("tools_call_header_param.json");
    let mismatch = load("tools_call_header_mismatch.json");
    let missing_ver = load("tools_call_missing_version.json");
    let old_rev = load("tools_call_old_revision.json");
    let ping = load("removed_method_ping.json");
    let sse = load("tools_call_sse_complete.json");

    // Assert: server/discover
    assert_eq!(discover.response.status, 200);
    assert!(
        discover
            .response
            .body
            .pointer("/result/protocolVersions")
            .and_then(Value::as_array)
            .is_some_and(|v| v.iter().any(|s| s.as_str() == Some(PROTOCOL_VERSION)))
    );
    assert!(discover.response.body.pointer("/result/ttlMs").is_some());

    // Assert: tools/list carries ttlMs and cacheScope
    assert_eq!(tools_list.response.status, 200);
    assert_eq!(
        tools_list
            .response
            .body
            .pointer("/result/cacheScope")
            .and_then(Value::as_str),
        Some("public")
    );
    assert!(tools_list.response.body.pointer("/result/ttlMs").is_some());

    // Assert: tools/call complete vs isError vs protocol error vs input_required
    assert_eq!(
        complete
            .response
            .body
            .pointer("/result/resultType")
            .and_then(Value::as_str),
        Some("complete")
    );
    assert_eq!(
        complete
            .response
            .body
            .pointer("/result/isError")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        is_error
            .response
            .body
            .pointer("/result/resultType")
            .and_then(Value::as_str),
        Some("complete")
    );
    assert_eq!(
        is_error
            .response
            .body
            .pointer("/result/isError")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(proto_err.response.body.pointer("/error/code").is_some());

    assert_eq!(
        input_req
            .response
            .body
            .pointer("/result/resultType")
            .and_then(Value::as_str),
        Some("input_required")
    );
    assert!(
        input_req
            .response
            .body
            .pointer("/result/requestState")
            .and_then(Value::as_str)
            .is_some()
    );
    assert!(
        input_req
            .response
            .body
            .pointer("/result/inputRequests")
            .is_some()
    );
    assert!(
        followup
            .request
            .body
            .pointer("/params/requestState")
            .and_then(Value::as_str)
            .is_some()
    );
    assert!(
        followup
            .request
            .body
            .pointer("/params/inputResponses")
            .is_some()
    );
    assert_eq!(
        followup
            .response
            .body
            .pointer("/result/resultType")
            .and_then(Value::as_str),
        Some("complete")
    );

    // Assert: Mcp-Param-<name> mirrors argument
    assert_eq!(
        header_param.request.header("mcp-param-path"),
        header_param
            .request
            .body
            .pointer("/params/arguments/path")
            .and_then(Value::as_str)
    );

    // Assert: HeaderMismatch (-32020) on mismatch and missing version
    assert_eq!(mismatch.response.status, 400);
    assert_eq!(
        mismatch
            .response
            .body
            .pointer("/error/code")
            .and_then(Value::as_i64),
        Some(-32020)
    );
    assert_eq!(missing_ver.response.status, 400);
    assert_eq!(
        missing_ver
            .response
            .body
            .pointer("/error/code")
            .and_then(Value::as_i64),
        Some(-32020)
    );

    // Assert: 2025-11-25 and removed ping
    assert_eq!(
        old_rev.request.header("mcp-protocol-version"),
        Some("2025-11-25")
    );
    assert!(old_rev.request.header("mcp-session-id").is_some());
    assert_eq!(ping.request.rpc_method(), Some("ping"));

    // Assert: Streamable HTTP SSE response
    assert_eq!(sse.response.status, 200);
    assert_eq!(
        sse.response.header("content-type"),
        Some("text/event-stream")
    );
    let sse_text = sse
        .response
        .body
        .as_str()
        .expect("SSE fixture body is a string");
    assert!(sse_text.contains("data: "));
    assert!(sse_text.contains("\"resultType\":\"complete\""));
}
