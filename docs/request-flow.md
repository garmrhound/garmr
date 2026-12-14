# Request flow

Sequence diagrams for `POST /v1/messages`, and for `POST /v1/chat/completions` (section 8), which shares its core. The participants are the same in every diagram:

| Participant | Code |
|---|---|
| Client | A developer's SDK or curl |
| RequestId | `request_id::assign_request_id` middleware |
| Auth | `auth::require_identity` middleware, using the `KeyStore` |
| Handler | `proxy::messages` (or `proxy::chat_completions`, section 8); both run the kernel's fixed phases (`proxy::kernel`: pin, read, route, prepare, admit, rewrite, send) and its shared core, `proxy::Exchange` |
| Recorder | `record::UsageRecorder`, the per-request guard |
| Gate | `budget::BudgetGate`, which admits or refuses each request before it is sent (`store::PgBudgetGate`: limits and policies from the in-memory snapshot, spend counters from Postgres) |
| Anthropic | The upstream API in sections 1 to 7, reached over HTTPS with the operator key. Section 8 shows a `openai_chat` provider instead (OpenAI, vLLM or Ollama), with that provider's key if it has one |
| Body | `metering::MeteredBody`, the response body wrapper |
| Sink | `UsageSink`: the gateway's is the completed event's outbox (`record::outbox::Outbox`), which hands each finished request, as one `Completed` event with its kind, to metrics, the usage log line and `store::LedgerSink` in that order; the ledger queues the settlement (the real cost, written to the ledger and counters by a background writer) |
| MyBudget | `my_budget::my_budget`, `GET /garmr/v1/budget`: what the caller has left (section 7) |

## 1. Non-streaming success

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant R as RequestId
    participant A as Auth
    participant H as Handler
    participant Rec as Recorder
    participant AN as Anthropic
    participant B as Body
    participant S as Sink

    C->>R: POST /v1/messages<br/>x-api-key: sk-garmr-…
    R->>R: generate req_garmr_…<br/>open tracing span
    R->>A: request
    A->>A: presented_key(): one header, sk-garmr- prefix, ≤ 256 bytes
    A->>A: KeyStore.resolve: SHA-256 of key → in-memory<br/>snapshot lookup, expiry checked (no database read)
    A->>A: mark credential headers sensitive<br/>put Identity in request extensions
    A->>H: request + identity + request ID
    Note over A,H: axum reads the body (≤ 32 MiB) before the handler runs
    H->>Rec: start(sink, request_id, identity)
    H->>H: RequestFacts::parse(body): model label,<br/>max_tokens, server-tool max_uses
    H->>Rec: with_model(label)
    H->>H: admit (own task, owns the Recorder): estimate<br/>(bytes ÷ 3, or the whole window for files, URLs,<br/>MCP and server tools, × tool rounds, max_tokens)<br/>priced at the dearest rates
    Note over H: strict: hold the estimate against every budget<br/>loose: check no budget is used up, hold nothing
    H->>Rec: with_admission(ticket).sent_upstream()
    H->>AN: POST {base_url}/v1/messages<br/>allowlisted headers + operator x-api-key
    AN-->>H: 200 application/json + request-id
    H->>Rec: with_upstream_request_id(request-id)
    H->>H: Meter::for_response → Json meter
    H->>B: wrap upstream body, move Recorder into it
    loop each chunk, before any response exists (up to 8 MiB)
        AN-->>B: bytes
        B->>B: keep the chunk (not parsed yet)
    end
    AN-->>B: end of body
    B->>B: Meter::finish_read: parse usage from the joined buffer, once
    B->>Rec: finish_body(report)
    Rec->>Rec: budget_spend(record), the settled cost
    Rec->>S: record(UsageRecord) — exactly once
    H-->>R: response (status 200, allowlisted upstream headers,<br/>x-garmr-cost-usd settled, x-garmr-budget-* from the view)<br/>the whole body, once, with content-length
    R-->>C: + x-garmr-request-id
