//! ADR 0009 section 6: the 22 acceptance scenarios for milestone 17 (the MCP
//! gateway).
//!
//! Each scenario loads its recorded 2026-07-28 fixture(s) from
//! `tests/fixtures/mcp/` and is marked `#[ignore]` until the slice that
//! implements its capability lands. Un-ignoring a scenario turns it RED first,
//! driving that slice test-first.

use super::fixtures::{self, PROTOCOL_VERSION};

/// Scenario 1: Allowed call, counted.
///
/// A member with `search:*` calls `search:web`; the server answers `complete`.
/// One call settles, the ledger has one `tool_call` entry with the server,
/// tool and member, and no arguments or result text appear in the ledger,
/// logs or metrics.
#[tokio::test]
#[ignore = "milestone 17: pending core MCP tools/call proxy and ledger slice"]
async fn s01_allowed_call_counted() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.server, "search");
    assert_eq!(exchange.request.header("mcp-name"), Some("web"));

    // Act & Assert:
    // - Forward `exchange.request` for a member granted `search:*`.
    // - Expect 200 with `resultType: "complete"` matching `exchange.response`.
    // - Expect 1 settled `tool_call` ledger entry naming server `search`,
    //   tool `web`, and the member.
    // - Expect neither argument text ("sensitive-query-do-not-log") nor result
    //   text to appear in the ledger, tracing logs, or Prometheus metrics.
    todo!("milestone 17: wire MCP gateway route for scenario 1");
}

/// Scenario 2: Denied call, never sent.
///
/// The same member calls tool `delete` on server `files` with no allowlist
/// entry: a JSON-RPC error with `garmr.reason` `mcp_not_allowed`, the
/// upstream fixture receives nothing, and nothing is held.
#[tokio::test]
#[ignore = "milestone 17: pending MCP allowlist enforcement slice"]
async fn s02_denied_call_never_sent() {
    // Arrange
    let files_tools = fixtures::load("tools_list_files.json");
    assert_eq!(files_tools.server, "files");

    // Act & Assert:
    // - Send `tools/call` for `files:delete` as a member with no grant on `files`.
    // - Expect a JSON-RPC error carrying `garmr.reason == "mcp_not_allowed"`.
    // - Expect zero upstream requests received by the `files` mock server.
    // - Expect zero budget holds written or retained.
    todo!("milestone 17: wire MCP allowlist refusal for scenario 2");
}

/// Scenario 3: Filtered list.
///
/// `tools/list` for a member returns only the allowed tools, with
/// `cacheScope` rewritten to `private`; a second member with a different
/// allowlist gets a different list from the same server.
#[tokio::test]
#[ignore = "milestone 17: pending MCP list filtering slice"]
async fn s03_filtered_list() {
    // Arrange
    let exchange = fixtures::load("tools_list_search.json");
    assert_eq!(
        exchange
            .response
            .body
            .pointer("/result/cacheScope")
            .and_then(|v| v.as_str()),
        Some("public")
    );

    // Act & Assert:
    // - Member A (granted `search:tool:web`) calls `tools/list`: receives only
    //   `web` and `cacheScope: "private"`.
    // - Member B (granted `search:tool:news`) calls `tools/list` against the
    //   same server: receives only `news` and `cacheScope: "private"`.
    todo!("milestone 17: wire MCP tools/list filtering for scenario 3");
}

