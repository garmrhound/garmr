# ADR 0005: Operators add their own code as `[[extensions]]` entries, each granted explicit capabilities

- **Status:** Accepted (2026-12-13), with the amendments in "Amendments on acceptance" below, which take precedence over the draft where they differ.
- **Date:** 2026-11-15 (draft); 2026-12-13 (accepted)
- **Milestone:** 4b (the config shape, as a draft), 5c (callouts: the format, one slot, the client); the plan is `.claude/plans/ai-gateway-m5c-callouts.plan.md`

## Context

Milestone 5 turns Garmr's core into a small request kernel. Budgets, pricing, providers and identity become modules that plug into named slots (see the PRD's Architecture section). Operators will want to add their own checks and sinks to those slots: a guardrail, an allowlist kept in another system, a copy of each request's record sent to their data warehouse.

Milestone 4b freezes the user-facing vocabulary before the first public release. The config shape for extensions is part of that vocabulary, so it is drafted now, before anything reads it. Writing it down early lets the reason codes, the ledger flags and the docs of 4b use the same names that milestone 5 will.

Two lessons shape the draft. Both come from Envoy's `ext_proc`, checked against its docs and issues on 2026-11-15 (the PRD's Evidence section):

- A round trip per phase, and lock-step calls per stream chunk, add latency and create failures that can't be undone once the response has started.
- Sending every header by default, `Authorization` included, leaks credentials to code that never needed them.

## Decision

**Two ways to add code, with different promises.**

| Kind | What the operator runs | Promise |
|---|---|---|
| **Callout** | A small service in any language. Garmr sends it one HTTP/JSON request, in the `garmr-callout/v1` format, and gets one answer back. | Stable. Upgrades never break a `v1` service. A new format comes as `v2`, alongside it. |
| **Linked extension** | A slot implemented in Rust through the `garmr-extension` SDK crate, in the operator's own build of Garmr. | **Dropped** (the board, 2026-12-14): see the amendment below. |

WebAssembly is not planned.

**The config shape.** Each extension is one `[[extensions]]` entry in the gateway config. Entries run in config order within their slot.

```toml
[[extensions]]
slot = "guardrail"
url = "https://guardrail.internal:8443/v1/check"
timeout_ms = 50
on_failure = "deny"
capabilities = ["read_prompt", "redact_messages"]

[[extensions]]
slot = "sink"
url = "https://warehouse-feed.internal/v1/records"
timeout_ms = 200
on_failure = "skip"
capabilities = ["read_identity"]
```

| Field | Meaning | Rules (draft) |
|---|---|---|
| `slot` | Where in the request the extension runs. | Required. One of the slots milestone 5 opens to extensions. The kernel's slots today are the wire format, the caller check, policy (`admit` before sending, `settle` after), sinks and exporters, and the router. Which of them take extensions, and their exact names, are decided in milestone 5. |
| `url` | The callout's endpoint. | Required for a callout, absent for a linked extension. The same rules as a provider's `base_url`: no userinfo, and `http://` beyond loopback needs an explicit opt-in. Errors never echo it. |
| `timeout_ms` | How long Garmr waits for the answer. | Required, and bounded. The default and the cap are set in milestone 5 against the PRD's latency targets. A callout's latency is shown in metrics. |
| `on_failure` | What happens on a timeout, an error or an answer Garmr can't read. | `deny`: the request is refused with a static error and a reason code. `skip`: the request goes on, the skip is counted in metrics and flagged `callout_skipped` in the ledger. The default is `deny` for security slots (caller check, policy, guardrail) and `skip` for sinks. |
| `capabilities` | What the extension may see or change. | A list the operator grants. The kernel sends only what is granted. An empty list sends the request's ID and the slot's own inputs, nothing else. |

**Capabilities.** Each extension declares what it needs, and the operator grants it in config. Draft names, from the PRD's examples:

| Capability | Grants |
|---|---|
| `read_prompt` | The request's message text. |
| `read_identity` | The caller's org, team and member. |
| `redact_messages` | Replacing spans of message text in the request. Only guardrails may hold it. |

**Rules that no entry changes:**

- **No keys, ever.** An extension never receives provider keys or gateway keys. A callout gets an explicit, allowlisted projection of the request, never raw headers or `Authorization`.
- **Money is the kernel's.** An extension can't skip or change the hold, settle or record steps.
- **One call per slot per request.** A callout is made before the upstream call and never inside the response stream. There are no per-phase or per-chunk round trips, so no failure that can't be undone.
- **A narrow, typed answer.** Allow or deny, plus a few permitted edits. Garmr re-parses and re-estimates any edit, and sets `Content-Length` itself.
- **Hard size caps** in both directions, with a clear static error.
- **Stateless, pooled, unary calls,** so ordinary HTTP load balancing works.
- **Capabilities bind callouts, not linked code.** A callout runs in its own process, so the kernel can enforce what it sees. A linked extension runs inside Garmr's process, so its capabilities are not a security boundary. Security-sensitive extensions should be callouts.

