# ADR 0005: Operators add their own code as `[[extensions]]` entries, each granted explicit capabilities

- **Status:** Proposed (draft). Accepted, or replaced, when milestone 5 builds the request kernel.
- **Date:** 2026-11-15
- **Milestone:** 4b (the config shape, as a draft), 5 (the kernel, the slots and the callout format)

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
| **Linked extension** | A slot implemented in Rust through the `garmr-extension` SDK crate, in the operator's own build of Garmr. | Unstable until 1.0, and said openly. Planned for milestone 18, after milestone 17 (moved there 2026-12-13); until then callouts are the only supported way to add code. |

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

**Until milestone 5,** the config loader refuses any `[[extensions]]` table with a static error that points here. Nothing reads the entries yet (YAGNI), and a silently ignored guardrail would be worse than a refusal.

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