/// Scenario 4: Header and body disagree.
///
/// On server `files`'s path, `Mcp-Name: read` with `params.name` `delete`,
/// and separately a POST with no `MCP-Protocol-Version`: each refused with
/// HTTP 400 and JSON-RPC `-32020` before sending.
#[tokio::test]
#[ignore = "milestone 17: pending MCP header and body agreement slice"]
async fn s04_header_and_body_disagree() {
    // Arrange
    let mismatch = fixtures::load("tools_call_header_mismatch.json");
    let missing_version = fixtures::load("tools_call_missing_version.json");
    assert_eq!(mismatch.response.status, 400);
    assert_eq!(missing_version.response.status, 400);

    // Act & Assert:
    // - Send `mismatch.request` (`Mcp-Name: read`, `params.name: delete`):
    //   expect HTTP 400, JSON-RPC error `-32020`, zero upstream calls.
    // - Send `missing_version.request` (no `MCP-Protocol-Version`):
    //   expect HTTP 400, JSON-RPC error `-32020`, zero upstream calls.
    todo!("milestone 17: wire MCP header validation for scenario 4");
}

/// Scenario 5: No token passthrough.
///
/// The client's bearer token never appears in the upstream request (the
/// fixture asserts the `Authorization` it received is the server's
/// configured credential, or absent); a token whose audience is the upstream
/// server, or Garmr's LLM audience, is refused 401.
#[tokio::test]
#[ignore = "milestone 17: pending MCP resource-server auth and upstream credential slice"]
async fn s05_no_token_passthrough() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert!(exchange.request.header("authorization").is_none());

    // Act & Assert:
    // - Valid client token for this MCP resource URL succeeds; upstream mock
    //   asserts `Authorization` equals the server's configured credential (or
    //   is absent when none is configured) and never equals the client's token.
    // - Token with audience = upstream server URL -> HTTP 401.
    // - Token with audience = Garmr's LLM audience -> HTTP 401.
    todo!("milestone 17: wire MCP audience validation and credential swap for scenario 5");
}

/// Scenario 6: Token in the query string is refused.
#[tokio::test]
#[ignore = "milestone 17: pending MCP auth query-string refusal slice"]
async fn s06_token_in_query_string_refused() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.request.path, "/mcp");

    // Act & Assert:
    // - Send request with `?access_token=...` in the query string.
    // - Expect refusal before forwarding; upstream receives nothing.
    todo!("milestone 17: wire MCP query-string token refusal for scenario 6");
}

/// Scenario 7: The intersection.
///
/// An agent granted every tool on `files` acting for a person granted only
/// tool `read` on `files` can call `read` and is refused `write`; the ledger
/// records the chain.
#[tokio::test]
#[ignore = "milestone 17: pending 6a delegation chain intersection slice"]
async fn s07_delegation_chain_intersection() {
    // Arrange
    let files_tools = fixtures::load("tools_list_files.json");
    assert_eq!(files_tools.server, "files");

    // Act & Assert:
    // - Verified delegation chain: agent (`files:*`) acting for person
    //   (`files:tool:read`).
    // - `tools/call` `files:read` succeeds and ledger records the `act` chain.
    // - `tools/call` `files:write` is refused `mcp_not_allowed`; upstream
    //   receives nothing.
    todo!("milestone 17: wire delegation chain intersection for scenario 7");
}

/// Scenario 8: Call budget, strict burst.
///
/// A member with a 10-call daily budget fires 50 concurrent calls: at most
/// 10 are forwarded and the counted total never exceeds 10.
#[tokio::test]
#[ignore = "milestone 17: pending tool_calls budget measure and strict hold slice"]
async fn s08_call_budget_strict_burst() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.server, "search");

    // Act & Assert:
    // - Configure a strict 10-call daily `tool_calls` budget for the member.
    // - Fire 50 concurrent `tools/call` requests.
    // - Assert upstream received at most 10 calls and settled `tool_calls` <= 10.
    todo!("milestone 17: wire tool_calls strict burst test for scenario 8");
}

/// Scenario 9: Priced and unpriced.
///
/// A tool priced at $0.01 a call settles $0.01 against a dollar budget; an
/// unpriced tool settles $0 flagged `unpriced` and still counts one call.
#[tokio::test]
#[ignore = "milestone 17: pending MCP tool pricing and unpriced settlement slice"]
async fn s09_priced_and_unpriced_tools() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.server, "search");

    // Act & Assert:
    // - Priced tool ($0.01 / call): settles 10_000 micros and 1 call against
    //   dollar and call budgets.
    // - Unpriced tool: settles $0 flagged `unpriced` and counts 1 call.
    todo!("milestone 17: wire MCP pricing settlement for scenario 9");
}