**Vocabulary.** "Extension" is the user-facing term (the PRD's glossary). "Slot", "module", "plan", "phase" and "capability" are internal terms, with one exception: an extension's author must name a slot and capabilities, so the two field names appear in `[[extensions]]` entries and in the callout docs, and nowhere else in user-facing text.

**Until milestone 5c's config task,** the config loader refuses any `[[extensions]]` table with a static error that points here. Nothing reads the entries yet (YAGNI), and a silently ignored guardrail would be worse than a refusal.

> **Amended 2026-12-14 (the board, 2026-12-14, decision `board-20261214-drop-rust-sdk`):** the linked extension kind is dropped, with milestone 18 and the four-crate split it needed. Callouts (`garmr-callout/v1`) are Garmr's one extension mechanism. Where this record still mentions a linked extension (the `url` row, the capabilities rule), read it as history: every entry is a callout, so the capability checks always bind.

## Amendments on acceptance (2026-12-13, milestone 5c)

Milestone 5c builds callouts only. Linked extensions moved to milestone 18. These amendments settle the details the draft left open. `docs/callouts.md` is the author's guide, and `docs/callouts/garmr-callout-v1.schema.json` is the contract; a test holds the fixtures in `tests/fixtures/callouts/` and the guide's field table to it.

1. **One slot in 5c: `policy`.** An allow-or-deny check in the admit phase, after the request is read, routed and prepared, and before the budget gate holds anything. `guardrail` (with `redact_messages`) is milestone 10's, `sink` is 9's, and `router` is 12's. An entry naming any other slot is refused with a static error naming the milestone that opens it. In the PRD's policy order (allowlists, rate limits, guardrails, budgets), `policy` callouts run last before budgets, after guardrails once milestone 10 adds them.
2. **Each entry has a `name`,** required: a lowercase letter, then lowercase letters, digits, `-` or `_`, 1 to 64 characters in all, unique among the entries. It is shown in decision records, logs, the metrics' `name` label and the denied client's error, so it is an identifier the operator controls, never text from the callout.
3. **A static denial with two identifiers.** A denial is a `403`, reason code `callout_denied`, with a fixed message in the route's error shape. The error's `garmr` object carries `callout` (the entry's `name`) and `callout_reason` (the callout's own code, `^[a-z0-9_]{1,64}$`). No text from the callout reaches the client. A failure under `on_failure = "deny"` is a retryable `503`, `callout_unavailable`.
4. **A malformed denial is still a denial.** An answer whose `decision` is `"deny"` refuses the request even if the rest of it is invalid (a missing or malformed reason, or an unknown field). Its `callout_reason` is then Garmr's fixed `invalid_reason`, which a callout may not send itself. A repeated key makes an answer invalid, and it is a denial if any copy of `decision` is `"deny"`. Only an HTTP 200 body within the size cap is read this way: another status, a bigger body or no answer is a failure. Only an answer with no readable denial is a failure, which `on_failure` decides. So no malformed answer admits a request that said deny, even under `skip`.
5. **Data classification per entry:** `data_classification` is `metadata` (the default), `identity` or `content`, the most the entry may receive. `read_identity` needs `identity`. `read_prompt` and milestone 17's `read_tool_arguments` need `content`. A capability above the declared class is refused at load with an error naming the class it needs. An `identity` or `content` entry may not use an `http://` URL, even with `allow_cleartext`, and nor may a `policy` entry beyond loopback, whatever its class: signing authenticates the call, not the answer, so only TLS stops a forged allow.
6. **Signed or mutually authenticated calls.** With `signing_secret_env`, each call carries `garmr-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "<t>.<body>">`, in lowercase hex over the exact bytes sent, using a secret of 32 or more bytes from the environment or its `*_FILE`. With `tls_client_cert_file` and `tls_client_key_file`, Garmr presents a client certificate; `tls_ca_file` pins the server's CA. A callout beyond loopback with neither is refused unless the entry sets `allow_unauthenticated = true`, and `garmr check` warns while it does.
7. **Timeouts:** `timeout_ms` is required, from 5 to 1,000, with no default.
8. **Size caps:** the request body is at most 1 MiB. A bigger one is not sent, and because its size is the client's doing, the client's request is refused (`413`, `callout_request_too_large`) under either `on_failure`: a client must not be able to choose `skip`. The answer is read up to 16 KiB; anything bigger is a failure.
8a. **Aliases:** the request names every target Garmr may try (`alias_targets`). A fallback to a later target does not call the callout again, so the one decision covers them all.
9. **The estimate route runs the callout,** with `"estimate": true` in the request, because a denial is part of what the real request would do.
10. **Capabilities in 5c:** `read_identity` and `read_prompt`. With none, the entry gets the `metadata` fields only (the table in `docs/callouts.md` lists them), so the draft's "an empty list sends the request's ID and the slot's own inputs" stands. `redact_messages` arrives with the `guardrail` slot.

The draft's config example shows `guardrail` and `sink` entries, which 5c refuses. A 5c entry looks like this:

```toml
[[extensions]]
name = "office-hours"
slot = "policy"
url = "https://policy.internal:8443/v1/check"
timeout_ms = 50
on_failure = "deny"
data_classification = "identity"
capabilities = ["read_identity"]
signing_secret_env = "OFFICE_HOURS_SIGNING_SECRET"
```

## Consequences

- Operators can see where extensions will go before the first public release, and the 4b vocabulary already fits them.
- A config written from this draft fails loudly today, rather than starting without the checks it asks for.
- Milestone 5 owns the open details: the slots open to extensions, the capability list, the timeout bounds, the callout's JSON schema and size caps. Changing any field named here means a new record, or an amendment before this one is accepted.
- Callouts add a network hop to every request that has one. Their latency counts against the PRD's targets, and the benchmark from milestone 4b measures it from milestone 5.

## Alternatives considered

| Option | Why not |
|---|---|
| An `ext_proc`-style stream of calls, one per phase or per chunk | Latency on every phase, lock-step streaming, failures after the response has started that can't be undone (the Envoy evidence) |
| Send the whole request, headers included, and let the extension pick | Leaks `Authorization` and keys to code that never needed them |
| A single global fail-open switch | Too coarse: a sink may drop a record, a guardrail must not be skipped |
| WebAssembly modules in the process | A large runtime for little gain over a callout, and still not a boundary we want to promise |
| Accept and ignore `[[extensions]]` until milestone 5 | A guardrail the operator thinks is running, and isn't |
