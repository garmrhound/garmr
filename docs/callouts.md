# Callouts: `garmr-callout/v1`

> **Not called yet.** This page is the contract for milestone 5c. The schema and the fixtures are published now so callout authors and Garmr's own code are held to the same thing. Until 5c's later tasks wire the `policy` slot into requests, Garmr calls nothing: the config reads and validates `[[extensions]]` tables with every load-time refusal, and `garmr check` also reads each callout's TLS files, lists the callouts and, if they are valid, passes (exit 0) with a warning that `serve` will not start with them, while `garmr serve` refuses to start while any is configured, rather than run without the checks they ask for.

A callout lets you add a check to Garmr without forking it. You run a small HTTP service in any language. Garmr calls it once per request, before it holds any budget and before it sends anything upstream, and your service answers allow or deny. The decision is recorded in [ADR 0005](adr/0005-extensions-config.md).

- The schema: [`callouts/garmr-callout-v1.schema.json`](callouts/garmr-callout-v1.schema.json) (JSON Schema 2020-12; `$defs/request` and `$defs/answer`).
- Example requests and answers: [`tests/fixtures/callouts/`](../tests/fixtures/callouts/). A test holds every fixture, and the field table below, to the schema.

## What Garmr sends

`POST <url>` with `content-type: application/json`, one call per request, never during the response:

```json
{
  "version": "garmr-callout/v1",
  "slot": "policy",
  "request_id": "req_garmr_0123456789abcdef0123456789abcdef",
  "estimate": false,
  "kind": "model_call",
  "endpoint": "chat_completions",
  "provider": "openai",
  "model": "gpt-4.1-mini",
  "alias": null,
  "alias_targets": null,
  "cost_estimate_usd": "0.012000"
}
```

Garmr builds this body field by field from what it already knows about the request. It never forwards a header, so `Authorization`, the client's key and the provider's key never reach your service, and no setting turns that on.

Ignore fields you don't know. Garmr adds fields only in ways a `v1` service can ignore. A change that a `v1` service couldn't ignore comes as `garmr-callout/v2`, and Garmr sends `v2` only to entries that ask for it.

### Fields, by data class

Each entry declares the most it may receive with `data_classification`: `metadata` (the default), `identity` or `content`. Each class sends its own fields plus everything the classes before it send. A field also needs its capability: `identity` needs `read_identity`, and `messages` needs `read_prompt`. Garmr refuses at load a capability that needs a higher class than the entry declares, and an `identity` or `content` entry whose URL is `http://`.

