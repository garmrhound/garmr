//! Recorded MCP revision 2026-07-28 exchanges under `tests/it/mcp/fixtures/`.
//!
//! Each fixture is an HTTP request/response pair recorded over loopback against
//! locally run servers built on the pinned official TypeScript MCP SDK
//! (`@modelcontextprotocol/server` 2.5.0) via `scripts/mcp/record-fixtures.sh`.
//! The tests below pin the fixture inventory, provenance headers, real wire
//! framing headers, fresh trace/request IDs, JSON-RPC envelopes, header/body
//! agreement, and absence of credentials.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;
use serde_json::Value;

pub(crate) const PROTOCOL_VERSION: &str = "2026-07-28";
pub(crate) const EXPECTED_SDK: &str = "@modelcontextprotocol/server";
pub(crate) const EXPECTED_SDK_VERSION: &str = "2.5.0";
pub(crate) const EXPECTED_RECORDER: &str = "scripts/mcp/record-fixtures.sh";
const W3C_EXAMPLE_TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// Every recorded MCP fixture file expected under `tests/it/mcp/fixtures/`.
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
    pub(crate) sdk: String,
    pub(crate) sdk_version: String,
    pub(crate) revision: String,
    pub(crate) recorded_at: String,
    pub(crate) recorder: String,
    pub(crate) server: String,
    pub(crate) description: String,
    pub(crate) scrubbed: Vec<String>,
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
        .join("it")
        .join("mcp")
        .join("fixtures")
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
fn every_fixture_has_sdk_provenance_real_wire_headers_fresh_ids_and_no_credentials() {
    // Arrange
    let recorder_path = Path::new(env!("CARGO_MANIFEST_DIR")).join(EXPECTED_RECORDER);
    assert!(
        recorder_path.is_file(),
        "committed recorder script missing at {}",
        recorder_path.display()
    );
    let mut seen_traceparents = BTreeSet::new();
    let mut seen_rpc_ids = BTreeSet::new();
    let forbidden_markers = ["Bearer ", "x-api-key", "sk-garmr-", "access_token="];

    // Act & Assert
    for name in EXPECTED_FIXTURES {
        let raw = fs::read_to_string(fixtures_dir().join(name))
            .unwrap_or_else(|error| panic!("read {name}: {error}"));
        for marker in forbidden_markers {
            assert!(
                !raw.contains(marker),
                "{name}: fixture must not contain credential marker `{marker}`"
            );
        }

        let exchange: RecordedExchange =
            serde_json::from_str(&raw).unwrap_or_else(|error| panic!("parse {name}: {error}"));

        assert_eq!(exchange.sdk, EXPECTED_SDK, "{name}: unexpected sdk");
        assert_eq!(
            exchange.sdk_version, EXPECTED_SDK_VERSION,
            "{name}: unexpected sdk_version"
        );
        assert_eq!(
            exchange.revision, PROTOCOL_VERSION,
            "{name}: unexpected revision"
        );
        assert!(
            !exchange.recorded_at.is_empty(),
            "{name}: recorded_at must be set"
        );
        assert_eq!(
            exchange.recorder, EXPECTED_RECORDER,
            "{name}: unexpected recorder path"
        );
        assert!(!exchange.server.is_empty(), "{name}: server slug empty");
        assert!(
            !exchange.description.is_empty(),
            "{name}: description empty"
        );
        assert!(
            exchange.scrubbed.is_empty(),
            "{name}: unexpected scrubbed fields: {:?}",
            exchange.scrubbed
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

        let req_id = exchange
            .request
            .body
            .get("id")
            .and_then(Value::as_i64)
            .unwrap_or_else(|| panic!("{name}: missing numeric JSON-RPC id"));
        assert!(
            seen_rpc_ids.insert(req_id),
            "{name}: duplicate JSON-RPC id {req_id}"
        );

        if let Some(tp) = exchange
            .request
            .body
            .pointer("/params/_meta/traceparent")
            .and_then(Value::as_str)
        {
            assert!(
                !tp.contains(W3C_EXAMPLE_TRACE_ID),
                "{name}: traceparent must not reuse the W3C specification example"
            );
            assert!(
                seen_traceparents.insert(tp.to_owned()),
                "{name}: duplicate traceparent {tp}"
            );
        }

        // Real wire framing headers from the HTTP server.
        assert!(
            exchange.response.header("date").is_some(),
            "{name}: response missing real HTTP `date` header"
        );
        assert!(
            exchange.response.header("content-type").is_some(),
            "{name}: response missing `content-type` header"
        );
        assert!(
            exchange.response.header("content-length").is_some()
                || exchange.response.header("transfer-encoding").is_some(),
            "{name}: response missing `content-length` or `transfer-encoding`"
        );

        // JSON responses must carry JSON-RPC 2.0 and matching id.
        if exchange
            .response
            .header("content-type")
            .is_some_and(|ct| ct.starts_with("application/json"))
        {
            assert_eq!(
                exchange
                    .response
                    .body
                    .get("jsonrpc")
                    .and_then(Value::as_str),
                Some("2.0"),
                "{name}: JSON response must be JSON-RPC 2.0"
            );
            assert_eq!(
                exchange.response.body.get("id").and_then(Value::as_i64),
                Some(req_id),
                "{name}: JSON response id must match request id"
            );
        }
    }
}

#[test]
fn valid_2026_07_28_requests_mirror_method_target_and_param_headers() {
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

        for (header_name, header_val) in &exchange.request.headers {
            if let Some(param_name) = header_name.to_ascii_lowercase().strip_prefix("mcp-param-") {
                let arg_val = exchange
                    .request
                    .body
                    .pointer(&format!("/params/arguments/{param_name}"))
                    .and_then(Value::as_str)
                    .unwrap_or_else(|| {
                        panic!("{name}: Mcp-Param-{param_name} has no matching argument")
                    });
                assert_eq!(
                    header_val.as_str(),
                    arg_val,
                    "{name}: Mcp-Param-{param_name} must equal params.arguments.{param_name}"
                );
            }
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
            .pointer("/result/supportedVersions")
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
            .is_some_and(|s| s.starts_with("v1."))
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

    // Assert: 2025-11-25 (-32022 UnsupportedProtocolVersion) and removed ping (404 -32601)
    assert_eq!(
        old_rev.request.header("mcp-protocol-version"),
        Some("2025-11-25")
    );
    assert!(old_rev.request.header("mcp-session-id").is_some());
    assert_eq!(old_rev.response.status, 400);
    assert_eq!(
        old_rev
            .response
            .body
            .pointer("/error/code")
            .and_then(Value::as_i64),
        Some(-32022)
    );
    assert_eq!(ping.request.rpc_method(), Some("ping"));
    assert_eq!(ping.response.status, 404);
    assert_eq!(
        ping.response
            .body
            .pointer("/error/code")
            .and_then(Value::as_i64),
        Some(-32601)
    );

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
