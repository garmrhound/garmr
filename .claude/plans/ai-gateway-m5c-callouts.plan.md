# Plan: Milestone 5c, callouts: `garmr-callout/v1`

*Status: approved by Product (Priya, 2026-12-13), from Engineering's draft (Dan, 2026-12-13), with one change to decision 2 and two additions to decision 3; the open questions are answered at the end. Product owns scope and order; Engineering owns the correctness and safety rules marked **(bar)**, which Product can't drop without saying why. It assumes PR #105 (the SDK and the crate split move to milestone 18): merge it after #105.*

Sources: the PRD's Architecture section ("How operators add their own code", the Envoy `ext_proc` lessons) and milestone 5's row; ADR 0005 (draft); ADR 0009 section 5 (what 5c's projection must carry for milestone 17); Priya's directive of 2026-12-13 (d20261213-1530): the extension SDK and the four-crate split move to milestone 18 (PR #105), so 5c is callouts only, inside the one crate.

## Summary

5c lets an operator add a check to Garmr without forking it. They run a small service in any language, and Garmr calls it once per request, before any budget hold and before anything is sent upstream. The call uses one versioned HTTP/JSON format, `garmr-callout/v1`, and the answer is allow or deny. 5c ships that format as a published JSON Schema, a client that signs its calls or uses mTLS, the `[[extensions]]` config (refused today), one slot open to callouts, `garmr callout test <url>` for authors, and FastAPI and Hono templates with a worked example. Milestone 10 reuses the same format for guardrails (adding redaction), milestone 9 for sinks, and milestone 12 for custom routing strategies. Each of those opens its own slot; 5c opens only one.

## Depends on

- 5a, whole on `main`: the phases, decision records, `ReasonCode`, the cost and budget headers, the estimate route.
- Nothing in 5b. A callout check runs before budgets. Where 5b's rate limits sit in the policy order (allowlists, then rate limits, then guardrails, then budgets) is fixed by the PRD, and a callout in the `policy` slot runs last before budgets: after rate limits, and after guardrails once milestone 10 adds that slot. So the two don't touch.

## Decisions (proposed by Engineering, ruled on by Product 2026-12-13)

1. **One slot in 5c: `policy`.** It is an allow-or-deny check in the admit phase, after the request is read, routed and prepared, and before the budget gate holds anything. A denial holds, sends and charges nothing. It is the smallest slot with a real use today: an allowlist kept in another system, office hours for a team, a model ban that changes faster than config. The `guardrail` slot (with `redact_messages`) is milestone 10's, `sink` is 9's, and `router` is 12's. `[[extensions]]` with any other slot stays refused, with a static error naming the milestone that opens it.
2. **The client sees a static message and the two identifiers behind it.** A denied request gets `403`, with the new reason code `callout_denied` (also in `x-garmr-reason`) and a fixed message in the route's error shape, in both shapes. The error's `garmr` object also carries `callout`, the entry's `name` from config, and `callout_reason`, the callout's own `reason` code (matching `^[a-z0-9_]{1,64}$`; amended in task 1 for Rosa's MEDIUM on #113, see Review follow-ups: an answer whose `decision` is `"deny"` but whose code doesn't match, or that is otherwise malformed, is still a denial, with Garmr's fixed `invalid_reason` as `callout_reason`; only an answer with no readable denial is a failure). Both go to the decision record and the log as well; the metrics label carries only `name`, never the callout's code, so a callout can't grow the label set. No callout text reaches the client: the message stays static, and free text is a `v1.1` question once someone asks for it. *Product's ruling:* a member refused with only "a callout denied this" files a ticket to learn which check said no and why; the two identifiers answer that without opening free text, and both are bounded identifiers the operator controls (the name in config, the code in their own service). An operator who wants the policy unexplained returns a generic code such as `denied`. A failure under `on_failure = "deny"` is `503`, `callout_unavailable`, `x-should-retry: true`.
3. **Data classification per callout** (the PRD's "a data classification per callout"). Each entry declares the most it may receive: `metadata` (request ID, kind, endpoint, provider, model, estimate), `identity` (plus org, team, member and key slugs), or `content` (plus message text). Each capability needs a minimum class: `read_identity` needs `identity`, `read_prompt` and `read_tool_arguments` need `content`. A capability above the declared class is refused at load **(bar)**. So is `content` or `identity` to an `http://` URL, even one with `allow_cleartext`, which may carry only `metadata` **(bar)**. `garmr check` and the banner print each callout's class. *Product's additions:* `data_classification` is optional and defaults to `metadata`, so the smallest callout needs no extra line and sends the least; a capability above the class is refused with a static error naming the class it needs (`read_prompt needs data_classification = "content"`), so the fix is in the message. `docs/callouts.md` has a table of what each class sends, field by field, generated from or tested against the schema so the two can't drift.
4. **The estimate route runs the callout.** `POST /garmr/v1/estimate/*` already answers with what the real request would do. A callout denial is part of that answer (`admitted: false`, reason `callout_denied`), so the estimate calls the callout too, with `"estimate": true` in the projection so a callout that counts can tell. It is counted in `garmr_callout_calls_total{name, slot, outcome}` with `estimate` as a label value.
5. **Timeouts.** `timeout_ms` is required, from 5 to 1,000, and the PRD's latency targets bound it: a hard-cap request with a 50 ms callout can't meet a 50 ms p99 overhead, and the docs say so plainly. There is no default, so the operator decides **(bar)**.

## Rules (from the PRD and ADR 0005; the plan doesn't relax any)

- **(bar)** Garmr never sends a key. The projection is built field by field from what the request's facts and identity already hold, filtered by the granted capabilities. No header passes through, `Authorization` included, and there is no "send everything" switch.
- **(bar)** One call per slot per request, before the upstream call, never inside the response stream. With several `policy` entries, they run in config order, and the first denial ends the request.
- **(bar)** Money is the kernel's: a callout can't change the estimate, the hold, the settlement or the record. A denial in the admit phase happens before the gate, so there is nothing to release.
- **(bar)** Hard size caps in both directions: the projection is at most 1 MiB, and is never sent bigger (see the next rules for what the client gets). The answer is at most 16 KiB, read with a bound, and anything bigger or not exactly the schema is invalid. `deny_unknown_fields` applies to the answer, so a typo never reads as allow.
- **(bar)** A client-sized projection over 1 MiB refuses the client's request (`413`, `callout_request_too_large`, not retryable) under either `on_failure`; it is never a failure that `skip` admits. A role outside `system`, `developer`, `user`, `assistant`, `tool` is refused before the call when `read_prompt` is granted.
- **(bar)** For an alias, the projection names every target (`alias_targets`), and a fallback never calls the callout again, so the decision covers every target.
- **(bar)** A `policy` entry beyond loopback must be `https://` (`allow_cleartext` refused): signing authenticates the call, not the answer.
- **(bar)** An invalid answer whose `decision` is `"deny"` (in any copy of a repeated key) is a denial (`callout_reason` `invalid_reason`, logged and counted), never a failure, so no malformed denial admits under `skip`. Every other invalid answer is a failure. `invalid_reason` is reserved: a callout that sends it is itself malformed.
- **(bar)** `on_failure` defaults to `deny` in `policy`. Every `skip` is counted and flags the ledger entry `callout_skipped`.
- **(bar)** Signed or mutually authenticated calls. With `signing_secret_env`, each call carries `garmr-signature: t=<unix seconds>,v1=<hex HMAC-SHA256 of "<t>.<body>">`, using a secret read from the environment or its `*_FILE` (32+ bytes, a `Secret`, never logged). The templates refuse a timestamp more than 300 s away, and compare in constant time. With `tls_client_cert_file` and `tls_client_key_file`, reqwest presents a client certificate over rustls; `tls_ca_file` pins the server's CA. A callout beyond loopback with neither is refused at load unless the entry sets `allow_unauthenticated = true`, and `garmr check` warns while it does.
- **(bar)** The URL follows a provider's `base_url` rules: no userinfo, `http://` beyond loopback only with `allow_cleartext`, no redirects, no proxy, and errors never echo it.
- Stateless, pooled, unary calls: one `reqwest::Client` per entry, built at load.
- Every call writes a decision record (phase `admit`, outcome `allowed`, `refused` or `skipped`, the entry's `name`, the callout's `reason` code, the status) and counts in metrics: calls by outcome, a latency histogram per entry, and skips.

## `garmr-callout/v1`, in short

The JSON Schema in `docs/callouts/garmr-callout-v1.schema.json` is the contract, and a test holds the client and the fixtures to it. Request, `POST <url>`, `content-type: application/json`:

```json
{
  "version": "garmr-callout/v1",
  "slot": "policy",
  "request_id": "req_garmr_…",
  "estimate": false,
  "kind": "model_call",
  "endpoint": "chat_completions",
  "provider": "openai",
  "model": "gpt-…",
  "alias": null,
  "cost_estimate_usd": "0.012000",
  "identity": {"org": "acme", "team": "search", "member": "ana", "key": "ana-laptop"},
  "messages": [{"role": "user", "text": "…"}]
}
```

`identity` appears only with `read_identity`, and `messages` only with `read_prompt`, as text parts alone (no images, no audio IDs). `kind` is `model_call` today, and milestone 17 adds `tool_call` with `read_tool_arguments` (ADR 0009 section 5). A `v1` service ignores fields it doesn't know, and Garmr adds fields only in ways a `v1` service can ignore.

Answer: `{"decision": "allow"}`, or `{"decision": "deny", "reason": "outside_office_hours"}`, with HTTP 200. A body whose `decision` is `"deny"` is a denial even if malformed (with `invalid_reason`); any other status, body or field is a failure.

## Tasks

Each task is its own pull request, in this order. Rough sizes are for one engineer.

1. **The contract (docs, ½ day).** ADR 0005 accepted, with the amendments above (one slot in 5c, the classes, the signing header, the timeout bounds, the static denial). `docs/callouts.md` (for authors), the JSON Schema, and request and answer fixtures under `tests/fixtures/callouts/`. A test validates every fixture against the schema: the `jsonschema` crate as a dev-dependency, checked against `deny.toml` first.
2. **`[[extensions]]` config (1 day).** `config/extensions.rs`: the fields (`name`: required, a lowercase letter then lowercase letters, digits, `-` or `_`, 1 to 64 characters, unique among the entries, the rule in ADR 0005's amendment 2; `slot`, `url`, `timeout_ms`, `on_failure`, `capabilities`, `data_classification`, the signing and TLS fields, `allow_cleartext`, `allow_unauthenticated`) and every load-time refusal above. Error text never echoes a URL or secret. `EXTENSIONS_PLANNED` becomes the refusal for slots 5c doesn't open. `garmr check` lists the callouts, and the banner gets a `callouts` line. Nothing calls them yet.
3. **The callout client (1½ days).** `callout/`: the projection built from `RequestFacts` or `ChatFacts` and `Identity`, filtered by capability; signing; mTLS; the size caps; the bounded read and the strict answer parse; metrics. wiremock tests for each rule, plus a scripted TCP server for the slow and oversized cases. Not wired into requests.
4. **The `policy` slot (1½ days, security review).** It is wired into `Kernel::run` and `Kernel::estimate` after prepare and before the gate, for both routes and both store modes. It brings the reason codes `callout_denied` and `callout_unavailable`, the ledger flag `callout_skipped`, decision records and both error shapes. Tests: a denial holds nothing and sends nothing; its body carries `callout` and `callout_reason` in the `garmr` object in both shapes, and an answer that says deny but is malformed (its reason code breaks the pattern, a field is unknown, a key is repeated) is a denial with `invalid_reason`, never a failure, under `skip` too; `skip` admits and flags; `deny` on a timeout is a retryable 503; with several entries the first denial wins; nothing in `Authorization` or the provider key reaches the callout (asserted on the captured body and headers). Bench: a sixteen-pair run against the 2026-12-08 bar with no callout configured (it must stay level), and one run with a loopback callout, reported as its cost, not judged against the bar.
5. **`garmr callout test <url>` (1 day).** It sends the fixture cases (allow, deny, an unknown field it must ignore, a signature it must refuse when it is wrong, an oversized body), checks each answer against the schema, and prints a pass or fail line per case. It exits 1 on any failure and makes no other network call. With `--secret-env`, it signs.
6. **Templates and the worked example (1 day).** `examples/callouts/fastapi/` and `examples/callouts/hono/`: signature checking, the schema's types, and an office-hours policy as the worked example, each with a README. A CI job (Python and Node, pinned) starts each template and runs `garmr callout test` against it. The README's "Not there yet", `docs/limitations.md`, the glossary (`callout`, `extension`) and `docs/operations.md` (latency, failure, metrics) change with it.

About 6½ engineer-days in six pull requests: one at a time in stream A's slot, with 1 and 3 able to overlap because they share no files.

## Acceptance

- Every rule marked **(bar)** has a test that fails without it.
- With no `[[extensions]]`, nothing changes: same responses, same records, and the bench within the bar.
- The two templates pass `garmr callout test` in CI.
- A callout never receives a key or a header (the captured-request test in task 4).
- A newcomer can write a first callout from `docs/callouts.md` and a template alone: each load-time refusal names the field and the fix, and Rosa's newcomer walk covers it once task 6 lands.
- The vocabulary and deployment-doc scans pass, and the open list (ADR 0008) is unchanged: callouts are open and documented, with nothing held back.
- ADR 0008's two requirements, checked here as the PRD's milestone 5 row asks: 5c adds no admin action or read (callouts are config, like providers), so it needs no admin API route; and it touches no admin sign-in, so sign-in stays pluggable as before. If a later task finds callouts need to be listed at runtime, that becomes an admin API read in `docs/admin-api.openapi.yaml`, never something only inside the binary.

## Open questions for Product (answered 2026-12-13, Priya)

- **Is one slot (`policy`) enough for 5c, or should `sink` come too?** One slot. A sink is a different promise (drop and count, a bounded queue, a loss rule for a consumer that waits) and that design is milestone 9's; shipping it here would freeze it half-designed inside `v1`. `policy` alone covers the uses operators ask for first (an allowlist kept elsewhere, a ban that changes faster than config) and proves the contract, the client, signing and the templates that 9, 10 and 12 reuse.
- **Is a static denial message right for `v1`?** The message, yes; the identifiers, no. See decision 2: the client also gets the entry's `name` and the callout's `reason` code, never free text.
- **Are the three classes right, and are they the PRD's "data classification"?** Yes to both. The PRD asks for a data classification per callout without defining it; a declared ceiling (`metadata`, `identity`, `content`) that the capabilities must fit under and that the transport rule binds to is what it means, and it is what a security reviewer asks first ("what can this endpoint receive?"). Three classes, not more: milestone 17's `read_tool_arguments` fits under `content`, and a finer split waits for a user who needs one. Defaults and error text as decision 3 now says.

## Progress

- **Task 1, the contract** (branch `m05c-task-01-callout-contract`, 2026-12-13, Dan): ADR 0005 accepted with ten amendments (one slot, `name`, the static denial, the malformed-denial rule, the classes, signing and mTLS, timeouts, size caps, the estimate, the 5c capabilities); `docs/callouts.md` for authors; `docs/callouts/garmr-callout-v1.schema.json` (2020-12, `$defs/request` open to new fields, `$defs/answer` closed, each request field's class as `x-garmr-class`); 33 fixtures in `tests/fixtures/callouts/`, named by case (`request-*`, `request-invalid-*`, `answer-ok-*`, `answer-deny-bad-reason-*`, `answer-fail-*`, and two `duplicate` ones read as text); `tests/it/callout_contract.rs` (`jsonschema` 0.66 as a dev-dependency, default features off, so no HTTP or file resolver): every fixture is valid or refused as its name says, a malformed denial still says deny and a failure doesn't, every request field has one class, and `docs/callouts.md`'s field table equals the schema both ways. Tasks 3 and 4 read the same fixtures: the client must read `answer-deny-bad-reason-*` as denials and `answer-fail-*` as failures.
- **Task 3, part 1, the projection** (branch `m05c-task-03-callout-client`, from task 1's, 2026-12-13, Dan): `src/callout/projection.rs`, `Projection::policy` built from a `RequestView`, `Identity` and `MessageText` (closed `Role`) under `Grants`; `to_bytes` stops serialising at the 1 MiB cap (`ProjectionTooLarge`). Eight unit tests: each grant combination equals its fixture and validates against the schema, `null` for unpriced, six decimal places never negative, exactly at the cap sent and one byte over refused, ungranted messages never sent however large. Left for later parts: reading `messages` out of each format's body (Anthropic's `system`, text parts only, refusing other roles), signing, mTLS, the bounded read and the answer parse with rules 1 to 4, metrics, and the wiremock and scripted-server tests. No pull request until task 1 (#119) merges.

## Review follow-ups

- **MEDIUM, Rosa on #113 (settled in task 1):** under `on_failure = "skip"`, a deny answer whose reason broke the pattern (or that carried one unknown field) was a failure, so it was skipped, which admitted it. That contradicted the plan's own "a typo never reads as allow". Settled the safe way, as Rosa suggested: an answer whose `decision` is `"deny"` stays a denial, with `callout_reason` replaced by the fixed `invalid_reason` (reserved: the schema refuses it from a callout), and is logged and counted. Only an answer with no readable denial is a failure. This amends decision 2's clause ("an answer whose code doesn't match is a failure, not a denial"), which is Product's text, so it is put to Priya as a decision and can be reversed in two lines of the plan and the guide. It is a **(bar)** rule now: task 3's tests read the `answer-deny-bad-reason-*` fixtures as denials.
- **LOW, Rosa on #113 (done in task 1):** where `policy` sits beside `guardrail`: after it (Depends on, and ADR 0005's amendment 1).
- **LOW, Rosa on #113 (done in task 1):** the callout `name` rule, written under task 2 and in ADR 0005's amendment 2.
- **Task 1's independent review (#119), done in task 1:** HIGH, an oversized projection was a failure, so a client sending over 1 MiB of text could make a `skip` entry admit: now a `413` `callout_request_too_large` under either `on_failure`, and roles are a closed set. HIGH, an alias's fallback reached targets the callout never saw: `alias_targets` lists them all and the decision covers them. MEDIUMs: task 4's test line still said a malformed reason is a failure (fixed); repeated keys and the order of status, size and body (rule 1 to 4 in the guide, two `duplicate` fixtures); signing doesn't protect the answer, so `policy` beyond loopback needs `https://`, and the hex is lowercase over the exact bytes; ten invalid request fixtures, one per rule, and tests tying the schema to `RequestId::generate` and `provider::is_valid`. LOWs: the metadata list points at the guide's table; `messages` says what is left out (tool blocks, thinking, tool arguments) and that Anthropic's `system` comes first; `null` vs `"0.000000"`; nested fields checked against the schema.
