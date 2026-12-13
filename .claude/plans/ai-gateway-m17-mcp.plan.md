# Plan: Milestone 17, the MCP gateway

*Status: approved by Product on 2026-12-13, on the board's decision of the same day (10:35 am Sydney) to build milestone 17 now, in parallel, in the Antigravity lane (`garmr-marketing` `hq/antigravity/RULES.md`). Engineering may object on correctness or safety; anything else changes by a pull request to this file.*

Sources: the PRD's "MCP gateway (milestone 17)" section and its milestone 17 row; [ADR 0009](../../docs/adr/0009-mcp-gateway.md), which is the design: this plan slices it and adds nothing to it; the MCP specification, revision 2026-07-28, as ADR 0009 cites it.

## Summary

Garmr fronts remote MCP servers the operator declares, over Streamable HTTP at revision 2026-07-28: it checks every request's headers against its body, allows only what the caller's grants allow (deny by default), never passes the client's token on, counts each `tools/call` as one call against call budgets, prices it only from the operator's price, and records it without its arguments or result. ADR 0009 says what and why. This plan says in what order, so that the first slices need only what is on `main` today and the rest wait for the milestone that gives them what they need.

## How it is built (the lane)

- **Every slice below is marked Antigravity:** built by the Antigravity lane (Gemini), by `hq/antigravity/RULES.md`, on branches `ag/m17-<slice>` from `main`, one slice per pull request, labelled `lane:antigravity`. Hugo reviews; Rosa reviews any change to the kernel (`proxy/kernel.rs`, `proxy/context.rs`), the outbox (`record/outbox.rs`), a migration or `config`. Dan and Haruto do not build milestone 17.
- **Behind a Cargo feature, `mcp`, off by default.** New code under `src/mcp/` and `tests/it/mcp/` (declared in `tests/it/main.rs` under `#[cfg(feature = "mcp")]`). A release build without the feature contains no MCP route, config key or reason code, and `cargo clippy --lib --bins -- -D warnings` stays clean without it. The feature turns on by default only when milestone 17 is whole, in its own pull request.
- **A change outside `src/mcp/` and `tests/it/mcp/`** (a kernel phase, the outbox, a migration, `config`, `error`) is its own small pull request first, naming the slice that needs it. Dan sees it before review: he keeps the hooks ADR 0009 section 5 asks of 5a, and a lane change must not reshape them.
- **Checks.** The repository's checks plus `cargo clippy --all-targets --features mcp -- -D warnings` and `cargo nextest run --features mcp`. CI runs both on every pull request before slice 1 merges (a workflow change, Haruto's, the board's merge), since slice 1's tests compile only with the feature and a change elsewhere could otherwise break them unseen; slice 1 waits for it. Until then, a lane pull request's body pastes their result.
- **Nothing public claims MCP support until milestone 17 is merged whole** (PRD; ADR 0009, Consequences). No README, site, `docs/glossary.md`, docs reason-code list or changelog entry names MCP before then: they gain the new words (`tool_call`, `tool_calls`, `mcp_not_allowed`, the server and tool labels) in slice 6's pull request that turns the feature on. In code, each new word sits behind the feature from the slice that builds it.
- **What waits for another milestone** is marked in each slice. A slice never builds a stand-in for 5b, 6a or 10: it waits.

## Slices

### Slice 1: recorded fixtures and the 22 scenarios as tests (Antigravity; needs only `main`; may start before this plan merges)

- **Re-read the specification first.** ADR 0009 line 15: its quotations are word for word only where marked; the others are paraphrase. Read the 2026-07-28 pages directly (Authorization, its security considerations, Tools, the changelog, the transport page, and the security best practices page) and list in the pull request every point where the page differs from the ADR. A difference is reported to Product before any test relies on it; the ADR changes by its own pull request.
- **Record real exchanges against locally run servers.** At least two MCP servers built on an official MCP SDK release that implements revision 2026-07-28, pinned by version (and digest where an image is used), run on the recording machine: no hosted server, no network beyond the package registry, no credential. One server offers tools (including one that answers `isError: true`, one that answers `input_required`, and one that mirrors a parameter into `Mcp-Param-<name>`); one offers resources and prompts (including `x://Host/a%7Eb` and a `file:///docs/{name}` template). The recording script is committed (`scripts/mcp/record-fixtures.sh` or beside the tests), so anyone can record again; the fixtures go in `tests/it/mcp/fixtures/` with the SDK, its version and the revision in a header. A fixture holds no real token: the server's configured credential is a fixed test value.
- **The 22 scenarios of ADR 0009 section 6 as tests**, one test per scenario (two where a scenario has a part that waits, below), in `tests/it/mcp/`, each `#[ignore = "milestone 17 slice N"]` naming the slice that un-ignores it, each written to the scenario's text in Arrange-Act-Assert form and driving the real router against a scripted upstream that replays the fixtures. A test is un-ignored only in the slice that makes it pass.
- **Kill rule:** if no official SDK release implements 2026-07-28 when the slice starts, stop, report it to Product with what the SDKs do implement, and record nothing: fixtures from an earlier revision would test the wrong protocol (ADR 0009 refuses earlier revisions).
- **Acceptance:** the fixtures and the script on `main`; 22 scenario tests compile with `--features mcp` and are ignored; the specification differences listed (or "none") in the pull request.

