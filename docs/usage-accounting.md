# Usage accounting

Budgets (milestone 2) will be charged from usage records, so the pieces that produce them are built never to under-count silently. Whenever tokens might have been spent where Garmr could not see them, the record says so with `usage_uncertain`.

## The pipeline

```mermaid
flowchart LR
    AN["Anthropic response<br/>bytes"] --> MB["MeteredBody<br/>(wraps the body)"]
    MB -- "same bytes,<br/>unbuffered" --> Client["Client"]
    MB -- "copy of each chunk" --> Meter["Meter<br/>Sse / Json / Unmetered"]
    Meter -- "at end or drop" --> BR["BodyReport<br/>usage, outcome, body_end,<br/>uncertain"]
    BR --> Rec["UsageRecorder<br/>+ identity, model, request ID,<br/>statuses, latency"]
    Rec --> UR["UsageRecord"]
    UR --> Sink["UsageSink<br/>(log line today)"]
```

## Choosing a meter

The meter is chosen from **what Anthropic sent**, never from what the client asked for. A client therefore can't dodge metering with `"stream"`, `Accept` or `Accept-Encoding` tricks. Garmr never forwards `Accept-Encoding` and never asks for compression.

```mermaid
flowchart TB
    start(["Upstream response headers"]) --> ok{"2xx?"}
    ok -- "no" --> none0["Unmetered<br/>uncertain = false<br/>(failed requests are not billed)"]
    ok -- "yes" --> enc{"Content-Encoding<br/>other than identity?"}
    enc -- "yes" --> none1["Unmetered<br/>uncertain = true<br/>(compressed: can't read usage)"]
    enc -- "no" --> ct{"Content-Type<br/>(case-insensitive,<br/>parameters ignored)"}
    ct -- "text/event-stream" --> sse["Sse<br/>incremental parser"]
    ct -- "application/json" --> json["Json<br/>buffer up to 8 MiB,<br/>parse usage at end"]
    ct -- "anything else / missing" --> none2["Unmetered<br/>uncertain = true"]
```

## The SSE parser

`usage::SseUsageParser` is fed raw network chunks, which may split a line or event anywhere. It keeps at most one line and one event in memory, each capped at 64 KiB.

```mermaid
flowchart TB
    chunk(["feed(chunk)"]) --> split["Split on line endings<br/>\n, \r\n or bare \r<br/>(a \r\n split across chunks counts once)"]
    split --> partial["Unfinished tail kept<br/>for the next chunk"]
    split --> line{"Complete line"}
    line -- "longer than 64 KiB" --> skipline["Skip line<br/>mark event skipped<br/>uncertain = true"]
    line -- "event: name" --> relevant{"name is message_start,<br/>message_delta, message_stop<br/>or error?"}
    relevant -- "no" --> ignore["Ignore this event<br/>(no copy, no JSON parse)"]
    relevant -- "yes" --> next1["keep collecting"]
    line -- "data: …" --> data["Append to event data<br/>(cap 64 KiB, else skip + uncertain)"]
    line -- "blank" --> dispatch["Dispatch event"]
    line -- "id:, retry:, comment" --> next2["ignored"]
    dispatch --> parse{"JSON parses?"}
    parse -- "no" --> bad["uncertain = true"]
    parse -- "yes" --> kind{"type"}
    kind -- "message_start" --> ms["counts from message.usage"]
    kind -- "message_delta" --> md["counts from usage<br/>(cumulative)"]
    kind -- "message_stop" --> stop["completed = true"]
    kind -- "error" --> err["saw_error = true"]
```

Counting rules:

- **Cumulative, never summed.** `message_delta` carries running totals, so a new value is compared with the stored one rather than added to it.
- **Monotonic.** Each field takes the larger of the stored and the new value, so a repeated `message_start` or a smaller delta can never erase tokens already counted.
- **Lenient per field.** A count that is a float (`5.0`) is accepted. A count that is a string or negative is ignored and sets `uncertain`; the rest of the event still counts.
- **`finish()` is consuming.** It also dispatches a final event that arrived without a trailing blank line. It returns `StreamSummary { usage, outcome, usage_uncertain }`, where `outcome` is `errored` if an `error` event arrived, `completed` if `message_stop` arrived, and `truncated` otherwise.

### Worked example

| Event | input | output | cache read | Note |
|---|---|---|---|---|
| `message_start` usage `{input 25, cache_read 10, output 1}` | 25 | 1 | 10 | initial counts |
| `content_block_delta` ×N | 25 | 1 | 10 | skipped by name, never parsed |
| `message_delta` usage `{output 15}` | 25 | **15** | 10 | max(1, 15): not 1 + 15 |
| `message_stop` | 25 | 15 | 10 | outcome = `completed` |

## Exactly one record per request

`UsageRecorder` is a guard that holds `Option<Draft>`. Every way out of a request `take()`s the draft and writes the record. Once it is taken, nothing else can write, and `Drop` is the fallback.

```mermaid
stateDiagram-v2
    [*] --> Started: start(sink, request_id, identity)
    Started --> Started: with_model(label)
    Started --> Sent: sent_upstream()
    Started --> Written: fail(413 / 400)
    Sent --> Written: fail(502 / 504, uncertain if maybe delivered)
    Sent --> InBody: upstream answered 2xx, 4xx or 5xx — moved into MeteredBody
    Sent --> Written: fail(502) on upstream 401 / 403 / 3xx
    Started --> Written: Drop (client left, nothing sent)
    Sent --> Written: Drop (client left, uncertain = true)
    InBody --> Written: body ended (complete)
    InBody --> Written: upstream error (upstream_failed)
    InBody --> Written: body dropped (client_gone)
    Written --> [*]
```

Because the recorder is *moved* (not shared) from the handler into the body, the compiler guarantees that only one place can hold it at a time. There is no `Mutex` and no flag to forget.

## When is usage "uncertain"?

| Situation | `usage` | `usage_uncertain` | Why |
|---|---|---|---|
| Normal success (JSON or SSE) | counts | false | Anthropic reported usage |
| Upstream 4xx or 5xx passed through | none | false | Anthropic does not bill failed requests |
| Body rejected (413), cannot connect, or connect timeout | none | false | nothing reached Anthropic |
| Upstream 401 / 403 / 3xx | none | false | Anthropic answered with a non-billing status |
| Connection lost after sending, or read timeout | none | **true** | Anthropic may be generating |
| Client left before any response | none | **true** | the request was sent |
| Client left mid-stream (SSE) | partial | false, outcome `truncated` | input known, output partial |
| Client left mid-body (JSON) | none | **true** | can't parse an unfinished body |
| Compressed, unknown type, or JSON over 8 MiB | none | **true** | unreadable |
| Unparsable or oversized SSE event, invalid count | partial | **true** | something may be missing |

Uncertain records are logged at `warn`. Milestone 2 will charge a reservation, the input estimate plus `max_tokens`, for any record that is uncertain, `truncated` or has no usage. Garmr fails closed, never open.

## What the record does not hold yet

The real API also reports these, and milestone 2 pricing needs them: cache write duration (`cache_creation.ephemeral_5m/1h_input_tokens`), `output_tokens_details.thinking_tokens`, `service_tier`, `inference_geo` and `speed`. The record's `model` is the client's label; pricing will use the model Anthropic reports instead.