<!-- request-fields:start -->
| Field | Class | What it holds |
|---|---|---|
| `version` | `metadata` | Always `garmr-callout/v1`. |
| `slot` | `metadata` | Where in the request the callout runs. `policy` in 5c. |
| `request_id` | `metadata` | Garmr's ID for the request: the `x-garmr-request-id` header the client gets, and the ledger's `request_id`. |
| `estimate` | `metadata` | `true` when the call comes from `POST /garmr/v1/estimate/*`. Nothing will be sent upstream, so a callout that counts requests can skip it. |
| `kind` | `metadata` | `model_call`. Milestone 17 adds `tool_call`. |
| `endpoint` | `metadata` | `messages` (`POST /v1/messages`) or `chat_completions` (`POST /v1/chat/completions`). |
| `provider` | `metadata` | The slug of the provider the request routes to. |
| `model` | `metadata` | The model the request routes to. For an alias, its first target. |
| `alias` | `metadata` | The `[aliases]` name the client sent, or `null`. `alias` and `alias_targets` are both `null` or both set. |
| `alias_targets` | `metadata` | For an alias, every target (`provider`, `model`) Garmr may send the request to, in order, or `null`. When one fails before its first byte, Garmr tries the next without calling you again, so your decision covers them all: deny if any target is one you'd refuse. |
| `cost_estimate_usd` | `metadata` | The admission estimate in dollars, six decimal places, as a string. For an alias, the dearest target's estimate, which is what Garmr holds, since a fallback reaches the later targets without calling you again. `null` when no price book prices the model (a forwarded unpriced model); a model priced at $0 is `"0.000000"`. |
| `identity` | `identity` | `org`, `team` and `member` slugs and the key's label. Needs `read_identity`. |
| `messages` | `content` | The message text, as `{"role", "text"}` entries: the text parts of every message, with Anthropic's top-level `system` prompt first as role `system`. Not sent: images, files, audio, tool definitions (`tools`, OpenAI's legacy `functions`, Anthropic's `mcp_servers`), `container` inputs, a structured-output or guided-decoding schema (Anthropic's `output_format` and `output_config.format`, OpenAI's `response_format` with a `json_schema`, vLLM's `structured_outputs` and `guided_*`), a message's `name`, tool results (`tool_result` blocks, and OpenAI's `"tool"` and `"function"` messages), `tool_use` blocks, thinking blocks, and tool call arguments (milestone 17's `read_tool_arguments`). The roles sent are `"system"`, `"developer"` (OpenAI's), `"user"` and `"assistant"`. A request with a role that is neither one of those nor `"tool"` or `"function"` (left out, as above) is refused before Garmr calls you, and so is a request whose body, messages or content parts spell a key Garmr reads in another case (`Content`, `TEXT`): some upstreams read keys in any case, so you would be judging different text from what the model gets. Needs `read_prompt`. |
| `messages_omitted` | `content` | Always sent with `messages`, never without it: how many parts, messages and definitions the model reads were left out of them: each image, file, tool result, tool call and thinking block; each tool, function or `mcp_servers` entry; `container`; a structured-output or guided-decoding schema (`output_format`, `output_config.format`, `response_format.json_schema`, vLLM's `structured_outputs` and `guided_*`); a message's non-empty `name`. See the warning below. Needs `read_prompt`. |
<!-- request-fields:end -->

**What `messages` can't show you.** The client decides what it marks as a tool result, an image or a tool call, and Garmr leaves those out of `messages`, but the model still reads them. A client can put text in a fake tool result, a tool's description, a remote MCP server or container, a structured-output or guided-decoding schema, or a message's `name` that your callout never sees. Each of those counts in `messages_omitted`, so if your policy must judge everything the model reads, deny when `messages_omitted` is above 0 (which refuses every request that offers tools). Some self-hosted servers also render top-level fields into the prompt (vLLM's `chat_template`, `chat_template_kwargs` and `documents`); `messages` can't show those, so while any entry has `read_prompt`, a Chat Completions request carrying one is refused with a `400` naming the field, before any entry is called.

## What your service answers

HTTP `200` with one of these two bodies, and nothing else in them:

```json
{"decision": "allow"}
```

```json
{"decision": "deny", "reason": "outside_office_hours"}
```

`reason` is your own code: lowercase letters, digits and `_`, from 1 to 64 characters. Garmr shows it to the client as `callout_reason`, so pick a code you are happy for the client to see. A plain `denied` is fine when you'd rather not explain. `invalid_reason` is Garmr's own code (see below), so don't send it yourself.

The client of a denied request gets a `403` with reason code `callout_denied`, a fixed message, and in the error's `garmr` object `callout` (your entry's `name` from the config) and `callout_reason` (your code). Your service's text never reaches the client.

## How Garmr reads an answer

An answer is **valid** only if it is HTTP `200`, at most 16 KiB, and exactly one of the two bodies above, with no key repeated. Garmr reads every answer this way, in this order:

1. **Not HTTP `200`, or more than 16 KiB, or no answer at all** (a timeout, a connection error) is a failure, whatever the body says. Garmr reads no further.
2. **A valid answer** is followed: allow lets the request go on to the next callout and then the budgets, and deny refuses it.
3. **A JSON object in which any copy of `decision` is `"deny"` is always a denial,** even when the rest of it is wrong: a missing reason, a reason that breaks the pattern, `invalid_reason`, a field the schema doesn't name, a body that stops being valid JSON after that `decision` (bad UTF-8, a lone surrogate, trailing data), or a repeated key (`{"decision": "deny", "decision": "allow"}` is a denial, not an allow). Garmr refuses the request, sends `callout_reason: "invalid_reason"` in place of your code, logs it and counts it. A malformed denial never lets a request through, whatever `on_failure` says.
4. **Anything else is a failure:** a body that isn't a JSON object, a missing or misspelt `decision`, an allow with an extra field, or an allow with a repeated key. The entry's `on_failure` decides what happens. `deny` (the default) refuses with a retryable `503`, reason `callout_unavailable`. `skip` lets the request go on, counts the skip, and flags its ledger entry `callout_skipped`.