### Slice 2: MCP as a third endpoint behind the feature (Antigravity; needs only `main`)

- **Declared servers.** `[[mcp_servers]]` in the config (under the feature; refused with a pointer to the feature without it): `slug` (the same rules as provider slugs, and never one of them), `base_url` (no userinfo; `http://` beyond loopback needs `allow_cleartext`), an optional credential variable (read as provider keys are: a `Secret`, `*_FILE` honoured, never one of Garmr's own, sent as a sensitive header), `trusted` (default false), `allowed_origins` (empty by default, so any `Origin` is refused unless listed), optional prices (read in slice 3, refused until then). `garmr check` lists them; no URL or secret printed.
- **The endpoint.** Each server at its own path on the gateway's listener, a third kernel endpoint beside `/v1/messages` and `/v1/chat/completions` with its own facts (method, server, kind, name), never a provider `WireFormat` (ADR 0009 section 5). Streamable HTTP forwarding with Garmr's own credential; the client's `Authorization` is never forwarded, logged or stored; a token in the query string refused.
- **The header and body checks.** `Mcp-Method` and `Mcp-Name` against the body (a Base64-form value decoded first), and `MCP-Protocol-Version` present and supported: a mismatch or a missing required header is HTTP 400 with JSON-RPC `-32020` before anything is sent. Garmr does not compare `Mcp-Param-*` headers with the body (ADR 0009 section 7, point 4): it forwards them as one bounded family, refusing more than 32 of them or a value over 8 KiB with 400 before sending, and the upstream server judges their agreement. Refusals, `Origin`, `Mcp-Session-Id`, `subscriptions/listen` and `Mcp-Param-*` forwarding exactly as ADR 0009 sections 1 to 4 state them after its section 7 rulings (#96, merged 2026-12-13): an earlier revision 400 `-32022`, an undefined or removed method 404 `-32601`, `GET`/`DELETE` 405, an unlisted `Origin` 403, `Mcp-Session-Id` dropped, `Mcp-Param-*` forwarded as one bounded family and never logged, Garmr's own refusals `-31000`. The pull request names each new reason code and Product approves the names before it merges. #96 is on `main`, so slice 2 may start.
- **Deny-by-default allowlists on today's identity.** Grants on (server, kind, name) for an org, team, member or key, combined as ADR 0009 section 3 says (the org the ceiling, each level with an entry narrowing), the resource URI rules exactly as section 3 states them (normalise once, refuse dot segments, encoded slashes and double encodings on both forms, check the normalised URI, forward the URI as sent), lists filtered, `cacheScope: private` set on every forwarded answer that carries it (all six results, ADR 0009 section 7, point 7), `server/discover` only with a grant on that server. Grants come from the seed file (ephemeral mode included) and from audited admin API routes in `docs/admin-api.openapi.yaml`, with `GET /admin/v1/mcp/servers` (slug, path, prices, trusted; never a credential or base URL). **Feature-gated routes in the spec:** each such operation carries `x-garmr-feature: mcp`, and `tests/it/admin_api/spec.rs` compares the router's routes with the spec's operations whose feature is built (all of them with `--features mcp`, none of the marked ones without), so `the_spec_lists_exactly_the_router_s_routes` passes both ways; that test change and the marker come in slice 2's first pull request, before any MCP route. **The data model is the target kind of the one allowlist model 6a will own** (ADR 0009 section 5): Dan reviews its shape before its migration, so 6a adds model targets, IdP groups, agents and the chain to it rather than building a second one. The storage is its own small pull request first (a migration: Rosa reviews).
- **Per-call audit and the request kind.** `RequestKind::ToolCall` (`tool_call`) on the completed event, so the usage log line, metrics (`server` and `tool` labels, capped with `other`) and decision records (naming the grant that allowed or refused) handle it with no new event type; the outbox change is its own small pull request (Rosa reviews). Every forwarded or refused request writes its record with the caller; never arguments, results or header copies of arguments. The new reason code `mcp_not_allowed` is added to `ReasonCode` in this slice (codes are never renamed).
- **Not yet:** no counting, holds or dollars (slice 3); no rate limit (slice 4); no IdP tokens or chain (slice 5); no guardrail callout (slice 6). A `tools/call` in this slice is forwarded and recorded, never counted.
- **Un-ignores:** scenarios 2, 3, 4, 6, 14, 15, 20 and 22; 5 for gateway keys (no passthrough); 17 (the admin routes and the server read); 18's header parts (forwarded as sent, never stored, the 33rd header refused 400; the server's `-32020` for a mismatch settles in slice 3); 21's org and team parts.

### Slice 3: per-call prices, holds and settlement (Antigravity; needs only `main`)

- **The measure.** Milestone 17's migration (ADR 0009 section 5): a measure column on the ledger's `reserve` and `settle` rows, `tool_calls` budgets at every level budgets exist today (org, team, member), and their counters. Its own small pull request first, Rosa reviews; Dan decides with the lane whether counters take the measure as a value or a column, since 5b is keying counters by measure in stream B, and the later of the two adapts to the earlier.
- **Prices.** Per call, per tool or per server on the server's entry (exact `Micros`, `$0` allowed); a call with no price counts one call and $0, flagged `unpriced`.
- **Holds and settlement.** Strict holds one call (plus its price) before forwarding; loose refuses only a used-up budget; the settlement table in ADR 0009 section 4 exactly (`complete` and `isError` count one; `input_required` zero, flagged; a protocol error zero, `upstream_error`; a lost answer one, `usage_uncertain`); 5a's settlement guarantee and the reaper hold for a call count as for dollars. The ledger entry is kind `tool_call` with the server, the tool label, the outcome and the identity; never arguments or results.
- **Ephemeral mode** from the seed file's grants and call budgets.
- **Un-ignores:** scenarios 1, 8, 9, 10, 11, 12, 13 and 16; 18's mismatch part (the server's `-32020` settles 0, flagged `upstream_error`).

