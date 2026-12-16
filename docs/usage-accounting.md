# Usage accounting

Budgets are charged from usage records, so the pieces that produce them are built never to under-count silently. Whenever tokens might have been spent where Garmr could not see them, the record says so with `usage_uncertain`. The one documented exception is a provider's error status (a 429, a 5xx, a refused 4xx): it is recorded at $0, flagged `upstream_error`, by decision (see [Settlement](#settlement)).

## The pipeline

```mermaid
flowchart LR
    UP["Provider response<br/>bytes (Anthropic or OpenAI Chat)"] --> MB["MeteredBody<br/>(wraps the body)"]
    MB -- "same bytes: streams unbuffered,<br/>JSON whole once read (8 MiB cap)" --> Client["Client"]
    MB -- "copy of each chunk" --> Meter["Meter<br/>Sse / ChatSse / Json / Unmetered"]
    Meter -- "at end or drop" --> BR["BodyReport<br/>usage, outcome, body_end,<br/>uncertain"]
    BR --> Rec["UsageRecorder<br/>+ identity, model, request ID,<br/>statuses, latency"]
    Rec --> UR["UsageRecord"]
    UR --> Sink["Outbox: one completed event<br/>metrics, log line, ledger"]
```

## Choosing a meter

The meter is chosen from the provider's wire format and **what upstream sent**, never from what the client asked for. A client therefore can't dodge metering with `"stream"`, `Accept` or `Accept-Encoding` tricks. Garmr never forwards `Accept-Encoding` and never asks for compression.

```mermaid
flowchart TB
    start(["Upstream response headers"]) --> ok{"2xx?"}
    ok -- "no" --> none0["Unmetered<br/>uncertain = false<br/>(error status: $0, flagged<br/>upstream_error, by decision)"]
    ok -- "yes" --> enc{"Content-Encoding<br/>other than identity?"}
    enc -- "yes" --> none1["Unmetered<br/>uncertain = true<br/>(compressed: can't read usage)"]
    enc -- "no" --> ct{"Content-Type<br/>(case-insensitive,<br/>parameters ignored)"}
    ct -- "text/event-stream" --> sse["Sse (Anthropic) or ChatSse (OpenAI Chat)<br/>incremental parser"]
    ct -- "application/json" --> json["Json, with its format<br/>buffer up to 8 MiB,<br/>parse usage at end"]
    ct -- "anything else / missing" --> none2["Unmetered<br/>uncertain = true"]
```

## The SSE parser

`provider::anthropic::SseUsageParser` is fed raw network chunks, which may split a line or event anywhere. The framing (`provider::sse::SseFramer`, shared with the OpenAI Chat parser) keeps at most one line and one event in memory, each capped at 64 KiB.

```mermaid
flowchart TB
    chunk(["feed(chunk)"]) --> split["Split on line endings<br/>\n, \r\n or bare \r<br/>(a \r\n split across chunks counts once)"]
    split --> partial["Unfinished tail kept<br/>for the next chunk"]
    split --> line{"Complete line"}
    line -- "longer than 64 KiB" --> big{"Event already named<br/>irrelevant?"}
    big -- "no" --> skipline["Skip line<br/>mark event skipped<br/>uncertain = true"]
    big -- "yes" --> dropline["Drop line quietly"]
    line -- "event: name" --> relevant{"name is message_start,<br/>message_delta, message_stop<br/>or error?"}
    relevant -- "no" --> ignore["Ignore this event<br/>(data not kept, no JSON parse)"]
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

An oversized line inside an event already named irrelevant (a large `content_block_start`, say) is dropped quietly, since usage never lives there. A line that passes the cap before its `event:` line has named the event is still reported: the name came too late to know it didn't matter. OpenAI Chat's parser has no irrelevant events, so it reports every oversized line.

Counting rules:

- **Cumulative, never summed.** `message_delta` carries running totals, so a new value is compared with the stored one rather than added to it.
- **Monotonic.** Each field takes the larger of the stored and the new value, so a repeated `message_start` or a smaller delta can never erase tokens already counted.
- **Lenient per field.** A count that is a float (`5.0`) is accepted. A count that is a string or negative is ignored and sets `uncertain`; the rest of the event still counts.
- **`finish()` is consuming.** It also dispatches a final event that arrived without a trailing blank line. It returns `StreamSummary { usage, response_model, outcome, usage_uncertain }`, where `outcome` is `errored` if an `error` event arrived, `completed` if `message_stop` arrived, and `truncated` otherwise.

### Worked example

| Event | input | output | cache read | Note |
|---|---|---|---|---|
| `message_start` usage `{input 25, cache_read 10, output 1}` | 25 | 1 | 10 | initial counts |
| `content_block_delta` ×N | 25 | 1 | 10 | skipped by name, never parsed |
| `message_delta` usage `{output 15}` | 25 | **15** | 10 | max(1, 15): not 1 + 15 |
| `message_stop` | 25 | 15 | 10 | outcome = `completed` |

## The OpenAI Chat parsers

`provider::openai::chat_summary` reads a JSON body (`chat.completion`) and `provider::openai::ChatSseParser` a stream (`chat.completion.chunk` events), on the same framing as the Anthropic parser. Both keep only `model`, `service_tier` and, from `usage`, the totals and the details pricing needs; the choices, Ollama's `timings` and every other key are skipped without being built.

| Common count | From |
|---|---|
| input (uncached) | `prompt_tokens` − `cached_tokens` − `cache_write_tokens`, saturating |
| cache read | `prompt_tokens_details.cached_tokens` |
| cache write | `prompt_tokens_details.cache_write_tokens` |
| output | `completion_tokens`, which already includes reasoning, plus any excess of `total_tokens` over prompt + completion |

The detail (`UsageDetail::OpenAi`) holds `reasoning_tokens` (recorded, never added to the output again), the audio counts on each side (any non-zero one is `audio_tokens`, unpriced) and the `service_tier`. The tier comes from the response only, never the request: a reported `fast` reads as `priority`, and anything unrecognised is `unknown` (priced at the dearest reachable tier and flagged `assumed_service_tier` by pricing, not by the parser). Other detail keys (`text_tokens`, `image_tokens`, prediction tokens) break the totals down and are ignored. The response model is an exact label, as for Anthropic.

In a stream, every chunk carries `"usage": null` except one final chunk (`choices: []`) before `data: [DONE]`, which Garmr forces with `stream_options.include_usage` (see [the rewrite](#the-openai-chat-body-rewrite)). The parser takes the last non-null top-level `usage` before `[DONE]`. After `[DONE]`, plain content is ignored, but a `usage` (merged by max), an error, or an event it can't read is flagged. If a stream reports usage twice, each count keeps the larger value, so counts never go down; a later report lower than an earlier one is flagged. `outcome` is `errored` if an `{"error": …}` event (or one typed `"error"`) arrived, `completed` if `[DONE]` did, and `truncated` otherwise. The request ID is the `x-request-id` header (`provider::openai::headers`), kept only if it is up to 128 characters of `[A-Za-z0-9_-]`.

## Exactly one record per request

`UsageRecorder` is a guard that holds `Option<Draft>`. Every way out of a request `take()`s the draft and writes the record. Once it is taken, nothing else can write, and `Drop` is the fallback.

```mermaid
stateDiagram-v2
    [*] --> Started: start(sink, request_id, identity)
    Started --> Started: with_model(label)
    Started --> Admitted: with_admission(ticket)
    Admitted --> Sent: sent_upstream()
    Started --> Written: fail(413 / 400 bad body, 403 / 503 refused: no ticket)
    Sent --> Sent: with_upstream_request_id(id)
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