So a typo never reads as allow. `{"decison": "deny"}` is a failure (rule 4), and `{"decision": "allow", "reason": "ok"}` is a failure too, never an allow.

The fixtures name each case: `answer-ok-*` are valid, `answer-deny-bad-reason-*` are rule 3, and `answer-fail-*` are rule 4.

## Limits

- One call per entry per request, made before anything is sent upstream. With several `policy` entries, they run in config order, and the first denial ends the request.
- `timeout_ms` is required, from 5 to 1,000. There is no default. A callout's time adds to every request's latency: a hard-cap request with a 50 ms callout can't meet a 50 ms p99 overhead.
- Garmr never sends a request body over 1 MiB. Its size is in the client's hands (the message text), so it is never a failure that `on_failure = "skip"` could wave through: the client's request is refused, `413`, reason `callout_request_too_large`, not retryable. Garmr reads at most 16 KiB of the answer.
- A callout can't change the estimate, the hold, the settlement or the record. A denial comes before the budgets, so nothing is held.
- An entry with `on_failure = "skip"` that fails lets the request on, and its ledger entry is flagged `callout_skipped`.
- On `POST /garmr/v1/estimate/*` the entries are called as for the real request, with `"estimate": true`. A denial is part of the answer: `admitted: false`, a `refusal` with reason `callout_denied`, the entry's `callout` and the callout's `callout_reason`, and no estimate, since nothing reached the budgets. A failure under `deny`, or a request body over 1 MiB, gets the same error the real request would.

## Signing and TLS

With `signing_secret_env`, every call carries:

```
garmr-signature: t=<unix seconds>,v1=<lowercase hex HMAC-SHA256 of "<t>.<body>">
```

`<body>` is the exact bytes Garmr sent, so check the signature before you parse or re-serialise anything.

The secret comes from the named environment variable, or the file its `*_FILE` variable names, and must be at least 32 bytes. Check the signature in constant time, and refuse a `t` more than 300 seconds from your clock. The templates (milestone 5c, task 6) do both.

With `tls_client_cert_file` and `tls_client_key_file`, Garmr presents a client certificate; `tls_ca_file` pins your server's CA. A callout beyond loopback with neither signing nor a client certificate is refused at load unless its entry sets `allow_unauthenticated = true`, and `garmr check` warns while it does.

Signing proves to you that Garmr sent the call; it does nothing for your answer on the way back. Only TLS protects the answer, so a `policy` callout beyond loopback must use `https://`: `allow_cleartext` is refused for it, because a forged `{"decision": "allow"}` would admit what you denied.

## Testing your service

Run `garmr callout test <url>` against your service before wiring it into a config file (pass `--secret-env VAR` when your service verifies `garmr-signature`; `VAR_FILE` is honoured too):

```bash
garmr callout test http://127.0.0.1:8080/v1/check --secret-env CALLOUT_SIGNING_SECRET
```

It sends the published `garmr-callout/v1` fixture cases (`metadata`, `identity`, `content`, `estimate`, `unpriced`, `unknown_field`), checks every answer against the answer schema (HTTP 200, at most 16 KiB, valid `allow` or `deny` with no unknown or duplicate keys), tests an `oversized_body` (> 1 MiB), and with `--secret-env` also sends `bad_signature` and `stale_signature` (600 s old) cases that your service must refuse with a 4xx status. It prints one `PASS` or `FAIL` line per case, exits `1` on any failure, never prints the secret, never follows redirects, and makes no other network calls.

## Worked examples

Two runnable templates implement an office-hours `policy` callout with constant-time `garmr-signature` verification (300 s replay window), a 1 MiB body limit, typed `garmr-callout/v1` parsing that ignores unknown fields, and pinned dependencies:

- **Python (FastAPI):** [`examples/callouts/fastapi/`](../examples/callouts/fastapi/)
- **Node.js (Hono):** [`examples/callouts/hono/`](../examples/callouts/hono/)

`scripts/callout-templates.sh` starts both templates on loopback ports with fresh signing secrets and runs `garmr callout test` against each.

## Not in `v1`

- Free text from your service to the client.
- Changing the request (redaction comes with milestone 10's `guardrail` slot), receiving the response (milestone 9's sinks), or routing (milestone 12).
- Images, files, audio or tool definitions in `messages`.