```

A JSON answer is read whole before its headers leave, so `x-garmr-cost-usd` is what settlement counts (basis `settled`). A client waits for the whole body anyway. A body past 8 MiB, or one that fails while it is read, is sent on as it arrives, with the admission estimate (basis `estimate`). Streams are never read first: see section 2.

## 2. Streaming success

The flow matches the non-streaming case up to the upstream response. The difference is the meter: an SSE parser reads usage from events as they pass through, without buffering the body.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant H as Handler
    participant AN as Anthropic
    participant B as Body
    participant P as SSE parser
    participant Rec as Recorder
    participant S as Sink

    Note over C,H: auth, request ID and recorder start as in diagram 1
    H->>AN: POST /v1/messages ("stream": true)
    AN-->>H: 200 text/event-stream
    H->>B: Meter::Sse, recorder moved in
    H-->>C: 200 headers, x-garmr-cost-usd = the estimate<br/>(basis estimate), body starts streaming
    AN-->>B: event: message_start (input + cache tokens)
    B->>P: feed(chunk)
    B-->>C: message_start
    loop content
        AN-->>B: event: content_block_delta
        B->>P: feed(chunk) — skipped cheaply by event name
        B-->>C: delta
    end
    AN-->>B: event: message_delta (cumulative output tokens)
    B->>P: feed(chunk)
    B-->>C: message_delta
    AN-->>B: event: message_stop
    B-->>C: message_stop
    AN-->>B: end of body
    B->>P: finish() → usage, outcome = completed
    B->>Rec: finish_body(report, body_end = complete)
    Rec->>S: record(UsageRecord, stream = true)
```

The client gets every byte as soon as it arrives. Metering only reads a copy.

## 3. Rejected gateway key

There is no usage record, because no identity is known to charge. The only trace is a throttled warning.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant R as RequestId
    participant A as Auth
    participant L as Logs

    C->>R: POST /v1/messages<br/>x-api-key: sk-garmr-wrong
    R->>A: request
    alt header missing
        A-->>R: 401 authentication_error
    else malformed, wrong prefix or too long
        A-->>R: 401 authentication_error
    else header repeated, or two headers disagree
        A-->>R: 400 invalid_request_error
    else KeyStore says unknown, revoked, expired,<br/>or its membership/team/member/org is gone
        A-->>R: 401 authentication_error
    else KeyStore unavailable (not the ControlCache, which always answers)
        A-->>R: 503 api_error
    end
    A->>L: warn "rejected unauthenticated request"<br/>peer IP, reason (at most 1 per second,<br/>with a count of suppressed lines)
    R-->>C: error + x-garmr-request-id
    Note over A: the handler never runs and nothing reaches Anthropic
```

## 4. Failures before a response body exists

The handler owns the recorder. Every early exit calls `recorder.fail(...)`, which writes the record and builds the error response in one step. A client that disconnects while still uploading its body never reaches the handler, so it gets no record; nothing was sent upstream either.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant H as Handler
    participant Rec as Recorder
    participant AN as Anthropic
    participant S as Sink

    Note over C,H: authenticated, recorder started
    alt body over 32 MiB or unreadable
        H->>Rec: fail(413 or 400, upstream none, uncertain = false)
        Rec->>S: record (nothing was sent)
        H-->>C: 413 request_too_large
    else body not one JSON object, max_tokens missing or not positive,<br/>a field repeated or spelled in another case,<br/>or a tool max_uses over 1000
        H->>Rec: fail(400, upstream none, uncertain = false)
        Rec->>S: record (no ticket, the gate is never asked)
        H-->>C: 400 invalid_request_error
    else a budget refuses (strict: the estimate doesn't fit, loose: already used up)
        H->>Rec: fail(403, upstream none, uncertain = false)
        Rec->>S: record (no ticket, nothing held)
        H-->>C: 403 permission_error, x-should-retry: false,<br/>x-garmr-budget-exhausted: member/daily (not for the org)
    else model not priced and the policy is block
        H-->>C: 403 permission_error, x-should-retry: false, record without a ticket
    else the estimate's cost can't be computed
        H-->>C: 500 api_error, x-should-retry: false, record without a ticket
    else budget store down and the policy is block
        H-->>C: 503 api_error, x-should-retry: true, retry-after: 1, record without a ticket
    else budget store down and the policy is allow, but the outage buffer is full
        H-->>C: 503 api_error, x-should-retry: true, retry-after: 1, record without a ticket
    else cannot connect to Anthropic
        H->>AN: connect
        AN--xH: connection refused / DNS failure
        H->>Rec: fail(502, upstream none, uncertain = false)
        Rec->>S: record (request never delivered)
        H-->>C: 502 api_error
    else connect takes longer than connect_timeout
        H->>AN: connect
        Note over H,AN: no connection within connect_timeout_secs
        H->>Rec: fail(504, upstream none, uncertain = false)
        Rec->>S: record (request never delivered)
        H-->>C: 504 api_error
    else connection lost after sending
        H->>AN: request delivered
        AN--xH: connection closed, no status
        H->>Rec: fail(502, upstream none, uncertain = true)
        Rec->>S: record (Anthropic may be generating)
        H-->>C: 502 api_error
    else connected, but no response within read_timeout
        H->>AN: request delivered
        Note over H,AN: silence for read_timeout_secs
        H->>Rec: fail(504, upstream none, uncertain = true)
        Rec->>S: record
        H-->>C: 504 api_error
    else Anthropic rejects the operator key (401/403) or redirects (3xx)
        H->>AN: request
        AN-->>H: 401 / 403 / 3xx
        H->>Rec: fail(502, upstream 401/403/3xx, uncertain = false)
        Rec->>S: record (both statuses kept)
        H-->>C: 502 api_error (client keeps trusting its own key)
    end
```