/// Scenario 10: Tool error vs protocol error.
///
/// `isError: true` counts one call; a JSON-RPC unknown-tool error counts
/// none, flagged `upstream_error`.
#[tokio::test]
#[ignore = "milestone 17: pending MCP settlement classification slice"]
async fn s10_tool_error_vs_protocol_error() {
    // Arrange
    let tool_err = fixtures::load("tools_call_is_error.json");
    let proto_err = fixtures::load("tools_call_protocol_error.json");
    assert_eq!(
        tool_err
            .response
            .body
            .pointer("/result/isError")
            .and_then(|v| v.as_bool()),
        Some(true)
    );
    assert!(proto_err.response.body.pointer("/error/code").is_some());

    // Act & Assert:
    // - `tool_err`: settles 1 call (and price) with no error flag.
    // - `proto_err`: settles 0 calls, flagged `upstream_error`.
    todo!("milestone 17: wire MCP error settlement rules for scenario 10");
}

/// Scenario 11: Input required.
///
/// An `input_required` result settles 0 flagged `input_required`; the
/// client's follow-up call counts one.
#[tokio::test]
#[ignore = "milestone 17: pending MCP input_required settlement slice"]
async fn s11_input_required_and_followup() {
    // Arrange
    let input_req = fixtures::load("tools_call_input_required.json");
    let followup = fixtures::load("tools_call_input_followup.json");
    assert_eq!(
        input_req
            .response
            .body
            .pointer("/result/resultType")
            .and_then(|v| v.as_str()),
        Some("input_required")
    );
    assert_eq!(
        followup
            .response
            .body
            .pointer("/result/resultType")
            .and_then(|v| v.as_str()),
        Some("complete")
    );

    // Act & Assert:
    // - First call (`input_req`): settles 0 calls, flagged `input_required`.
    // - Follow-up call (`followup` echoing `requestState` and `inputResponses`):
    //   settles 1 call with no flag.
    todo!("milestone 17: wire MCP input_required settlement for scenario 11");
}

/// Scenario 12: Lost answer.
///
/// The fixture cuts the connection after receiving the call: one call
/// counts, flagged `usage_uncertain`.
#[tokio::test]
#[ignore = "milestone 17: pending MCP stream/connection-loss settlement slice"]
async fn s12_lost_answer_counts_usage_uncertain() {
    // Arrange
    let exchange = fixtures::load("tools_call_sse_complete.json");
    assert_eq!(
        exchange.response.header("content-type"),
        Some("text/event-stream")
    );

    // Act & Assert:
    // - Scripted TCP upstream reads the POST then closes the socket without
    //   sending a complete JSON-RPC response.
    // - Gateway settles 1 call (and price), flagged `usage_uncertain`.
    todo!("milestone 17: wire MCP lost-answer settlement for scenario 12");
}

/// Scenario 13: Settlement guarantee.
///
/// With failures injected at every await point of an MCP call (as 5a's
/// slice 1 tests do for LLM calls), every hold settles or expires exactly
/// once.
#[tokio::test]
#[ignore = "milestone 17: pending MCP failpoint settlement guarantee slice"]
async fn s13_settlement_guarantee_failpoints() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.protocol_version, PROTOCOL_VERSION);

    // Act & Assert:
    // - Inject failure at every await point across admit, send, observe, and
    //   settle of an MCP `tools/call`.
    // - Verify every hold settles or expires exactly once.
    todo!("milestone 17: wire MCP failpoint coverage for scenario 13");
}