The budget ticket (`Admission`) rides in the same guard, so every record of an admitted request carries it on every exit path: the strategy it was admitted under, its estimate and what that would cost, and what was held (the estimate in strict mode, nothing in loose mode). A request refused or never admitted has no ticket, so there is nothing to settle. Providers do the billing; Garmr only enforces budgets.

## Settlement

Each record reaches the ledger as one completed event through the outbox (`record::outbox`), after metrics and the usage log line. `store::LedgerSink`, the outbox's money consumer, works out its settlement (`budget::settle::budget_spend`), and queues it without blocking; a writer task applies it in one transaction: a `settle` ledger entry (a loose ticket also gets its zero `reserve`), then the twelve counters (org, team, membership and key, each daily, weekly and monthly), locked in the same order admission locks them, move by `final − held` (strict) or `final` (loose).

When several settlements are waiting, the writer takes them all (up to 100, never waiting for more) and writes them in one transaction (`store::batch`): one multi-row insert of the entries, then each counter moved once by the sum of its settlements' moves. The result is the same as writing them one by one. If the batch fails, they are written one by one, so one bad settlement can't hold back the rest; if Postgres is down, the whole batch goes to the outage buffer.

Admission keeps room in the queue for every request it lets in (`store::backlog`): while queued settlements plus requests in flight are at three quarters of the queue, new requests get a retryable `503` instead of a settlement that might not fit.