Any other upstream status (400, 404, 429, 500, 529…) is passed through unchanged as a normal response body, as in diagram 1, together with the allowlisted headers (`retry-after`, `x-should-retry`, the rate-limit headers). The record keeps the status and notes that there is no usage.

Once a request is admitted, every response from this point on, including the 502 and 504 above, also carries the `x-garmr-budget-*` headers. Garmr adds them after the upstream allowlist, so an upstream response can't set them.

## 5. Client disconnects

Rust drops whatever the client no longer needs, and `Drop` writes the record. Two cases:

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant H as Handler
    participant Rec as Recorder
    participant AN as Anthropic
    participant B as Body
    participant S as Sink

    alt client leaves before Anthropic answers
        H->>AN: request delivered
        C--xH: connection closed
        Note over H: axum drops the handler future
        H->>Rec: Drop
        Rec->>S: record(status none, body_end = client_gone,<br/>uncertain = true)
        Note over AN: the dropped connection cancels upstream
    else client leaves mid-stream
        AN-->>B: message_start …
        B-->>C: …
        C--xB: connection closed
        Note over B: axum drops the response body
        B->>B: Drop → report(client_gone)
        B->>Rec: finish_body(usage seen so far, outcome = truncated)
        Rec->>S: record(body_end = client_gone, outcome = truncated)
        Note over AN: upstream connection dropped (cancel, not drain)
    end
```

How the record marks an incomplete count after a mid-body disconnect:

| Response type | `usage` | `outcome` | `usage_uncertain` |
|---|---|---|---|
| SSE stream | tokens seen so far (input known, output partial) | `truncated` | `false` unless the parser hit something unreadable |
| JSON body, client gone while Garmr reads it (or past 8 MiB) | none (an unfinished JSON body can't be parsed) | `truncated` | `true` |

A JSON body up to 8 MiB is read whole before its response exists (diagram 1), so once it has arrived its record is already written as `complete`, whether or not the client stays to read it.

Settlement bills `truncated` and uncertain records conservatively, as the table in [usage accounting](usage-accounting.md#settlement) shows.

## 6. Upstream fails mid-stream

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant B as Body
    participant AN as Anthropic
    participant Rec as Recorder
    participant S as Sink

    AN-->>B: message_start, deltas…
    B-->>C: same bytes
    alt connection reset
        AN--xB: error
    else silent longer than read_timeout
        Note over B,AN: no bytes for read_timeout_secs
        AN--xB: timeout error
    end
    B->>B: warn "upstream response body failed" (with request_id)
    B->>Rec: finish_body(body_end = upstream_failed, outcome = truncated)
    Rec->>S: record (partial usage)
    B--xC: stream aborted (headers already sent, so no error status)
```

## 7. Budget endpoint: `GET /garmr/v1/budget`