### Slice 4: rate limits on every MCP request (Antigravity; waits for 5b's slice 1)

- 5b's request-rate limit applied to every MCP request, counted or not, and keys per server and per tool (ADR 0009 sections 1 and 4).
- **Un-ignores:** scenario 19.

### Slice 5: IdP tokens, protected-resource metadata and the delegation chain (Antigravity; waits for 6a)

- RFC 9728 metadata per server path naming the org's issuer; an IdP token accepted only with that resource's URL as its audience (Garmr's LLM audience and the upstream's refused 401); the intersection of the person and every verified agent in the chain; IdP groups as one level; agents and keys as levels.
- Whether per-user upstream tokens (ID-JAG) come with it is decided here, by Product, when 6a merges (ADR 0009, Consequences).
- **Un-ignores:** scenario 7; 5's audience part; 21's IdP group parts.

### Slice 6: guardrail callouts on tool arguments (Antigravity; waits for 10)

- The `read_tool_arguments` capability of `garmr-callout/v1` (5c) shown a tool call's arguments and their `Mcp-Param-<name>` copies, request-side only; a redaction applies to both.
- **Un-ignores:** scenario 18's callout part. With it, milestone 17 is whole: the feature turns on by default in its own pull request, `docs/limitations.md` gains the `input_required` and inner-spend notes ADR 0009 section 4 asks for, and the public position of 2026-11-16 changes by Marketing's hand.

## Acceptance for the milestone

All 22 scenarios of ADR 0009 section 6 pass un-ignored against the recorded fixtures, with and without a database where the scenario says so, and the repository's full checks pass with the feature on and off.

## Kill rules

- Slice 1's, above.
- If a slice needs a change to a 5a contract that Dan judges reshapes it (beyond adding a variant, a measure or an endpoint), the slice stops and the question comes to Product with Dan's view; stream A is not reordered for milestone 17.
- If the lane's pull requests take Hugo's or Rosa's review time from stream A or F, stream A and F go first and the lane waits; Product is told in the reviewer's run report.

## Review follow-ups

- **Scenarios 8, 12 and 13 test less than ADR 0009 section 6 says** (Hugo's review of #85 at e9f274b, MEDIUM, not blocking slice 1). Scenario 13 injects no failures, scenario 12 never checks `usage_uncertain`, and scenario 8 never checks the counted total. Slice 3 rewrites all three to the scenario's text before it un-ignores them, and its PR shows each one failing without the code it covers. Owner: the Antigravity lane. Hugo checks it in slice 3's review.
- **The seven specification differences** that slice 1 found (#85) are ruled on in ADR 0009 section 7 (#96). Slice 2 follows them. Scenarios 4, 6, 14, 15 and 18 change text: the ignored tests that slice 1 wrote for them are brought up to date in the slice that un-ignores them.
- **Two notes for slice 2 from Hugo's review of #96** (LOW). (1) When slice 2 ships, `docs/limitations.md` says that a refusal by Garmr's allowlist is HTTP 403 with no `insufficient_scope` challenge, and why (ADR 0009 section 7, point 6), so that a client author is not surprised. (2) The 404 `-32601` answer to a client-to-server notification sends `"id": null`, as JSON-RPC 2.0 requires for an error with no request id, and scenario 14's `notifications/cancelled` case checks for it.
- **`CLAUDE.md` module map** (Rosa's review of #93, LOW). `CLAUDE.md`'s module map does not list `mcp` or `config/mcp_servers.rs` yet; both are added in slice 6's docs pull request when the `mcp` feature turns on by default.