| How the request ended | Counted |
|---|---|
| No ticket (refused, or never admitted) | nothing |
| Never reached the provider | 0 (a strict hold is released) |
| The provider answered with an error status (a 429, a 5xx, a refused 4xx: nothing generated) | 0, flagged `upstream_error`. See [failed calls](#failed-calls) |
| 2xx, complete, usage certain, model and every price dimension known | the priced actual, flagged `exceeded_estimate` if above the estimate, `assumed_service_tier` if an OpenAI tier was missing or unknown, and `assumed_model` if a self-hosted response model wasn't listed (see [OpenAI Chat pricing](#openai-chat-pricing)) |
| Anything else: cut short, errored mid-stream, client gone, usage missing or uncertain, unpriceable | the larger of the estimate and the priced known part, flagged with the reasons and `counted_estimate` |
| A forwarded model nothing prices | See [forwarded unlisted models](#forwarded-unlisted-models): the one flagged $0 settlement. |
| A strict hold with no settlement after 72 hours (the gateway crashed, the settlement was lost and logged, or a `503` whose reservation commit nobody could confirm) | its estimate, which the counters already held, flagged `hold_expired` (beside the reserve's own flags) by the hold reaper. An unpriced model's hold stays at its dollar estimate, not the $0 of an unpriced settle. See [expired holds](operations.md#expired-holds) |

A replayed settlement changes nothing (the ledger's key), including one that arrives after its hold was reaped: that request stays at its estimate. Spend counts against the periods the request started in, and the price is as of its start.

### Hard-cap requests admitted from memory

With `database.two_zone_strict` on, a hard-cap request far from its caps is admitted from memory, within the gateway's claim on each budget, and writes nothing to Postgres before it is sent ([ADR 0007](adr/0007-admission-from-memory.md)). Its settlement writes its `reserve` entry (the amount held in memory, flagged `far_zone`) in the same transaction as its `settle`, and moves the counters by the final amount, since Postgres never counted a hold. The gateway keeps the hold in memory until that transaction commits, so it stays out of the next claim; a settlement lost for good keeps its hold until the gateway restarts, the safe side. The settlement table above applies unchanged.

A claim is released once its gateway has admitted nothing from memory on that budget for one resync interval and has nothing unsettled on it (`database.spend_resync_interval_ms`, 1 s by default). A gateway whose requests for a budget come less often than that keeps taking the Postgres path for it, which is correct, only not faster. A burst that arrives with no live claim goes through Postgres until the next resync writes one. Claims are written and renewed one budget after another, each waiting for its counter's lock; a gateway stops after two resync intervals and leaves the rest for its next resync, so many busy budgets never delay its heartbeat past the point where the others stop counting its claims. For the same reason `two_zone_strict` needs a resync interval of at least 1 s: a resync's statements may run up to 1 s, and the next resync, which writes the heartbeat, waits for its connection (a claim cut at the two-interval mark may still hold it) and runs its statement within two intervals in all. Even so, a Postgres too slow to answer the resync within an interval for two to five intervals in a row (fewer when a claim was cut and still holds the resync's connection) lets the heartbeat lapse while far-zone holds may be open, the "cut off" case below. A resync connection whose network path died without a reset (a NAT or load balancer dropping it) is given up after one interval's check and a new one opened, so it costs at most that one resync, not the heartbeat. A budget left over keeps what is left of its claim, then takes the Postgres path.

What the hard cap no longer covers for these requests, which the Postgres path does:

- **A crash between admission and settlement.** The hold lived only in memory: the request leaves no ledger entry at all, where the Postgres path leaves a `reserve` that the hold reaper closes at its estimate. True spend can exceed what is recorded by up to the gateway's claims, per crashed gateway. A clean shutdown leaves the same gap for any such request whose settlement the flush doesn't write within the 9 s deadline: it is logged as lost, with its replay fields, but has no `reserve` for the hold reaper to close.
- **A lowered budget.** Each claim counts only for the cap it was sized on: once a request's limit in force differs (a version scheduled with `effective_from` taking force, or a change that reached the gateway's snapshot), that budget takes the Postgres path until the claim is renewed on the new cap, and a reload drops every claim. Until the change reaches a gateway's snapshot at all (the `garmr_control` notice, or the reload timer), requests within claims it already holds can pass the new, lower cap by up to the sum of those claims. Requests admitted before the change can still settle on top of it.
- **A gateway cut off from Postgres, or stalled for longer than its heartbeat window** (overloaded, paused, its resync starved). It stops admitting from memory once its resync is late, but requests it admitted before can still be streaming. When its heartbeat lapses the other gateways stop counting its claim and may admit up to the cap, and those requests settle on top: up to that gateway's claim over the cap, per such gateway.
- **Other gateways' far-zone holds while the store is down, and after a lapsed heartbeat.** The in-memory counters that `on_store_unavailable = "allow"` judges by count this gateway's own unsettled far-zone holds beside them, as the soft cap's checks and a reservation judged by memory while the store recovers do, so those holds and what the gateway admits never pass a cap together. Other gateways' open far-zone holds are not in them, as other gateways' outage spend never is. Once Postgres is back, a gateway whose heartbeat lapsed during the outage has lost its claims: until its next resync claims again, its own hard-cap admissions through Postgres count its still-open far-zone holds in place of its lapsed claim (the larger of its own live claim and its own unsettled holds per measure, so a live claim is never counted twice), but other gateways see neither: if they admit near the cap meanwhile, up to that gateway's claim per budget can pass it. Other gateways also miss a request the far zone admits between its heartbeat lapsing on Postgres's clock and the next resync, which fences it, until that request settles.

### Failed calls

Whether providers bill an error status isn't documented. Garmr records a provider's error status, returned before anything is generated (a 429, a 5xx, a 4xx refusing the request, and the 401, 403 and 3xx it answers with a 502), at $0, flagged `upstream_error`, by decision (2026-11-16), not because providers are known not to bill them: charging the estimate would let a burst of 429s drain budgets for calls nobody billed. This holds for both wire formats and for hosted and self-hosted providers, so any input tokens a provider does bill for such a call are not recorded. An error after generation started (an error event mid-stream, a stream cut short, a client that leaves) is never $0: it settles at the larger of the estimate and the counted usage, as the table above says. Milestone 13's reconciliation checks each provider's bill; a provider found to charge for errors gets a per-provider rule that meters them.

An alias target that fails before the first byte (it can't be reached, or answers `401`, `403`, `429` or a `5xx`) and hands the request to the next target is such a call: it costs $0 and writes no ledger row of its own. The request is held once, before its first attempt, at the dearest of its targets' reservations. It settles once, at the prices of the target that answered, and the `settle` row names that provider and its model (`requested_model`), so a ledger summed by provider counts each answer where it was served. A strict request held through Postgres writes its `reserve` at admission, naming the first target's provider and model, so its reserve and settle can name different providers (migration 0008 allows it; every other field must still match). A reserve written beside its settle (loose, admitted from memory under the far zone, or during an outage) is written after the attempts and names the answering target, as the settle does. The counters move by `final − held`, as for any request, so the rest of the hold is released. Each fallen-back attempt is counted in `garmr_alias_fallbacks_total`.

### What a settle entry records beyond the counts

Every entry names the `provider` that served it (from the ticket's price book). A strict aliased request that fell back is the one exception for a `reserve`: written at admission, it names the first target's provider, and its `settle` the one that answered (see [Failed calls](#failed-calls)). Anthropic's own dimensions have columns (`web_search_requests`, `web_fetch_requests`, `service_tier`, `inference_geo`, `speed`), `NULL` for any other format. Anything else a format reports, and what its price rested on, goes in the settle's `usage_detail`, one small JSON object (`store::detail`, the same for the single and the batch writer):

| Key | When | Value |
|---|---|---|
| `reasoning_tokens`, `audio_input_tokens`, `audio_output_tokens` | every OpenAI Chat settle with usage | as reported, 0 if not; reasoning is already inside `output_tokens` |
| `service_tier` | the response reported one | normalised: `default`, `flex`, `priority` (a reported `fast` too), `ultrafast` or `unknown` |
| `unreported_output_tokens` | not zero | how far `total_tokens` exceeded prompt + completion (already counted as output, and flagged uncertain) |
| `configured_free` | the applied rates were $0 by configuration | `true`: a self-hosted zero by policy, not a price that came to nothing |
| `assumed_model` | the response model wasn't listed and was priced at the dearer of the requested model and `default_model` | `true` (also the flag of that name) |
| `unpriced` | a forwarded model nothing priced | `true` (also the flag of that name): recorded at $0 until back-priced (milestone 16). The requested and response models are already the `requested_model` and `response_model` columns |

For example, a free Ollama request: `{"reasoning_tokens": 0, "audio_input_tokens": 0, "audio_output_tokens": 0, "configured_free": true}`. Anthropic settles write no detail (`NULL`), as before. `assumed_service_tier` stays a flag only. The notes come from whatever was priced, so a request counted at its estimate keeps them too; one with no usage, or never sent, has none. Counts are capped at the ledger's cap, as the columns are. The schema only requires an object under 4 KiB (`ledger_entries_usage_detail_shape`); these are under 250 bytes.

Prices come from the ticket's price book. Each org has one book per provider (`pricing::PriceBooks`, in `OrgRules`): that provider's base catalog with the org's overrides for that provider only. Admission takes the book of the provider the request goes to (`AdmitRequest::provider`; `/v1/messages` always goes to `anthropic`, and is a 404 holding nothing when there is none) and the ticket keeps it, so settlement prices with the same book. `main` takes each provider's base prices from the registry (`Providers::catalogs`): Anthropic's built-in catalog, a built-in catalog named by `catalog = "…"` (kept under the provider's own slug), or a self-hosted provider's configured rates. A provider with none of these has no book and is refused whatever `on_unpriced_model` says (`AdmitError::NoPriceBook`, rendered as `GatewayError::ProviderNotPriced`: a 403 with the same message as an unpriced model, but reason `provider_not_priced`, which is also its refusal metric label), and nothing is held: a missing book never means $0.

A request admitted after a `policy` callout failed under `on_failure = "skip"` ([callouts](callouts.md)) settles as the table says, flagged `callout_skipped`; the flag comes from the request's own decision records, so it can't disagree with them.

While Postgres is down, settlements go to the outage buffer instead, flagged `during_outage`, and are replayed in order once it is back (see [operations](operations.md#budget-store-outages)). The same table decides what each counts.

## Which budgets apply

Admission checks a request against every budget in force for it, per period: the org's, its team's, its member's, and its key's (`budget::rules::OrgRules::limits`); a key's budget sits inside its member's and is checked first, so it refuses before the member's does. The member's is worked out one measure at a time. A measure, dollars or tokens, that the member's own budget sets wins, and a measure it leaves unset comes from the team's default for members (`team_default_member`) for that period. A member with an own token budget and no own dollar limit is therefore still held to the team default's dollar limit. A missing or disabled own budget leaves both measures to the default. The member's own budget and the team default both count against the same counter, the membership's for that period, so combining their measures counts no spend twice.

## Remaining budget in headers

The `x-garmr-budget-*` headers on a response (see [clients](clients.md#seeing-what-is-left)) are admission-time estimates, not settled figures. They come from the same spend that admission judged the request against:

- **Under `strict`** the request's own hold is already taken off, so the figure is the budget minus this request's estimate. It errs low, and it is the estimate, not the cost.
- **Under `loose`** nothing is held, so the figure is what the budget had left when the request was admitted.
- **Budget claims are never subtracted.** With `database.two_zone_strict`, gateways claim shares of a hard-cap budget's headroom (see [admission from memory](adr/0007-admission-from-memory.md)). A claim is room a gateway may spend, not spend, so the headers show the budget less what is counted and held, in both zones. A request through Postgres (near the cap) is judged against counted spend plus every live claim, so near a cap it can be refused while the headers still show money left, as with the organisation's cap. A request admitted from memory (far from the cap) takes its figure from the gateway's copy of the counters, reread every resync interval, plus every hold this gateway has admitted from memory and not yet settled, this request's included. That copy can miss what other gateways admitted since this gateway's last good resync (the far zone admits while that resync began under three intervals ago), and it never sees their requests admitted from memory and not yet settled, so under two-zone strict a far-zone figure can be high by that much: at most three intervals of the other gateways' spend plus the sum of their claims.
- **Settlement comes later.** The next response shows the spend as settled by then, which may differ. A response is never updated afterwards, so a long stream shows the figure it started with.

The headers are computed from team, member and key budgets only. The organisation's budget is never in them, so a header can show money left while the org cap still refuses (see [clients](clients.md#seeing-what-is-left)).

## Cost in headers

`x-garmr-cost-usd` and `x-garmr-cost-basis` (see [clients](clients.md#what-a-request-cost)) say what a request counts. Where the figure is final, it comes from the same `budget_spend` that the ledger and memory sinks apply, run on the record just before the sink gets it, so the header equals the settle entry's `amount_micros`:

| Response | When the cost is known | Header | Basis |
|---|---|---|---|
| Error Garmr writes (`UsageRecorder::fail`): refusal, bad body, upstream timeout | before the response | what the record settles at | `settled` |
| Upstream error status (`Unmetered`, not uncertain) | from the status alone | `0` | `settled` |
| 2xx JSON up to `MAX_METERED_JSON_BYTES` (`Meter::Json`) | after the whole body is read, before the headers leave | what the record settles at | `settled` |
| 2xx stream, a JSON body past the cap, a read that fails, any other unmetered 2xx | after the headers | the admission's `estimated_cost` | `estimate` |
| A forwarded model nothing prices (`Admission::unpriced`, or a settlement noted `unpriced`) | either | `0` | `unpriced` |

Reading a JSON body first (`MeteredBody::read_whole`) keeps each chunk as it arrives (a refcounted `Bytes`, not a copy); at the end the chunks are joined, the meter reads that one buffer, and the same buffer is sent once, whole. The meter keeps no copy of its own, so the body is in memory once, as it was when streamed (twice only while the chunks are joined). Past the cap the chunks read so far are sent, then the rest as it arrives, still metered. If the client leaves while the body is read, the body's `Drop` reports `client_gone` as before. A stream is never read first.

## When is usage "uncertain"?

| Situation | `usage` | `usage_uncertain` | Why |
|---|---|---|---|
| Normal success (JSON or SSE) | counts | false | the provider reported usage |
| Upstream 4xx or 5xx passed through | none | false | an error status: $0, flagged `upstream_error`, by decision; whether providers bill it isn't documented (see [failed calls](#failed-calls)) |
| Body rejected (413), cannot connect, or connect timeout | none | false | nothing reached the provider |
| Upstream 401 / 403 / 3xx | none | false | an error status, answered with a 502 and settled as above |
| Connection lost after sending, or read timeout | none | **true** | the provider may be generating |
| Client left before any response | none | **true** | the request was sent |
| Client left mid-stream (SSE) | partial | false, outcome `truncated` | input known, output partial |
| Client left mid-body (JSON) | none | **true** | can't parse an unfinished body |
| Compressed, unknown type, or JSON over 8 MiB | none | **true** | unreadable |
| Unparsable SSE event, or an oversized one the parser isn't ignoring, invalid count | partial | **true** | something may be missing |
| Invalid count in a JSON body | the valid counts | **true** | something may be missing |
| Usage missing a required count or the model, or a completed stream without its final counts (no `message_delta`, or a last one with no `usage` or no `output_tokens` in it) | the counts seen | **true** | the price could be too low |
| A pricing dimension or the response model contradicts an earlier event | counts, dimension `unknown` | **true** | the price is unclear |
| OpenAI Chat: no `usage` in a 200 body, or a total missing | none, or the counts seen | **true** | never read as 0 |
| OpenAI Chat: cached plus written above `prompt_tokens`, or a detail above its total | the reported counts, input 0 | **true** | the report contradicts itself; no count is trimmed |
| OpenAI Chat stream: no `[DONE]`, `[DONE]` with no usage chunk, or an `error` event | partial or none | **true** | the usage chunk may never come |
| OpenAI Chat stream: a later usage lower than an earlier one | the larger of each | **true** | counts never go down |
| OpenAI Chat: `total_tokens` not equal to prompt + completion | counts; any excess added to output (`unreported_output_tokens`) | **true** | some servers report reasoning outside `completion_tokens` |
| OpenAI Chat stream: usage, an error or an unreadable event after `[DONE]` | the larger of each | **true** | it should not be there |
| A count too large for 64 bits (either format) | `u64::MAX` | **true** | saturated |
| OpenAI Chat: an unknown `service_tier` | counts, tier `unknown` | false | the counts are sound; pricing charges the dearest reachable tier, flagged `assumed_service_tier` |

Uncertain records are logged at `warn`. Settlement charges an uncertain, `truncated` or usage-less record the larger of the estimate and the known part (the table above), so Garmr fails closed, never open. A provider's error status is the exception: $0, flagged `upstream_error` (see [failed calls](#failed-calls)).

## OpenAI Chat pricing

OpenAI-format usage (`UsageDetail::OpenAi`) is priced by `pricing::chat`, from one of two sources:

- **A hosted catalog** (`catalog/openai.toml`, `catalog = "openai"`). It is copied by hand from OpenAI's pricing page, dated, with its sources in the file. Each model has rates per `service_tier` (`default`, `flex`, `priority` for Fast mode, and `ultrafast`, marked `chat_completions = false` because only the Responses API can request it), each with input, cached input, the 30-minute cache write and output, and long-context rates above 272K input tokens. Every rate is above $0 and orders `cached_input <= input <= cache_write`; a catalog that breaks a rule stops the gateway at startup.
- **Configured rates** for a self-hosted provider: `[providers.models."<name>"]` and `default_model`. They may be an explicit `"0"`, and are one price whatever the tier, with cached and written input at the input rate.

| Rule | How |
|---|---|
| The model | The reported model, never the requested one. A model the book doesn't list, with no `default_model`, is `unknown_model`. For configured rates, a response model the provider doesn't list takes `default_model`, except when the request named a different model it does list: then the dearer of that model's rates and the default's, flagged `assumed_model`, so `big:latest` is never charged a free default when `big` was asked for. |
| The tier | The reported `service_tier`; a reported `fast` reads as `priority`. A tier the model lists is priced at its own rates, `ultrafast` included. A missing tier or one Garmr doesn't know (`scale`, `auto`, anything new) is priced at the dearest tier Chat Completions can reach; a named tier the model doesn't list (`ultrafast` on Luna), at its dearest listed tier. Both are flagged `assumed_service_tier`; never $0, never the cheapest. Configured rates ignore the tier. |
| Long context | Once the input (uncached, cached and written) is above the threshold, the whole request is at the tier's long-context rates. |
| Reasoning | `output_tokens` is `completion_tokens`, which already includes `reasoning_tokens`: reasoning is never counted again. |
| Audio | Any audio input or output token is `audio_tokens` (unpriced): charged its reservation and flagged. |
| A prompt beyond the context window | `prompt_beyond_context_window` (unpriced). |
| Overrides | Only `discount_ppm` applies. The admin API refuses an override with rates for an OpenAI Chat provider (`422 rates_not_supported`). One written anyway (a seed file, or an older gateway) is left out of the book whole, discount included, because the rate columns are Anthropic-shaped; the snapshot warns once per org and override version. |
| The reservation | The model's dearest tier that Chat Completions can reach (Fast, not Ultrafast), its long-context rates once the estimate is within 75% of the threshold, and every input token at the dearest input-side rate. A model the book can't price reserves at the dearest reachable rates of every model, without overrides. |
| $0 | Only from configured rates, and one flagged exception: a forwarded model nothing prices ([below](#forwarded-unlisted-models)). When the rates applied are $0, `Priced::Cost` carries `PriceNotes::configured_free`, and the settle's `usage_detail` records `"configured_free": true`, so a configured zero is told apart from a computed one; zero tokens on a paid model are $0 but not free. |

### Forwarded unlisted models

By default an OpenAI Chat model no provider lists is a `404 model_not_found` and is never sent (`unlisted_models = "refuse"`). One `openai_chat` provider may set `unlisted_models = "forward"` (decided by the user, 2026-11-15): such a model then goes to it. This is the one place the rules are written down:

| Question | Rule |
|---|---|
| Who is switched | The operator, per provider: `refuse` (default) or `forward`, on at most one `openai_chat` provider and never on `anthropic` (an unpriced Claude model on `/v1/messages` follows `on_unpriced_model` as before). |
| Dated snapshots | In a hosted (catalog-priced) book, `<listed id>-YYYY-MM-DD` with a real calendar date (`gpt-6-astra-2026-11-01`) is the listed model: it routes to that provider (forwarding or not), is estimated, reserved and priced as the listed model, and is never forwarded or held as unpriced. The exact name sent stays the label and goes upstream unchanged. Any other suffix (`gpt-6-astra-pro`) is unlisted. Configured (self-hosted) prices match exact names, except under the `ollama` quirk (next row). |
| Ollama aliases | Under the `ollama` quirk, a name Ollama resolves to a listed model (the same ignoring ASCII case, any leading `<scheme>://` (Ollama ignores one, even `ftp://`), a leading `registry.ollama.ai/` then `library/`, and a missing `:latest`: `Llama3.1` for `llama3.1:latest`) is that model (`model_name::NameMatch::Ollama`): it routes there, is never forwarded, and its reservation, cap (`Provider::max_output`) and settlement (`ChatPrices::listed`, so `model_for_response` for the response model too) are the listed model's, never a cheaper `default_model`'s. The exact name stays the label and goes upstream unchanged. vLLM matches exactly (it 404s variants), so it has no such rule. |
| Which names | Any other name that is a valid model label as sent (1 to 128 of `A-Z a-z 0-9 . _ : @ / -`, not `invalid`) and that no provider lists; listed names route as before. A missing, malformed or over-long name is still a 404. A Claude-looking name on this route is just another unlisted name, so it is forwarded too. |
| The org's say | `on_unpriced_model = "block"` refuses a forwarded model nothing prices: `403 model_not_priced` (OpenAI's shape, `x-should-retry: false`), nothing held, never sent. `hold_estimate` (the default) admits it under the next rows. A forwarded model the provider *does* price is not unknown, so the policy doesn't apply. |
| Priced by `default_model` | A self-hosted (config-priced) provider must have a `default_model` to forward (the config refuses it otherwise). That default prices the forwarded model (the requested name is unlisted, so the default applies) and caps its output in the body rewrite, as for any of its models. The request is then priced like any other. |
| Nothing prices it (a hosted catalog that doesn't list it) | Only for a request routing marked forwarded (`provider::Routed::forwarded`, passed to `AdmitRequest::cost`); a listed model the book can't price on the day (an entry not yet in force) is reserved the same way but isn't `unpriced`. Admission (`Costed::unpriced`, `Admission::unpriced`) estimates the tokens (bytes ÷ 3, or the context window for input from outside the body, plus the cap × `n`, else the catalog's largest `max_output` × `n`) and reserves them at the catalog's dearest reachable rates, as for any unlisted model: strict holds both, so a dollar or token budget the hold doesn't fit refuses it. Its `estimated_cost` (`Costed::estimated_cost`), what settlement counts when usage is unknown, is **$0**. |
| Body | A hosted provider's body is sent as is, as for its listed models. |
| Settlement | Metered from the response as usual. Complete and certain: the real tokens, $0, `completed`, flagged `unpriced`, `usage_detail` `"unpriced": true`. Uncertain or cut short: the larger of the estimated and known tokens, $0, flagged `unpriced` and `counted_estimate`. Token counters move by the real tokens; the dollar hold is released (`final − held`), so dollar budgets gate each request at admission but never accumulate its spend until back-priced. If the response names a model the book prices (an alias), it is priced and counted as usual, without `exceeded_estimate` (a $0 estimate is no estimate). Every $0 settle with tokens on such a ticket is flagged `unpriced`, whichever path produced it. |
| Metrics | `model="other"` (a name no provider lists is never a label), `provider` the forwarding provider, spend 0, tokens real; `garmr_unpriced_requests_total{provider}` counts each settled `unpriced`. At startup a forwarding provider is logged with a warning that such models are settled at $0, and a second one when a config-priced forwarder's `default_model` is cheaper than a model it lists (`Provider::default_undercuts_listed`). |
| Headers | The `x-garmr-budget-*` headers, as for any request. |

This is the one deliberate exception to "never $0": every such entry is flagged `unpriced`, so milestone 16 can price it once the model has a price, and no other path writes an unflagged $0 for a model nothing priced.

Not priced yet: Batch (its own API), 12-hour cache writes (Responses API only), and the 10% uplift for regional processing, which a response doesn't report.

### The OpenAI Chat estimate

Before a Chat Completions request is sent, `provider::openai::facts` reads its body in one streaming pass that keeps no prompt text, and `budget::estimate::cost_chat` sizes it. Every part aims to be an upper bound:

| Part | Rule |
|---|---|
| The model | The exact name sent, used for routing, limits and the reservation. A name that isn't a valid model name of at most 128 bytes has no exact form and is sized as unlisted; its label (cut at 128 bytes) is for logs only, never for routing or pricing. |
| Input | The body's bytes ÷ 3, rounded up, at most the model's context window, counted once (choices share the prompt). Any content part but `text` or `refusal` (an image, audio, a file, a video, embeddings, or a type Garmr doesn't know), a part with no `type` and any field but `text`, or an earlier audio response referred to by ID makes it the whole context window. Only a message's `content` and `audio` are read, so a tool schema or response format naming `file` is not content. Dense text (CJK, base64) can exceed bytes ÷ 3; the clamp to the window bounds it and settlement charges the real usage. |
| Output | The cap per choice, `max_completion_tokens` else `max_tokens` (the larger when both are sent, as a provider may honour either), else the model's maximum output; at most that maximum; times `n`. |
| `n` | 1 when not sent; 1 to 128, else a 400. |
| Tools | Only `function` and `custom` tools, which the client runs: no rounds. Any other type is a 400. |
| Limits and rates | The model's own, or the book's largest and dearest for an unlisted model; priced by `PriceBook::reservation` at the dearest tier Chat Completions can reach. |

A body with more than 256 top-level fields (`request body has too many top-level fields`) or more than 16 in `stream_options` is a 400: real requests have about 40, and the bound keeps the body rewrite's memory in proportion. Refused with a 400 naming the field, because Garmr can't price or bound them yet: audio output (`audio`, or `modalities` with `audio`), `web_search_options` and `prediction`. A repeated `model`, `max_tokens`, `max_completion_tokens`, `n`, `stream`, `stream_options`, `tools`, `messages`, `audio`, `modalities`, `web_search_options` or `prediction` is a 400, as is a malformed cap, `n`, `stream` or `stream_options`, and a body that isn't one JSON object. `service_tier` is passed through unchecked: the reservation already uses the dearest reachable tier, the response's tier decides the price, and the upstream refuses values it doesn't take.

Some upstreams match keys case-insensitively, the last match winning (Go's `encoding/json`, so Ollama): `{"max_tokens":1,"MAX_TOKENS":4096}` would reserve one token and generate 4,096. So a key that could be read as one of those fields, or as `stream_options.include_usage` or a tool's `type`, is a 400 (`request body spells a known field in another case`). The rule is wider than Unicode case folding: the same length in characters, each the same ASCII letter in any case or any non-ASCII character (the Kelvin sign `K` folds to `k`). Inside a message, such a spelling of `type`, `content` or `audio` counts as input from outside the body instead of being refused.

`/v1/messages` follows the same rule (`provider::anthropic::facts`): another spelling of `model`, `max_tokens`, `tools`, `mcp_servers` or `container`, or of a tool's `type` or `max_uses`, is the same 400. Elsewhere (content, and any other value the facts search, such as a structured-output schema), another spelling of `type` or `file_id` counts as input from outside the body, sizing the estimate at the whole context window rather than refusing, and another spelling of `input` is searched like any other field (only an exact `input`, a tool call's own arguments, is skipped).

### The OpenAI Chat body rewrite

After admission, `provider::openai::rewrite` makes the only change Garmr makes to a Chat Completions body. A `ChatRewrite` is built only from the request's `ChatFacts` and its provider (`ChatRewrite::for_provider`), so it never runs on a body the facts didn't accept. It changes at most three things:

| Change | When | Rule |
|---|---|---|
| `stream_options.include_usage = true` | `stream` is true and the provider's `stream_usage` is `inject` | Overrides a client `false` or `null`; other `stream_options` keys keep their place; added last when missing. A request that isn't streamed never gains `stream_options` (vLLM refuses it), and `always_sent` changes nothing. So a stream reports usage, or ends uncertain and is charged its estimate. |
| `max_tokens` set, `max_completion_tokens` removed | The provider is priced in its config (`[providers.models]`, `default_model`: self-hosted, such as vLLM or Ollama) | A self-hosted server may not enforce the configured maximum (vLLM defaults to the rest of the context window; Ollama ignores `max_completion_tokens`), so Garmr sends it. `max_tokens` is what the reservation held per choice: the larger client cap, else the model's maximum output, at most that maximum. The maximum is the listed model's `max_output_tokens`, else `default_model`'s (`Provider::max_output`), the same limit the estimate clamps to. With neither, the rewrite fails (`RewriteError::UnknownMaximum`) rather than guess; routing only sends listed models, or forwards to a self-hosted provider that has a `default_model` (the config requires one), so that is a config gap. A catalog-priced (hosted) provider enforces its own published limits, so its caps pass through; the `ollama` quirk is refused with a catalog. Under the quirk the listed model is found as Ollama resolves names (an alias gets the listed model's cap, never the default's). |
| `model` set to the target's model | The request named an `[aliases]` entry (`ChatRewrite::with_model`) | The client's `model` is the alias, which no provider lists, so it is replaced in place by the target's model name: the first target, or the later target a fallback moves to (each attempt has its own rewrite). Any provider, hosted or self-hosted. |

Everything else is passed through. The top level is read once into an ordered list of keys and raw values (serde_json's `RawValue`, borrowed from the body). Values go out verbatim (number spellings, escapes and whitespace inside them), and key order and repeated fields Garmr doesn't read survive; top-level keys are decoded and re-escaped canonically (`"m\u006fdel"` goes out as `"model"`), and the separators between them are rewritten. The list stays small because the facts refuse a body with more than 256 top-level fields, or more than 16 in `stream_options`. A body that needs no change is the same `Bytes`, never re-serialised. Bodies over 1 MiB are rewritten on a blocking thread, as the facts are read. The rewrite checks again that the fields it sets (`model` for an alias, `stream_options`, `include_usage`, `max_tokens`, `max_completion_tokens`) appear at most once and in no other spelling, and refuses the body otherwise (`RewriteError::NotParsedBody`), so a case-insensitive upstream can never read a client's copy over the one Garmr set, even if the facts' checks change. A body holding serde_json's private raw-value key (`$serde_json::private::RawValue`) as the first key of any object, at any depth, can't be read into raw values (serde_json 1.0.157 refuses it, RUSTSEC-2026-0649); the facts skip values unread and so accept it. Whenever a rewrite will change the body, the body is parsed this way before admission (`rewrite::check_body`, in the prepare phase), so such a body is refused as the client's error (`RewriteError::ReservedKey`, a 400 with static text) before it holds anything, takes a counter's lock or writes a ledger row. A body forwarded unchanged is never read this way and goes through as sent.

## Pricing details in the record

`usage::Usage` holds the four counts every provider has (uncached input, output, cache writes and cache reads, as `input_tokens`, `output_tokens`, `cache_write_tokens` and `cache_read_tokens`) and a `detail` for what only one wire format reports. The Anthropic parsers build `UsageDetail::Anthropic(AnthropicUsage)`, which holds every field in the table below except the response model. Pricing matches on the detail, so one format's usage is never priced by another's rules. The record's log line and the ledger's columns are unchanged: `cache_write_tokens` is still logged as `cache_creation_input_tokens` and `cache_read_tokens` as `cache_read_input_tokens`.

Besides the four token meters, the parser reads what changes the price:

| Wire field | Record field | Rule |
|---|---|---|
| `usage.cache_creation.ephemeral_5m_input_tokens` / `ephemeral_1h_input_tokens` | `cache_creation_5m_input_tokens` / `cache_creation_1h_input_tokens` | Counts, like the meters. They are a breakdown of `cache_creation_input_tokens` (`Usage::cache_write_tokens`), not extra tokens. A breakdown that doesn't add up to the total sets `uncertain`. `Usage::cache_writes()` gives pricing the split, with anything unexplained at the dearer 1-hour rate. |
| `usage.server_tool_use.web_search_requests` / `web_fetch_requests` | `web_search_requests` / `web_fetch_requests` | Counts, cumulative in `message_delta`. |
| `usage.service_tier`, `usage.inference_geo`, `usage.speed` | the same names | Small enums. An unrecognised value, a wrong type, or a value that changes between events is `Unknown` and sets `uncertain`. Raw values are never stored or logged. |
| `message.model` (JSON body) or `message_start.message.model` (stream) | `response_model` | Same character rule as the requested model, but a name over 128 bytes is `invalid` rather than cut (a cut name could match a cheaper model). A different model later in the same response makes it `invalid` and sets `uncertain`. |

Also `uncertain`, because the price could otherwise come out too low:

- usage without `input_tokens` or `output_tokens` (the schema requires both), or without a valid `response_model`;
- a completed stream whose last `message_delta` doesn't report `output_tokens` (it has no `usage`, `usage` is `null`, or the count is missing or `null`), or that never sent one: `message_start`'s output count (usually 1) is provisional, and only `message_delta` carries the final one. The stream's outcome stays `completed`, but it settles `incomplete`, at the larger of the estimate and its counts;
- a nested object that is not an object (`"cache_creation": "5m"`), or that holds a non-zero count under a key Garmr doesn't know (a new server tool, say);
- a fractional count, which is rounded up.

The other counts in the event still count. Nested objects are read with purpose-built types that skip unknown keys without storing them, so a large response can't inflate into a large in-memory tree. `output_tokens_details.thinking_tokens` is not read: it is already included in `output_tokens`.

The record's `model` is the client's label. Pricing uses `response_model`.