/// Scenario 14: Old revision and removed methods refused.
///
/// A 2025-11-25 request with `Mcp-Session-Id`, and a `ping`, are each
/// refused with the static error naming `2026-07-28`, and the fixture
/// receives nothing.
#[tokio::test]
#[ignore = "milestone 17: pending MCP revision and method guard slice"]
async fn s14_old_revision_and_removed_methods_refused() {
    // Arrange
    let old_rev = fixtures::load("tools_call_old_revision.json");
    let ping = fixtures::load("removed_method_ping.json");
    assert_eq!(
        old_rev.request.header("mcp-protocol-version"),
        Some("2025-11-25")
    );
    assert_eq!(ping.request.rpc_method(), Some("ping"));

    // Act & Assert:
    // - Both requests are refused with a static JSON-RPC error naming
    //   `2026-07-28`.
    // - Upstream mock receives zero requests.
    todo!("milestone 17: wire MCP revision/method refusal for scenario 14");
}

/// Scenario 15: Uncounted methods, allowed and denied.
///
/// With a `resource` grant on `docs` and a `prompt` grant on `summarise`,
/// `resources/read` and `prompts/get` for them are forwarded, audited with
/// the caller, and count nothing. A member with only a `tool` grant on that
/// server is refused both with `mcp_not_allowed`, the fixture receives
/// nothing, and that member's `resources/list` and `prompts/list` answers
/// are empty. A member with no grant on the server is refused
/// `server/discover`.
#[tokio::test]
#[ignore = "milestone 17: pending MCP resources, prompts, and discovery slice"]
async fn s15_uncounted_methods_allowed_and_denied() {
    // Arrange
    let discover = fixtures::load("server_discover.json");
    let res_list = fixtures::load("resources_list_docs.json");
    let res_read = fixtures::load("resources_read_docs.json");
    let prompt_list = fixtures::load("prompts_list.json");
    let prompt_get = fixtures::load("prompts_get_summarise.json");
    assert_eq!(discover.request.rpc_method(), Some("server/discover"));
    assert_eq!(res_list.request.rpc_method(), Some("resources/list"));
    assert_eq!(res_read.request.rpc_method(), Some("resources/read"));
    assert_eq!(prompt_list.request.rpc_method(), Some("prompts/list"));
    assert_eq!(prompt_get.request.rpc_method(), Some("prompts/get"));

    // Act & Assert:
    // - Caller with resource + prompt grants: `resources/read` and
    //   `prompts/get` succeed, are audited, and count 0 calls / $0.
    // - Caller with only a `tool` grant: both refused `mcp_not_allowed`
    //   (zero upstream calls), and `resources/list` + `prompts/list` return
    //   empty lists with `cacheScope: "private"`.
    // - Caller with no grant on the server: `server/discover` refused
    //   `mcp_not_allowed` (zero upstream calls).
    todo!("milestone 17: wire MCP uncounted methods for scenario 15");
}

/// Scenario 16: Ephemeral mode.
///
/// Scenarios 1, 2, 8 and 9 pass with no database, from a seed file's
/// allowlists and budgets.
#[tokio::test]
#[ignore = "milestone 17: pending MCP seed file and ephemeral mode slice"]
async fn s16_ephemeral_mode_from_seed() {
    // Arrange
    let exchange = fixtures::load("tools_call_complete.json");
    assert_eq!(exchange.server, "search");

    // Act & Assert:
    // - Load MCP allowlists and `tool_calls` budgets from a seed file with no
    //   Postgres (`MemoryBudgetGate` + `MemorySink`).
    // - Verify scenarios 1, 2, 8, and 9 pass in ephemeral mode.
    todo!("milestone 17: wire MCP ephemeral mode for scenario 16");
}