What the caller has left of their own and their team's budgets, from the same spend and the same rule as admission. It holds nothing and writes nothing. The org's budget is never included.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client
    participant A as Auth
    participant H as my_budget handler
    participant G as Gate (PgBudgetGate)
    participant PG as Postgres
    participant M as Memory (outage counters)

    C->>A: GET /garmr/v1/budget<br/>x-api-key: sk-garmr-…
    A->>A: same key checks as POST /v1/messages (memory only)
    A->>H: request + identity
    H->>G: remaining_in_memory(identity, now)
    alt store up and the resync's copy fresh, or store down or recovering
        G->>M: spend in memory (the resync's copy, or the outage counters)
        G-->>H: view, as_of = when the last resync's read began
        H-->>C: 200 JSON: as_of, budgets, tightest
    else all 4 read slots taken
        H-->>C: 503 api_error, x-should-retry: true, retry-after: 1
    else a slot is free
        H->>G: remaining(identity, now)
        alt store still up
            G->>PG: one unlocked read of the counters<br/>(2 s wait for a connection, then reserve_timeout)
            PG-->>G: spend
        else store went down meanwhile
            G->>M: spend held in memory
        end
        G-->>H: view (own and team budgets)
        H-->>C: 200 JSON: as_of, budgets, tightest
    end
```

While the resync's copy is fresh (younger than three resync intervals) and the store is up, the answer comes from the copy, takes no read slot and no connection, and its `as_of` is when the copy's read began (milestone 5a slice 4). While the store is down or recovering it comes from memory the same way, `as_of` the last resync's read however old. Otherwise it reads Postgres, with `as_of` the time of the answer. A connection lost during the read marks the store down, and the answer comes from memory, as admission does. A busy read gives the same 503 as the slots-taken case. In ephemeral mode (`MemoryBudgetGate`) every read is answered from memory, as of the time of the answer.

## 8. OpenAI Chat: `POST /v1/chat/completions`

The same core as `/v1/messages` (recorder, admission task, send, status check, metering, budget headers, one record). What differs: the facts are OpenAI Chat's, the provider is routed by the exact model name, the body is rewritten after admission, the header allowlists and request-ID header are OpenAI's, and every error, authentication's included (`auth::require_identity_openai`), is in OpenAI's shape.

```mermaid
sequenceDiagram
    autonumber
    participant C as Client (OpenAI SDK)
    participant A as Auth (OpenAI shape)
    participant H as Handler
    participant Rec as Recorder
    participant G as Gate
    participant P as Provider (OpenAI, vLLM, Ollama)
    participant B as Body

    C->>A: POST /v1/chat/completions<br/>Authorization: Bearer sk-garmr-…
    A->>A: same key rules as /v1/messages<br/>401 invalid_api_key in OpenAI's shape
    A->>H: request + identity + request ID
    H->>Rec: start(…), error shape OpenAI
    H->>H: ChatFacts::parse (blocking thread above 1 MiB)<br/>bad field → 400 with its param
    H->>H: providers.route(OpenAiChat, model.exact)<br/>an [aliases] name → its first target, model set to the target's<br/>listed → its provider, unlisted → the forward provider, if any<br/>none (unlisted with no forward, malformed, missing) → 404 model_not_found
    H->>Rec: with_model(label), with_provider(slug)
    H->>H: ChatRewrite::for_provider (a config gap → 500, nothing held)
    H->>G: admit(provider = slug, chat estimate)
    G-->>H: ticket + view (or 403 insufficient_quota / 503)<br/>forwarded and unpriced: tokens and the dearest-rate dollar estimate held (strict),<br/>settled at $0 (403 model_not_priced under block)
    H->>H: rewrite.apply(body): model set to an alias's target,<br/>include_usage on streams under stream_usage = inject,<br/>max_tokens for config-priced providers<br/>failure → 500 (the reserved raw-value key → 400),<br/>record not_sent: the hold is released
    H->>P: POST {base_url}/chat/completions<br/>content-type: application/json, the client's accept<br/>+ the provider's Bearer key (or none)<br/>Content-Length of the rewritten body
    P-->>H: 200 JSON or SSE + x-request-id
    H->>H: Meter::for_response(OpenAiChat): chat_summary or ChatSseParser<br/>a non-2xx from a self-hosted provider: body dropped unread,<br/>status kept, static upstream_error body (retry-after, x-ratelimit-* kept)
    H->>B: wrap the body, move the Recorder into it
    H-->>C: OpenAI's allowlisted headers + x-garmr-budget-*<br/>(an upstream x-garmr-* is dropped, 401/403 → 502)
    B->>Rec: finish_body(report): usage, the usage chunk passed through
```

A name in the config's `[aliases]` goes to its first target with `model` replaced by the target's, and from routing on is a request for that model: admitted, rewritten, recorded and settled as one (5a slice 5). An alias with several targets is held at the dearest of their reservations, each priced by its own provider's book, so the hold covers whichever answers (part 3b); if a target can't be reached, or answers 401, 403, 429 or a 5xx, before the first byte, the next target is tried under that same hold, with its own body rewrite, and the record, the cost headers and the settlement are the answering target's, its ledger `settle` naming that provider while a strict `reserve`, written at admission, names the first (part 3c; migration 0008). A target that times out after the request reached it is not retried, since it may have generated. A model no provider lists is a 404 unless one provider sets `unlisted_models = "forward"`; then it goes there, and if nothing prices it, it holds (under `strict`) its token estimate and its reservation at the dearest rates, then settles at its real tokens and $0, flagged `unpriced`, which releases the dollar hold. The rules, and how they compose with `on_unpriced_model`, are in [usage accounting](usage-accounting.md#forwarded-unlisted-models).

## Status codes at a glance

| Situation | Client sees | `upstream_status` | Usage record? |
|---|---|---|---|
| Success | upstream status (200) | 200 | yes |
| Missing or bad gateway key | 401 | none | no, throttled warning only |
| Repeated or conflicting auth headers | 400 | none | no |
| Key store unavailable (none in use: the control cache always answers) | 503, `x-should-retry: true` | none | no |
| Body over 32 MiB | 413 `request_too_large` | none | yes |
| Body not one JSON object; `max_tokens` missing or not positive; a field repeated, or a field Garmr reads spelled in another case (top level or in a tool); a tool's `max_uses` over 1000; nesting past 128 levels | 400 `invalid_request_error` | none | yes, no ticket |
| A budget refuses | 403 `permission_error`, naming the period and whose budget; `x-should-retry: false`; `x-garmr-budget-exhausted` for a team or member budget, never the org's | none | yes, no ticket |
| Model not priced, policy block | 403 `permission_error`, `x-should-retry: false` | none | yes, no ticket |
| Estimate can't be priced | 500 `api_error`, `x-should-retry: false` | none | yes, no ticket |
| Budget store down, policy block | 503 `api_error`, `x-should-retry: true`, `retry-after: 1` | none | yes, no ticket |
| Budget store down, policy allow | as if up: admitted from the in-memory counters (or 403 if a budget refuses), flagged `during_outage` | as usual | yes |
| Budget store down, policy allow, outage buffer full | 503 `api_error`, `x-should-retry: true`, `retry-after: 1` | none | yes, no ticket |
| Admitted, any response (success, streamed, upstream error) | the response, plus `x-garmr-budget-*` headers for the tightest own or team budget | as usual | as usual |
| `POST /garmr/v1/estimate/messages`, `POST /garmr/v1/estimate/chat/completions` | 200 JSON, admitted or refused (a refusal's reason, message and reset time in the body); the real route's 400, 404 and 401 in its shape; 503 when the store is busy or down under `block`, or a read it needs finds the budget read's four slots taken | none | no |
| `GET /garmr/v1/budget` | 200 JSON; 503 when its reads (a quarter of the pool, four at most) are all running, or the store is busy; 401 without a valid key | none | no |
| `GET /v1/messages` | 401 without a key, 405 with a valid one (auth runs first) | none | no |
| Cannot connect (refused, DNS) | 502 | none | yes |
| Connect timeout | 504 | none | yes |
| Connection lost after send | 502 | none | yes, uncertain |
| Upstream silent past `read_timeout` | 504 | none | yes, uncertain |
| Anthropic rejects operator key | 502 | 401 / 403 | yes |
| Anthropic redirects | 502 | 3xx | yes |
| Other Anthropic errors (400, 429, 500, 529…) | passed through | same | yes, no usage |
| `/v1/chat/completions`: any of the above | the same status, in OpenAI's shape (`{"error":{"message","type","param","code"}}`), with the same retry headers; a budget refusal is `insufficient_quota` | as above | as above |
| `/v1/chat/completions`: no provider for the model (unlisted, a Claude model, malformed or missing) | 404 `model_not_found`, `param: model` | none | yes, no ticket |
| `/v1/chat/completions`: a refused field (odd-case key, `n`, `audio`, …) | 400 `invalid_request_error` with its `param` | none | yes, no ticket |
| `/v1/chat/completions`: the body can't be rewritten | 500 `server_error`; the hold is released (`not_sent`) | none | yes |
| Either route: a body over 1 MiB waits more than 1 s for one of the 8 large-body permits | 503, `x-should-retry: true`, `retry-after: 1`; on chat after admission, the hold is released (`not_sent`) | none | yes |
| `/v1/chat/completions`: a hosted provider (OpenAI) answers with an error | passed through | same | yes, no usage |
| `/v1/chat/completions`: a self-hosted provider (vLLM, Ollama) answers with an error | the same status with a static OpenAI-shape body (`upstream_error`; `code` `rate_limit_exceeded`, `client_error` or `server_error`); only `retry-after`, `x-ratelimit-*` and `x-request-id` kept; logged at warn with status and provider, never the body | same | yes, no usage |
