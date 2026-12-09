# ADR 0009: Garmr's MCP gateway authorises, counts and records tool calls, and never passes a token through

- **Status:** Proposed (draft, decided by Product 2026-12-03, revised 2026-12-04 after the Reviewer's and Engineering's reviews on #43, and 2026-12-08 for resource URI forwarding (#55's review); for milestone 17, nothing built). Engineering reviews it at the daily catch-ups and may object on correctness or safety.
- **Date:** 2026-12-03
- **Milestone:** 17 (the MCP gateway); it names contracts that milestones 5a, 5b, 5c and 6a must settle with MCP in mind
- **Builds on:** [ADR 0002](0002-spend-ledger-postgres.md) (the ledger), [ADR 0004](0004-failure-and-exhaustion-policy.md) (outage and exhaustion policies), [ADR 0005](0005-extensions-config.md) (extensions and capabilities), [ADR 0008](0008-what-stays-open.md) (what stays open)
- **Specification:** the Model Context Protocol, revision **2026-07-28** (the revision `latest` resolved to when read; the previous one is 2025-11-25). Pages read on 2 and 3 December 2026:
  - Authorization: <https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization>
  - Authorization security considerations: <https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/security-considerations>
  - Tools: <https://modelcontextprotocol.io/specification/2026-07-28/server/tools>
  - Key changes: <https://modelcontextprotocol.io/specification/2026-07-28/changelog>
  - Security best practices: <https://modelcontextprotocol.io/docs/2026-07-28/tutorials/security/security_best_practices>
  - The transport, caching and discovery pages, read by the Reviewer on 3 December for the facts marked so below.

  **How these pages were read.** The pages were read through helper sessions that reported their text; the authorization page was fetched on 3 December, and the security best practices page could not be fetched on 3 or 4 December. Quotations below are word for word only where marked as checked; the others are paraphrase until milestone 17's plan re-reads the pages directly, and the plan does so before any of them is relied on.

## Context

Milestone 17 is an MCP gateway that reuses Garmr's identity (6a), guardrails (10), ledger and policies. It is built last in stream A, but its shape constrains contracts that are being written now: 5a's kernel phases and request context, 5b's counters, 5c's callout schema and 6a's token validation. If those assume every request is an LLM call priced in tokens, milestone 17 means reopening four frozen contracts. This record settles what the gateway does early enough to avoid that.

What the specification says, and what it leaves to us:

- **Authorization is optional, and HTTP only.** The authorization page (checked word for word): "Authorization is OPTIONAL for MCP implementations." and "Implementations using an STDIO transport SHOULD NOT follow this specification, and instead retrieve credentials from the environment." A protected MCP server is an OAuth 2.1 resource server and publishes OAuth 2.0 Protected Resource Metadata (RFC 9728) (paraphrase), and (checked word for word) "Access tokens MUST NOT be included in the URI query string".
- **Tokens are bound to one server, and never passed on.** The security considerations page (checked word for word): servers "MUST validate that tokens presented to them were specifically issued for their use". The authorization page (checked word for word): "MCP servers MUST validate that access tokens were issued specifically for them as the intended audience, according to RFC 8707 Section 2" and "MCP servers MUST NOT accept or transit any other tokens." And from the security considerations (checked word for word): "If the MCP server makes requests to upstream APIs, it may act as an OAuth client to them. The access token used at the upstream API is a separate token, issued by the upstream authorization server. The MCP server MUST NOT pass through the token it received from the MCP client." A gateway in front of MCP servers is exactly that server: it validates the client's token for itself and uses a separate credential upstream.
- **Confused deputy.** "Attackers can exploit MCP servers acting as intermediaries to third-party APIs, leading to confused deputy vulnerabilities." "MCP proxy servers using static client IDs MUST obtain user consent for each dynamically registered client before forwarding to third-party authorization servers."
- **Tools.** `tools/list` "MAY vary by the authorization presented on the request" and must not vary per connection. `tools/call` takes a `name` and `arguments`; its result has a `resultType` (`complete` or `input_required`), content, and `isError` for a tool that ran and failed. Unknown tools and malformed requests are JSON-RPC protocol errors. Clients "MUST consider tool annotations to be untrusted unless they come from trusted servers." Servers must rate limit tool invocations; clients should log tool use for audit. **The tools page says nothing about usage, billing or cost.** Every rule below about counting tool calls is Garmr's own.
- **2026-07-28 made MCP stateless.** "Remove protocol-level sessions and the `Mcp-Session-Id` header"; no `initialize` handshake. `server/discover` returns the server's supported versions, capabilities and identity, not a list of tools. `ping`, `logging/setLevel` and `notifications/roots/list_changed` are removed. Streamable HTTP POSTs must carry `Mcp-Method` and `Mcp-Name` headers (the latter with `params.name` or `params.uri` for `tools/call`, `resources/read` and `prompts/get`) and `MCP-Protocol-Version`, each checked against the body; a mismatch or a missing required header is HTTP 400 with JSON-RPC error `-32020` (`HeaderMismatch`). A tool may mirror chosen parameters into `Mcp-Param-<name>` headers (`x-mcp-header`). `tools/list` results carry `ttlMs` and `cacheScope` (`public` or `private`; `private` "MUST NOT be shared across authorization contexts"). OpenTelemetry trace context travels in `_meta`. Multi round-trip requests (`InputRequiredResult`) replace server-initiated sampling and elicitation. The HTTP+SSE transport, roots, sampling and logging are deprecated.

Statelessness matters most: every MCP request is a self-contained HTTP request that names its method and tool, which is the shape Garmr's kernel already runs (one request in, phases, one record out).

## Decision

### 1. What the gateway does, and what it does not

**Does.** Garmr fronts **remote MCP servers the operator declares** in config, each by slug (as `[[providers]]` are), at its own path on the gateway's listener, over Streamable HTTP, for protocol revision 2026-07-28 and later. For each request it:

- authenticates the caller and records who they are (6a's identity, actor type and delegation chain);
- reads the JSON-RPC method and the name or URI it targets, and refuses a request whose `Mcp-Method`, `Mcp-Name` or `MCP-Protocol-Version` header disagrees with its body, or that lacks one the revision requires, with HTTP 400 and the specification's JSON-RPC error `-32020` (`HeaderMismatch`), before anything is sent: a gateway that trusted the headers alone could be steered past its own allowlist;
- **checks the allowlist before every forwarded method, deny by default** (section 3): nothing reaches a server unless the caller's grants allow that method's target. A caller with no grant on a server gets nothing from it, not even `server/discover`;
- for `tools/call`: applies the policy order allowlists → rate limits → guardrails → budgets, holds, forwards with its own credential for that server, settles and records one ledger entry;
- for `resources/read` and `prompts/get`: checks the resource or prompt grant, then forwards and audits, uncounted in calls and dollars; `completion/complete` needs the grant on the prompt or resource it completes for;
- for `tools/list`, `resources/list`, `resources/templates/list` and `prompts/list`: forwards, then removes from the answer every entry the caller has no grant for;
- for `server/discover`: forwards and audits it unchanged to a caller with any grant on that server (it lists versions, capabilities and identity, nothing to filter);
- refuses, before sending, any method the revision does not define, including the methods 2026-07-28 removed (`ping`, `logging/setLevel`, `notifications/roots/list_changed`), with a static JSON-RPC error naming the supported revision, as it refuses an earlier revision;
- applies 5b's request-rate limit to **every** MCP request, counted or not, so uncounted methods and `input_required` answers cannot be used to send a server unlimited requests on Garmr's credential;
- for any other method the revision defines and this list does not name: `resources/subscribe` and `resources/unsubscribe`, if the revision has them, need the resource grant on that URI; notifications from client to server (cancellation, progress) need any grant on the server and are forwarded uncounted and rate limited; anything else defined is refused with `mcp_not_allowed` until milestone 17's plan names its grant (decided 2026-12-07; deny by default holds for methods as for targets);
- passes W3C trace context in `_meta` through, as it passes `traceparent` for LLM calls (milestone 9).

**Does not** (stated in the docs as out of scope, not as later work, unless marked):

- **stdio servers.** The specification gives them no authorization and has them take credentials from the environment; a local process is not something a network gateway can stand in front of.
- **Earlier protocol revisions** (2025-11-25 and before, with sessions and `Mcp-Session-Id`) and the deprecated HTTP+SSE transport: refused with a static error naming the supported revision. Revisit if, when milestone 17 starts, mainstream clients still speak only 2025-11-25.
- **Hosting or running MCP servers**, and a **tool registry or catalogue** (not planned in this project since 2026-11-21).
- **Changing tool results.** Results pass through unaltered. Tool *arguments* may be checked or redacted only through milestone 10's guardrail callouts, request-side, as prompts are.
- **Acting on tool annotations.** They are untrusted unless the operator marks the server trusted, and Garmr makes no decision from them.
- **Per-user consent with upstream servers' own authorization servers.** Garmr uses one credential per declared server (below). It does not register clients dynamically or broker a person's consent at the upstream; that would make it the "proxy server using static client IDs" the specification warns about. Per-user upstream tokens wait for ID-JAG (parked; milestone 17 starting is one of its triggers, see Identity in the PRD).
- **The human in the loop.** The specification wants a human able to deny tool invocations. That is the client's interface; Garmr's allowlists and budgets are policy, not a substitute for it.
- **A2A** stays parked.

### 2. Authentication: Garmr is the resource server, and never passes a token through

- Each declared server's path on Garmr is a protected resource. Garmr publishes its RFC 9728 metadata, naming the org's identity provider (6a's issuer) as the authorization server.
- Garmr accepts, as the bearer credential: an IdP token from 6a whose **audience is that resource's URL on Garmr** (not the upstream server's, and not Garmr's LLM audience), or a gateway key. Gateway keys stay valid because the specification makes authorization optional and most teams start with keys; a gateway key never leaves Garmr either.
- **Upstream, Garmr uses its own credential per server**, configured as provider keys are: a secret read from the variable the server's entry names (or its `*_FILE`), sent as a sensitive header, or no credential. The client's token is never forwarded, logged or stored. A token in the URL query string is refused, as the specification forbids it.
- Garmr uses that one service credential on behalf of many callers, which is the confused-deputy risk. The allowlist check in section 3 runs before every forwarded request, of every method, for that reason, and is deny by default.

### 3. Identity and authorisation: the intersection of the chain

- Every MCP request carries 6a's identity: member, team, key, end user (verified or asserted), agent and run ids, the actor type, and the RFC 8693 `act` chain.
- **Decided here, for LLM calls and tool calls alike: a request is authorised on the intersection of what the person may do and what every agent in its verified delegation chain may do**, not on the outermost actor alone. An agent acting for a person can never do more than that person, nor more than the agent itself was granted. This replaces the PRD's "authorisation is based on the outermost actor" (Identity) and is the rule 6a's child keys already refer to. Asserted identities remain labels only and grant nothing.
- **Per-group MCP allowlists.** Each entry's target is **(server, kind, name)**: kind `tool` (by tool name), `resource` (by URI, exactly or as a prefix) or `prompt` (by name), with `*` for every name of that kind on the server, and `server:*` granting every kind and name on the server, which the decision record says it covers. Entries are set for an org, team, IdP group, member, agent or key.
- **How a resource URI is matched** (decided 2026-12-07; forwarding and the refused shapes revised 2026-12-08 on the Reviewer's MEDIUM 3 on #55, and 2026-12-09 on the Reviewer's LOWs on #62). Garmr normalises the requested URI once, by RFC 3986 section 6.2.2: lower case for the scheme and host, upper case for the hex digits of every percent-encoding, and percent-encoded unreserved characters decoded. It refuses a URI that holds a dot segment in its path (`.` or `..`, plain or percent-encoded); an encoded `/` or `\` (`%2F`, `%5C`, either case) anywhere, the query and the fragment included, since a server may pass either on to a path; any double encoding anywhere, that is `%25` followed by two hex digits (which covers `%252e`, `%252f` and `%255c`, in either case, and every other character encoded twice); or a URI that the URI parser cannot read. Apart from those refusals, the query and the fragment are compared as characters after that normalisation and never decoded further. A grant is either an exact URI, which must equal the normalised URI byte for byte, or a prefix ending in `/`, which matches a normalised URI starting with it. A grant therefore covers every spelling of a URI that normalises to it (`x://Host/a%7Eb` and `x://host/a~b` alike), and no spelling that does not. **Garmr checks the normalised URI and forwards the client's URI as sent.** A resource URI is the server's own identifier: a server that lists `x://Host/a%7Eb` and matches it as a string would not know `x://host/a~b`. The normalisation steps left are equivalences RFC 3986 defines, so a server that resolves the URI reaches the resource the check allowed, and one that matches strings sees what it would see without Garmr. Dot segments and double encodings are refused rather than rewritten because they are where servers' own resolution differs (a string match, a path join, a filesystem with links, a second decode), so the bytes forwarded could name something the check did not. `resources/templates/list` is filtered like the other lists: a template stays only if a URI it can expand to could match one of the caller's grants, that is, its fixed prefix (up to the first variable) starts with a granted prefix or a granted prefix starts with it, or a granted exact URI starts with that fixed prefix; a `resources/read` of an expanded URI is checked again on its own.
- **How one principal's entries combine** (decided 2026-12-07), apart from the chain's intersection above: for each server, the org's entries are the ceiling (an org with no entry for a server grants nothing on it); the caller's IdP groups are one level, the union of their entries; and every other level (team, groups, member, agent, key) that has any entry for that server narrows to the intersection with it, while a level with no entry for that server narrows nothing. The chain's intersection is then taken across the person and each agent, each resolved this way. A declared server with no allowlist entry grants nothing, and a grant of one kind never implies another (a `tool` grant does not let the caller read resources). They are read and written only through audited admin API routes in `docs/admin-api.openapi.yaml`, as ADR 0008 requires, so any tool catalogue, a team's own or another project's, can drive them; and they are seed-file data, so ephemeral mode and milestone 11's `garmr apply` use them too.
- A request whose target is not allowed is refused before forwarding with a JSON-RPC error carrying the `garmr` object and one new reason code for every kind, **`mcp_not_allowed`** (decided now, since reason codes are never renamed; the decision record names the kind and the entry that was missing). A list answer never shows an entry the caller could not use, and because it then varies by caller, Garmr sets `cacheScope` to `private` on every list answer it filters.

- **The declared servers are readable through the admin API.** Milestone 17 ships a read-only `GET /admin/v1/mcp/servers` in `docs/admin-api.openapi.yaml`, as `GET /admin/v1/catalog` is for providers' prices: each declared server's slug, its path on Garmr, its price per call or per tool, and whether the operator marked it trusted. Never its upstream credential or base URL. Any admin client can then list what an allowlist may name and what a call costs without reading the gateway's config file (ADR 0008: every admin read ships as an admin API route). Decided 2026-12-04.

### 4. Budgets and the ledger: the unit is the call

- **What is counted: `tools/call` only.** Each forwarded `tools/call` POST is one call. Other methods are recorded in the audit trail and never counted in calls or dollars; they are still allowlisted (section 3) and rate limited (section 1).
- **A new measure, `tool_calls`,** beside requests, tokens and dollars: call budgets per period at every level budgets exist (org, team, member, key, end user), optionally per server or per tool. Rate limits per tool and per server come from 5b's policy slot (the specification requires servers to rate limit; Garmr adds the caller's side).
- **Dollars only from an operator's price.** A server entry may give a price per call, per tool or for the server (exact `Micros`, `$0` allowed, as self-hosted model rates are). A call with a price counts against dollar budgets. A call with none is recorded flagged `unpriced` and counts nothing in dollars, as forwarded unpriced models are today; its call count is still enforced. Garmr never invents a tool's cost.
- **Holds (strict):** one call, plus its price if it has one, held before forwarding, settled exactly once by 5a's settlement guarantee. Loose refuses only a used-up budget, as for LLM calls.
- **Settlement:**

  | What came back | Counts | Flag |
  |---|---|---|
  | A result with `resultType` `complete`, including `isError: true` (the tool ran and failed) | 1 call, and its price | none |
  | `resultType` `input_required` (the server needs more before it runs; the client's follow-up is a new call) | 0 | `input_required` |
  | A JSON-RPC protocol error from the server (unknown tool, malformed request) | 0 | `upstream_error` |
  | No answer, a cut connection or an unreadable answer after the call was sent | 1 call, and its price | `usage_uncertain` |
  | Refused by Garmr before sending | 0, nothing held | the refusal's reason |

  The `input_required` row is decided (2026-12-07), not left to the plan: it counts 0, flagged, whether or not a server does work before asking, as a provider's error before generation settles $0 by decision. Garmr cannot see a server's side effects either way; the flag keeps every such answer findable for milestone 13's reconciliation, the follow-up call counts one, and 5b's rate limit on every MCP request stops `input_required` answers being used for unlimited calls on Garmr's credential. When 17 ships, `docs/limitations.md` says so: a server that does paid work before asking for input is exactly the case the flag is for, and Garmr counts that answer 0.
- **What a call does not show.** If a tool spends money of its own (an LLM call inside the server, a paid API), Garmr sees none of it, unless that inner call also goes through Garmr, where it is counted as any LLM call. The docs say this plainly.
- **The ledger entry** has kind `tool_call`, the server slug, the tool name as a label (the same label rules as a model name: the caller's string, bounded and sanitised, never trusted for pricing beyond matching the operator's configured names), the outcome, the identity and chain, the hold and the settlement. **Never the arguments or the result**, as usage records never hold prompts or responses. `Mcp-Param-<name>` headers are arguments too: never logged or stored, covered by the header and body agreement check, crossing the gateway only through an explicit header allowlist (the repository's rule for headers in both directions), and shown to a guardrail callout with the body, so a callout that redacts an argument redacts its header copy as well. Metrics get `server` and `tool` labels, capped with `other` as model labels are.

### 5. The contracts milestone 17 depends on

Engineering should settle these with MCP in mind while building them, so milestone 17 adds a module and changes no contract:

- **5a, the kernel.**
  - The phases `authenticate → read → route → admit → send → observe stream → complete → record` run a second request kind: the `read` phase is per **endpoint**, and MCP is a third endpoint (beside `/v1/messages` and `/v1/chat/completions`) with its own facts (method, server, kind and name), not a provider wire format. `WireFormat` stays the closed enum of provider formats; a tool server never enters the provider registry (Engineering's objection on #43, accepted).
  - The typed request context: the **route** section must name a target that is either (provider, model) or (server, kind, name); the **usage** section must carry a measure other than tokens (a call count) and the outcome of a call; no section may require a model. The ledger's `reserve` and `settle` rows have no measure column today; adding one is milestone 17's migration, and 5a adds no unused column (migrations are append-only, and an unused column is an untested contract).
  - The **completed event** carries a request kind, so the ledger, metrics and logs consumers handle `tool_call` without a new event type.
  - The **settlement guarantee** must not assume the held amount is tokens or dollars: a held call count settles, expires and is reaped like any hold.
  - **Decision records** name the allowlist entry that allowed or refused a call.
- **5b, policies.** Counters are keyed by measure, and `tool_calls` is one more measure, with no schema change beyond a value. Rate limit keys take a server or tool as well as a model.
- **5c, callouts.** `garmr-callout/v1`'s request projection has a request kind field from the start, and a capability `read_tool_arguments` beside `read_prompt`, so milestone 10's guardrails can see a tool call's arguments without a `v2`.
- **6a, identity.**
  - Token validation takes the **expected audience per protected resource**, not one audience per gateway.
  - The actor type and the full verified `act` chain are on the request context, and the **intersection rule** above is the authorisation rule.
  - Agent principals and their owners are first-class, since tool calls are mostly agents'.
  - Per-group allowlists are one data model over a target that is either a model (by name or metadata tag) or an MCP target (server, kind, name), with one set of admin API routes, so milestone 17 adds target kinds, not a second allowlist system.

### 6. Acceptance: the fixture scenarios milestone 17 must pass

Engineering records real MCP exchanges at revision 2026-07-28 as fixtures (as milestone 8 does for the clouds) and the milestone passes each of these against them:

1. **Allowed call, counted.** A member with `search:*` calls `search:web`; the server answers `complete`. One call settles, the ledger has one `tool_call` entry with the server, tool and member, and no arguments or result text appear in the ledger, logs or metrics.
2. **Denied call, never sent.** The same member calls tool `delete` on server `files` with no allowlist entry: a JSON-RPC error with `garmr.reason` `mcp_not_allowed`, the upstream fixture receives nothing, and nothing is held.
3. **Filtered list.** `tools/list` for that member returns only the allowed tools, with `cacheScope` `private`; a second member with a different allowlist gets a different list from the same server.
4. **Header and body disagree.** On server `files`'s path, `Mcp-Name: read` with `params.name` `delete`, and separately a POST with no `MCP-Protocol-Version`: each refused with HTTP 400 and JSON-RPC `-32020` before sending.
5. **No token passthrough.** The client's bearer token never appears in the upstream request (the fixture asserts the `Authorization` it received is the server's configured credential, or absent); a token whose audience is the upstream server, or Garmr's LLM audience, is refused 401.
6. **Token in the query string** is refused.
7. **The intersection.** An agent granted every tool on `files` acting for a person granted only tool `read` on `files` can call `read` and is refused `write`; the ledger records the chain.
8. **Call budget, strict burst.** A member with a 10-call daily budget fires 50 concurrent calls: at most 10 are forwarded and the counted total never exceeds 10.
9. **Priced and unpriced.** A tool priced at $0.01 a call settles $0.01 against a dollar budget; an unpriced tool settles $0 flagged `unpriced` and still counts one call.
10. **Tool error vs protocol error.** `isError: true` counts one call; a JSON-RPC unknown-tool error counts none, flagged `upstream_error`.
11. **Input required.** An `input_required` result settles 0 flagged `input_required`; the client's follow-up call counts one.
12. **Lost answer.** The fixture cuts the connection after receiving the call: one call counts, flagged `usage_uncertain`.
13. **Settlement guarantee.** With failures injected at every await point of an MCP call (as 5a's slice 1 tests do for LLM calls), every hold settles or expires exactly once.
14. **Old revision and removed methods refused.** A 2025-11-25 request with `Mcp-Session-Id`, and a `ping`, are each refused with the static error naming 2026-07-28, and the fixture receives nothing.
15. **Uncounted methods, allowed and denied.** With a `resource` grant on `docs` and a `prompt` grant on `summarise`, `resources/read` and `prompts/get` for them are forwarded, audited with the caller, and count nothing. A member with only a `tool` grant on that server is refused both with `mcp_not_allowed`, the fixture receives nothing, and that member's `resources/list` and `prompts/list` answers are empty. A member with no grant on the server is refused `server/discover`.
16. **Ephemeral mode.** Scenarios 1, 2, 8 and 9 pass with no database, from a seed file's allowlists and budgets.
17. **Admin API.** Allowlists are created, listed and removed through `/admin/v1` routes present in `docs/admin-api.openapi.yaml`, each change writing one audit row; `GET /admin/v1/mcp/servers` lists the declared servers with their prices and trusted flag, and its body never contains a credential or base URL.
18. **Arguments in headers.** A tool that mirrors a parameter into `Mcp-Param-<name>`: the header value never appears in the ledger, logs or metrics, a header that disagrees with the body is refused 400 `-32020`, and a guardrail callout sees the value.
19. **Rate limit on uncounted requests.** A member at 5b's request-rate limit is refused `resources/read` as well as `tools/call`.
20. **Resource URI matching.** With a prefix grant on `file:///docs/`, `resources/read` of `file:///docs/a.md` is forwarded as sent; `file:///docs/../secrets`, its percent-encoded form `file:///docs/%2e%2e/secrets`, `file:///docs/..%2fsecrets`, `file:///docs/./a.md`, the doubly encoded `file:///docs/%252e%252e/secrets` and `file:///docs/a%2541.md`, and `file:///docs/a.md?p=..%2Fsecrets` (an encoded slash in the query) are each refused with `mcp_not_allowed` (or as unreadable), and the fixture receives nothing. `resources/templates/list` keeps `file:///docs/{name}` and drops `file:///secrets/{name}`.
21. **Levels combine.** The org grants `files:*`, the member's team grants only tool `read` on `files`, the member's key has no entry: the member may call `read` and is refused `write`. A member of two IdP groups granting tools `read` and `list` respectively may call both. An IdP group granting `slack:*` grants nothing where the org has no entry for `slack`.
22. **A server's own spelling.** The fixture's `resources/list` names `x://Host/a%7Eb` and the member holds an exact grant on `x://host/a~b`: `resources/read` of `x://Host/a%7Eb` and of `x://HOST/a%7eb` are both allowed, and the fixture receives each exactly as the client sent it. `x://host/a~c` is refused with `mcp_not_allowed` and the fixture receives nothing.

## Consequences

- The PRD gains an "MCP gateway (milestone 17)" requirements section that points here, and its Identity section's delegation rule changes from the outermost actor to the intersection.
- 5a, 5b, 5c and 6a's plans check section 5 when they are written or next changed; none of them builds anything for MCP.
- The position decided on 2026-11-16 stands until milestone 17 ships: Garmr is the spend-control gateway that sits beside an MCP gateway. Nothing public claims MCP support before then.
- ID-JAG's trigger "Garmr starts its MCP gateway" fires when milestone 17 starts, and its plan decides whether per-user upstream tokens come with it.
- New user-facing words (`tool_call`, `tool_calls`, `mcp_not_allowed`, server and tool labels) go into `docs/glossary.md` and the reason-code list when they are built, not before.

## Alternatives considered

- **Forward the client's token to the server.** Forbidden by the specification ("MUST NOT pass through"), and it would make Garmr unable to say who may call what.
- **Count tool calls only in dollars.** No tool has a price Garmr can know; a dollar-only rule would record every call at $0 and enforce nothing. Calls are the unit; dollars come only from an operator's price.
- **Authorise on the outermost actor, as the PRD said.** An agent granted more than the person it acts for would act beyond that person's rights. The intersection is the rule that keeps a delegation from widening access.
- **Support 2025-11-25 sessions too.** It would add per-connection state to a gateway whose kernel is per request, for a revision already superseded. Revisited when the milestone starts, on client evidence.
- **A separate MCP gateway binary.** It would duplicate identity, budgets and the ledger, and split the community's attention. MCP is a module on the same kernel, behind a Cargo feature as the PRD's Architecture section already says.