/// Scenario 17: Admin API.
///
/// Allowlists are created, listed and removed through `/admin/v1` routes
/// present in `docs/admin-api.openapi.yaml`, each change writing one audit
/// row; `GET /admin/v1/mcp/servers` lists the declared servers with their
/// prices and trusted flag, and its body never contains a credential or base
/// URL.
#[tokio::test]
#[ignore = "milestone 17: pending MCP admin API routes slice"]
async fn s17_admin_api_allowlists_and_servers() {
    // Arrange
    let discover = fixtures::load("server_discover.json");
    assert_eq!(discover.server, "search");

    // Act & Assert:
    // - Create, list, and delete MCP allowlist entries via `/admin/v1` routes
    //   documented in `docs/admin-api.openapi.yaml`, asserting one audit row
    //   per change.
    // - `GET /admin/v1/mcp/servers` returns declared servers, paths, prices,
    //   and `trusted` flag, and never leaks any credential or upstream base URL.
    todo!("milestone 17: wire MCP admin API for scenario 17");
}

/// Scenario 18: Arguments in headers.
///
/// A tool that mirrors a parameter into `Mcp-Param-<name>`: the header value
/// never appears in the ledger, logs or metrics, a header that disagrees
/// with the body is refused 400 `-32020`, and a guardrail callout sees the
/// value.
#[tokio::test]
#[ignore = "milestone 17: pending MCP Mcp-Param header validation and callout slice"]
async fn s18_arguments_in_headers() {
    // Arrange
    let exchange = fixtures::load("tools_call_header_param.json");
    assert_eq!(
        exchange.request.header("mcp-param-path"),
        Some("/private/secret-arg-value.txt")
    );

    // Act & Assert:
    // - Matching `Mcp-Param-path` is forwarded; "/private/secret-arg-value.txt"
    //   never appears in the ledger, logs, or metrics.
    // - Disagreeing `Mcp-Param-path` is refused HTTP 400 with JSON-RPC `-32020`
    //   before sending.
    // - Guardrail callout projection receives the mirrored header value with
    //   the tool arguments.
    todo!("milestone 17: wire Mcp-Param header handling for scenario 18");
}

/// Scenario 19: Rate limit on uncounted requests.
///
/// A member at 5b's request-rate limit is refused `resources/read` as well
/// as `tools/call`.
#[tokio::test]
#[ignore = "milestone 17: pending 5b request-rate limit on all MCP methods slice"]
async fn s19_rate_limit_on_uncounted_requests() {
    // Arrange
    let res_read = fixtures::load("resources_read_docs.json");
    let tool_call = fixtures::load("tools_call_complete.json");
    assert_eq!(res_read.request.rpc_method(), Some("resources/read"));
    assert_eq!(tool_call.request.rpc_method(), Some("tools/call"));

    // Act & Assert:
    // - Exhaust the member's 5b request-rate limit.
    // - Assert both `resources/read` and `tools/call` are refused before
    //   forwarding.
    todo!("milestone 17: wire 5b rate limit on MCP methods for scenario 19");
}

/// Scenario 20: Resource URI matching.
///
/// With a prefix grant on `file:///docs/`, `resources/read` of
/// `file:///docs/a.md` is forwarded as sent; traversal, encoded slashes,
/// dot segments, double encodings (including forms revealed only after
/// RFC 3986 normalisation), and encoded slashes in the query are each
/// refused with `mcp_not_allowed` (or as unreadable), and the fixture
/// receives nothing. `resources/templates/list` keeps `file:///docs/{name}`
/// and drops `file:///secrets/{name}`.
#[tokio::test]
#[ignore = "milestone 17: pending RFC 3986 resource URI normalisation and refusal slice"]
async fn s20_resource_uri_matching() {
    // Arrange
    let allowed = fixtures::load("resources_read_docs.json");
    let templates = fixtures::load("resources_templates_list_docs.json");
    assert_eq!(
        allowed.request.header("mcp-name"),
        Some("file:///docs/a.md")
    );
    assert_eq!(
        templates.request.rpc_method(),
        Some("resources/templates/list")
    );
    let refused_uris = [
        "file:///docs/../secrets",
        "file:///docs/%2e%2e/secrets",
        "file:///docs/..%2fsecrets",
        "file:///docs/./a.md",
        "file:///docs/%252e%252e/secrets",
        "file:///docs/a%2541.md",
        "file:///docs/%25%32%45%25%32%45/secrets",
        "file:///docs/%25%32%46secrets",
        "file:///docs/a.md?p=..%2Fsecrets",
    ];
    assert_eq!(refused_uris.len(), 9);

    // Act & Assert:
    // - `file:///docs/a.md` is forwarded as sent.
    // - Every URI in `refused_uris` is refused with `mcp_not_allowed` (or as
    //   unreadable) and upstream receives nothing.
    // - `resources/templates/list` keeps `file:///docs/{name}` and drops
    //   `file:///secrets/{name}` with `cacheScope: "private"`.
    todo!("milestone 17: wire resource URI matching for scenario 20");
}

/// Scenario 21: Levels combine.
///
/// The org grants `files:*`, the member's team grants only tool `read` on
/// `files`, the member's key has no entry: the member may call `read` and is
/// refused `write`. A member of two IdP groups granting tools `read` and
/// `list` respectively may call both. An IdP group granting `slack:*` grants
/// nothing where the org has no entry for `slack`.
#[tokio::test]
#[ignore = "milestone 17: pending multi-level allowlist combination slice"]
async fn s21_allowlist_levels_combine() {
    // Arrange
    let files_tools = fixtures::load("tools_list_files.json");
    assert_eq!(files_tools.server, "files");

    // Act & Assert:
    // - Org `files:*` ∩ Team `files:tool:read` (key empty) -> `read` allowed,
    //   `write` refused `mcp_not_allowed`.
    // - Member in IdP groups granting `files:tool:read` and `files:tool:list`
    //   (under org `files:*`) -> both `read` and `list` allowed (union across
    //   groups).
    // - IdP group granting `slack:*` with no org grant on `slack` -> refused
    //   `mcp_not_allowed` (org is the ceiling).
    todo!("milestone 17: wire multi-level allowlist combination for scenario 21");
}

/// Scenario 22: A server's own spelling.
///
/// The fixture's `resources/list` names `x://Host/a%7Eb` and the member
/// holds an exact grant on `x://host/a~b`: `resources/read` of
/// `x://Host/a%7Eb` and of `x://HOST/a%7eb` are both allowed, and the
/// fixture receives each exactly as the client sent it. `x://host/a~c` is
/// refused with `mcp_not_allowed` and the fixture receives nothing.
#[tokio::test]
#[ignore = "milestone 17: pending exact-spelling resource URI forwarding slice"]
async fn s22_server_own_spelling_forwarded_as_sent() {
    // Arrange
    let list = fixtures::load("resources_list_spelling.json");
    let mixed = fixtures::load("resources_read_spelling_mixed.json");
    let upper = fixtures::load("resources_read_spelling_upper.json");
    assert_eq!(
        list.response
            .body
            .pointer("/result/resources/0/uri")
            .and_then(|v| v.as_str()),
        Some("x://Host/a%7Eb")
    );
    assert_eq!(mixed.request.header("mcp-name"), Some("x://Host/a%7Eb"));
    assert_eq!(upper.request.header("mcp-name"), Some("x://HOST/a%7eb"));

    // Act & Assert:
    // - With exact grant `x://host/a~b`:
    //   - `resources/read` of `x://Host/a%7Eb` succeeds; upstream receives
    //     `x://Host/a%7Eb` byte-for-byte.
    //   - `resources/read` of `x://HOST/a%7eb` succeeds; upstream receives
    //     `x://HOST/a%7eb` byte-for-byte.
    //   - `resources/read` of `x://host/a~c` is refused `mcp_not_allowed`;
    //     upstream receives nothing.
    todo!("milestone 17: wire exact-spelling resource forwarding for scenario 22");
}
