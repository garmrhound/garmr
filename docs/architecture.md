# Architecture

## Garmr at a glance

```mermaid
flowchart LR
    Apps["Apps and SDKs<br/>with a gateway key"]

    subgraph Garmr["Garmr"]
        direction LR
        S1["1. Identify<br/>the gateway key"]
        S2["2. Route<br/>model or alias to a provider"]
        S3["3. Admit<br/>hold the estimated cost<br/>against budgets"]
        S4["4. Send and meter<br/>tokens as they stream"]
        S5["5. Settle<br/>the exact cost"]
        S1 --> S2 --> S3 --> S4 --> S5
    end

    Providers["Providers<br/>Anthropic, OpenAI,<br/>vLLM, Ollama"]
    PG[("Postgres<br/>keys, budgets, ledger")]
    AdminAPI["Admin API"]
    Metrics["Metrics<br/>from memory"]

    Apps --> S1
    S4 <--> Providers
    S5 --> PG
    PG -. "key snapshot" .-> S1
    AdminAPI <--> PG
    Garmr -.-> Metrics
```

Apps call Garmr with a gateway key instead of a provider key. For each request Garmr identifies the key, routes the model (or an alias) to a provider, and, under the default `strict` enforcement, admits the request only if its estimated cost (output at its cap, at the dearest rates) fits every budget it falls under. It then sends the request with the operator's provider key, counts the tokens as the answer streams back, and settles the exact cost into the ledger. Postgres holds the keys, budgets and ledger; the admin API changes and reads them, and metrics are served from memory.

## Components on the request path

```mermaid
flowchart LR
    subgraph Path["The request path"]
        A["1. Authenticate"]
        F["2. Read facts"]
        R["3. Route"]
        M["4. Admit"]
        S["5. Send"]
        T["6. Meter"]
        W["7. Record and settle"]
    end

    subgraph Memory["In memory"]
        Keys["Key snapshot<br/>reloaded on change"]
        Prices["Providers and prices<br/>catalogs, aliases, overrides"]
        Spend["Spend counters<br/>a resynced copy of Postgres"]
        Outbox["Outbox<br/>metrics, log line, ledger writer"]
    end

    PG[("Postgres")]
    AdminAPI["Admin API"]

    A --> F --> R --> M --> S --> T --> W
    A -.-> Keys
    R -.-> Prices
    M -.-> Prices
    M -.-> Spend
    W --> Outbox
    M -- "strict holds" --> PG
    Outbox -- "settlements" --> PG
    PG -. "reload" .-> Keys
    PG -. "resync" .-> Spend
    AdminAPI <--> PG
```

- Authentication never reads Postgres: keys are checked against the in-memory snapshot, which is reloaded whenever the admin API changes something and on a timer.
- Admission under `strict` holds the estimated cost (output at its cap, at the dearest rates) in Postgres in one transaction, so concurrent requests are counted against each other before any is sent; the estimate sizes input at bytes ÷ 3, so dense input can pass it (see [limitations](limitations.md)), and the [audit](audit.md) measures how close a burst comes to the cap. Under `loose` it holds nothing and refuses only a budget already used up, judged from the in-memory copy while it is fresh, or while the store is down or recovering. The far zone, which lets strict admit from memory within a claimed share of a budget, is off by default.
- Settlement moves the counters by the final cost minus what was held. The ledger writer batches settlements and buffers them through a database outage; a reaper closes any hold still open after 72 hours.
- Ephemeral mode swaps Postgres for memory: the same admission rule and settlement, nothing kept across a restart, and no admin API.
- Beside the main path: the model list, the caller's budget read and the pre-flight cost estimate, which runs the steps up to admission, judges admission without holding anything, and sends nothing.

## System context

Garmr sits between developers and their LLM providers: Anthropic, and OpenAI-compatible servers (OpenAI, vLLM, Ollama). Developers hold **gateway keys** (`sk-garmr-…`); only Garmr holds the operators' **provider keys**.

```mermaid
flowchart LR
    subgraph Clients["Developers"]
        SDK["Anthropic or OpenAI SDK / curl<br/>key: sk-garmr-…"]
    end

    TLS["TLS-terminating proxy<br/>or load balancer"]

    subgraph Garmr["Garmr (one container)"]
        GW["HTTP server<br/>:8080 plain HTTP"]
        AdminAPI["Admin API<br/>:8081 loopback, plain HTTP"]
        MetricsAPI["Metrics<br/>:9464 loopback, plain HTTP<br/>GET /metrics, memory only"]
    end

    Anthropic["Anthropic API<br/>api.anthropic.com"]
    Providers["OpenAI-compatible providers<br/>OpenAI (hosted), vLLM, Ollama<br/>(openai_chat, [[providers]])"]
    PG[("Postgres<br/>keys, org/team/member,<br/>audit log")]
    Prom["Prometheus<br/>(scrapes /metrics)"]

    subgraph Operator["Operator"]
        Config["gateway.toml<br/>settings, no secrets"]
        Seed["seed file<br/>first start only"]
        Env["ANTHROPIC_API_KEY, DATABASE_URL,<br/>GARMR_ADMIN_TOKEN<br/>(environment or *_FILE)"]
        Admin["Admin (curl, scripts)<br/>Bearer admin token or admin key"]
        Logs["Log pipeline<br/>JSON lines on stdout"]
    end

    SDK -- "HTTPS<br/>x-api-key or Bearer" --> TLS
    TLS -- "HTTP" --> GW
    GW -- "HTTPS + operator key<br/>allowlisted headers only" --> Anthropic
    GW -- "HTTPS (HTTP only to loopback or<br/>allow_cleartext) + that provider's key" --> Providers
    GW <-- "key snapshot at startup,<br/>reload on NOTIFY + timer" --> PG
    Config -.->|"read at startup"| GW
    Seed -.->|"applied while no orgs"| GW
    Env -.->|"read at startup"| GW
    Admin -- "HTTP, private network" --> AdminAPI
    AdminAPI -- "changes + audit row,<br/>reads" --> PG
    GW -- "usage records<br/>+ operational logs" --> Logs
    Prom -- "GET /metrics<br/>(bearer token if set)" --> MetricsAPI
```

What crosses each boundary:

| Boundary | Allowed through |
|---|---|
| Client → Garmr | Only `POST /v1/messages`, `POST /v1/chat/completions`, `GET /v1/models`, `GET /garmr/v1/budget` and the two pre-flight cost reads (`POST /garmr/v1/estimate/messages`, `POST /garmr/v1/estimate/chat/completions`) with a valid gateway key are served; the budget endpoint and the cost reads show only the caller's own and team budgets. Garmr's accept loop serves HTTP/1.1 only, gives headers 10 s and each body 60 s, closes a connection whose client reads nothing for 30 s, and holds at most 512 connections (`[server]` keys); it has no TLS and no per-client limit, so a reverse proxy that terminates TLS and limits connections per client belongs in front (see [operations](operations.md#deployment-topology)). |
| Garmr → Anthropic | The body unchanged. Headers from an allowlist only: `accept`, `anthropic-version`, `anthropic-beta`, and `content-type: application/json` (never the client's). Plus `x-api-key` set to the operator key. Redirects are never followed. |
| Garmr → an OpenAI-compatible provider | The body unchanged, except at most three fields Garmr sets: `stream_options.include_usage` on streams (under `stream_usage = "inject"`, the default), for a self-hosted provider `max_tokens` (`max_completion_tokens` removed), and for a model alias `model` (the target's name). Headers: the client's `accept` (the only one allowlisted), `content-type: application/json` always (the client's is never forwarded), plus `Authorization: Bearer` with that provider's key, if it has one. The client's `OpenAI-Organization` and `OpenAI-Project` headers are never forwarded. Redirects are never followed. |
| Anthropic → client | Status and body unchanged, except that 401, 403 and 3xx become 502. Headers from an allowlist only: `content-type`, `content-encoding`, `retry-after`, `request-id`, `x-should-retry`, up to 16 `anthropic-ratelimit-*` of up to 256 bytes. Garmr then adds its own `x-garmr-budget-*` headers, which upstream can't set and which never describe the org's budget. Garmr's own errors add `x-should-retry` and `retry-after` where they apply. |
| Provider → client (`/v1/chat/completions`) | As above, with OpenAI's allowlist (`content-type`, `content-encoding`, `retry-after`, `x-request-id`, `x-should-retry`, up to 16 `x-ratelimit-*`). A hosted provider's error body passes through; a self-hosted one's is replaced by a static body and only its status, `retry-after`, `x-ratelimit-*` and `x-request-id` come back. Errors are in OpenAI's shape. |
| Prometheus → metrics listener | `GET /metrics` only, on its own port (`[metrics] listen_addr`), or on the gateway's with `server.single_port`. Optional bearer token (`GARMR_METRICS_TOKEN`). Counters and gauges from memory; never Postgres. Labels are provider, team and model (and `status` on `garmr_requests_total`, `reason` on refusals and fallbacks), member only if enabled. |
| Operator → admin API | Only on the admin listener, only with the admin token or an active admin key (looked up by SHA-256 in Postgres on each request). JSON bodies up to 64 KiB, unknown fields refused. Responses never include a key hash; a new key's secret only in its create response. |
| Garmr ↔ Postgres | Reads the key snapshot (hashes, ids, slugs) and listens on `garmr_control`. Applies migrations and the seed file at startup. Never touched by a request: authentication reads memory only. |
| Garmr → logs | One usage record per authenticated request, plus operational events. Never prompts, responses, keys or the database URL. |

## Modules

```mermaid
flowchart TB
    main["main.rs<br/>CLI dispatch, startup, shutdown"]
    cli["cli<br/>argument parsing,<br/>init, check, version"]
    keygen["keygen<br/>new keys + seed entry"]
    logging["logging<br/>log filter"]
    lib["lib.rs<br/>AppState, build_app"]
    config["config<br/>TOML + env → Config,<br/>[[providers]]"]
    provider["provider<br/>WireFormat, Upstream,<br/>Providers registry"]
    anthropic["provider::anthropic<br/>facts, header allowlists,<br/>JSON + SSE usage parser"]
    openai["provider::openai<br/>facts, rewrite, allowlists,<br/>error body, usage parsers"]
    reqid["request_id<br/>ID per request"]
    auth["auth<br/>key extraction, middleware"]
    identity["identity<br/>Identity, KeyStore"]
    control["control<br/>ControlSnapshot, ControlCache"]
    store["store<br/>PgStore, snapshot load,<br/>Refresher, Outage"]
    proxy["proxy<br/>/v1/messages, /v1/chat/completions,<br/>/garmr/v1/estimate/…, shared Exchange core"]
    mybudget["my_budget<br/>GET /garmr/v1/budget"]
    budget["budget<br/>estimate, BudgetGate,<br/>Admission, view, headers"]
    pricing["pricing<br/>catalog, PriceBook,<br/>books per provider"]
    metering["metering<br/>Meter, MeteredBody"]
    record["record<br/>UsageRecord, UsageSink,<br/>UsageRecorder"]
    usage["usage<br/>Usage + UsageDetail,<br/>summaries, dimensions"]
    metrics["metrics<br/>registry, MetricsSink,<br/>text exposition"]
    metricsapi["metrics_api<br/>GET /metrics"]
    error["error<br/>GatewayError"]

    main --> cli & keygen & logging & config & provider & lib & control & store & metrics & metricsapi
    cli --> config & provider & control
    provider --> config & pricing
    config -.->|WireFormat, UpstreamAuth| provider
    pricing -.->|WireFormat, is_valid| provider
    keygen --> identity
    control --> identity & metrics
    store --> control & metrics
    lib --> reqid & auth & proxy & mybudget & record & identity & provider
    auth --> identity & error
    auth -.->|AppState| lib
    proxy -.->|AppState| lib
    proxy --> metering & record & error & identity & reqid & metrics & anthropic & openai
    mybudget -.->|AppState| lib
    mybudget --> budget & identity & error
    metricsapi --> metrics & store & control
    metering --> record & usage & anthropic & openai
    anthropic --> usage & provider
    openai --> usage & error & provider
    error -.->|OpenAI body| openai
    metrics --> record & budget & pricing
    record --> usage & identity & error & reqid
    record --> budget
    budget -.->|"UsageRecord, BodyEnd: a cycle to break"| record
    proxy --> budget
    budget --> pricing & identity & error & anthropic & openai
```

Accounting modules depend in one direction, `usage ← pricing ← budget ← record ← metering ← proxy` (each arrow points at the module imported, so a module imports only modules to its left), with one exception: `budget::settle` reads `record`'s `UsageRecord` and `BodyEnd`, while `record` uses `budget`'s `Admission`, its cost headers (`Cost`, `cost_headers`) and `settle::budget_spend`. That two-way dependency is a known cycle to break, not a design choice (below). `usage` holds the provider-neutral results (`Usage`, `MessageSummary`, `StreamSummary`, `StreamOutcome`) and the pricing dimensions. Each wire format's parsing sits at its provider's edge: Anthropic's is `provider::anthropic`, which imports `usage`, `model_name` and the shared `provider` helpers (`sse`, `json`, `headers`), and is used by `budget` (the request's facts), `metering` (the usage parsers) and `proxy` (the header rules). The OpenAI Chat edge, `provider::openai`, is used the same way. It is pure parsing, with no I/O, so it is tested on byte fixtures alone. `proxy` and `metering` reach it through a `match` on the provider's `WireFormat`.

The dotted edges close the two-way dependencies between modules. All but one are deliberate. `error` renders OpenAI's body through `provider::openai::error`, which reads `GatewayError` (as the facts parsers do). `lib.rs` defines `AppState` and builds the router from `auth`, `proxy`, `my_budget`, `models` and `readiness`, while those modules take `AppState` as their axum state. `config` validates `[[providers]]` with `provider`'s enums (`WireFormat`, `StreamUsage`, `Quirks`, `UpstreamAuth`) and its cleartext rule, while the registry is built from `config`'s validated `UpstreamConfig` and `ProviderConfig`. `pricing` and `provider` form another: `pricing::catalog` checks a catalog's format and slug with `provider::WireFormat` and `is_valid`, while the registry builds each provider's `Catalog`. Cycles between modules inside one crate compile in Rust, but these are the only ones meant to be there.

Two cycles are known and not by design, and are proposed to be broken: `budget` and `record` (the dotted `budget → record` edge, above), and `admin`, `control` and `store`, which the diagram leaves out. In that ring `admin` imports `store`'s `FORBIDDEN_CHANGE_SQLSTATE`, `store` imports `control`'s `ControlCache` and `ControlSnapshot`, and `control::dev` imports `admin`'s `BudgetLimit`, while `admin::seed` builds a `ControlSnapshot` for ephemeral mode, so `admin` and `control` also import each other directly. Every other pair of modules in a default build depends one way at most, though longer rings run through the pairs above (`config` → `metrics` → `provider` → `config`, through the slugs `config` reserves for the metrics' labels). `keygen`'s tests also use `auth` and the seed parser, and `main` also uses `admin::seed` and `admin_api` (the admin listener's router, over `admin`, `control` and `pricing`); those edges, and the `admin`, `admin_api`, `money`, `period` and `policy` modules, are not shown.

| Module | Responsibility |
|---|---|
| `config` | Parses the TOML file and secrets (from the environment, or files named by `*_FILE`) into a validated `Config`, including `[[providers]]` (`config/providers.rs`): `Config.upstream` is the `anthropic` provider (from its own `[[providers]]` entry or the deprecated `[upstream]` table, never both), `Config.providers` the rest. Unknown fields, out-of-range settings and an old `[[keys]]` table are errors. Errors never echo URLs, secrets or text from the file. |
| `alias` | Names renamed in the vocabulary freeze, read in their old spelling until Garmr 1.0: `Rename` (old, new and the refusal when a document uses both), `Spellings` (which spelling one document used) and `Deprecation` (the notice). The config, the seed file and the admin API each declare both spellings and resolve them through it, so output never uses an old name. See [deprecations](deprecations.md). |
| `identity` | `Identity` (the key, its membership, and the org, team and developer, each by id and slug) and the `KeyStore` trait. |
| `control` | `ControlSnapshot`: every usable key, indexed by SHA-256, with its expiry checked on each lookup. `ControlCache` holds the current snapshot, swaps in a new one whole, and is the gateway's `KeyStore`. `control::dev`: ephemeral mode's dev identity and its snapshot (the dev key, pinned or generated, and a strict daily cap). |
| `store` | `PgStore`: pool, migrations, `load_snapshot` (keys and each org's budgets, policies and every provider's price overrides, built into a price book per provider that has a catalog), the `Refresher` that keeps the cache current, and `PgBudgetGate`, which checks the spend counters (strict: reserve in one transaction; loose: the in-memory copy while the spend resync, `store/resync.rs`, keeps it fresh, else one read). In ephemeral mode, `MemoryBudgetGate` and `MemorySink` (`store/memory.rs`) admit and settle against `SpendCounters` (`store/spend.rs`), the same in-memory counters the outage path keeps, with the same plan and `check` rule as `PgBudgetGate`. |
| `provider` | Providers as configuration: `WireFormat` (Anthropic Messages, OpenAI Chat), `Upstream` (one client per provider: fixed endpoint, key as a sensitive header, no redirects or proxy) and `Providers`, the registry in `AppState` (`anthropic()`, `get(slug)`, `route(format, model)`). Prices, overrides and spend are keyed by provider. `provider::anthropic` is the Messages edge: `facts.rs` (`RequestFacts`), `headers.rs` (the allowlists both ways and the `request-id` rule), and the usage parsers for JSON bodies (`parse.rs`, `message_summary`) and SSE streams (`sse.rs`, `SseUsageParser`), with lenient wire values in `wire.rs`. |
| `auth` | Strict key extraction rules and the middleware, in two shapes: `require_identity` (Anthropic's errors) and `require_identity_openai` (OpenAI's, on `/v1/chat/completions`). Rejected requests get a throttled warning. |
| `proxy` | `POST /v1/messages` (always `anthropic`, or a 404 when none is configured) and `POST /v1/chat/completions` (`proxy/chat.rs`: routed by the exact model name, 404 `model_not_found` otherwise; the body rewrite after admission, whose failure releases the hold). Both run the same fixed phases (`proxy/kernel.rs`, milestone 5a: pin the endpoint's own provider, read the facts, route, prepare the rewrite, admit, rewrite, send), so the two routes differ only by their `Endpoint`. The context's contract is `proxy/context.rs`: six sections (identity, facts, route, admission, usage, outcome), each written by one module and read by the modules in later phases, checked once at startup (`validate(BUILT_IN_MODULES)`: a module reading a section nobody writes before its phase stops the gateway). The read, route, admit and send phases each write one decision record (`Decision`: phase, outcome, provider slug, reason code, upstream status; never request text) as a debug event, target `garmr::decision`, in the request's span. After routing they share one core, `Exchange`: admission in its own task, the send with the provider's header allowlists and key, the status mapping, metering and the budget headers. The format's rules (allowlists, request-ID header) come from `provider::anthropic` or `provider::openai`, chosen by a `match` on the provider's `WireFormat`. |
| `budget` | Admission before send: `RequestFacts` (one parse of `model`, `max_tokens`, tool `max_uses`; parsed in `provider::anthropic::facts`, re-exported here), the estimate and its price, the `BudgetGate` trait and the `Admission` ticket (strict holds the estimate; loose holds nothing). `rules` works out the limits and policies in force from the snapshot. `view` is what the caller has left, own and team budgets only, and `headers` turns it into the `x-garmr-budget-*` headers. `AllowAll` admits everything (tests). |
| `proxy::estimate` | `POST /garmr/v1/estimate/messages` and `/chat/completions`, the pre-flight cost read: the kernel's pin, read, route and prepare phases, then `BudgetGate::preview` (the plan admission would make, judged against the spend loose admission reads; nothing held, written or recorded: the recorder's sink discards), answered as JSON with `Cache-Control: no-store`; counted only in `garmr_estimates_total`. |
| `my_budget` | `GET /garmr/v1/budget`, stable within `v1` and advisory: the caller's view as JSON, sent `Cache-Control: no-store`. `BudgetGate::remaining_in_memory` first (the resync's fresh copy, or ephemeral memory), with `as_of` when that spend was read; otherwise `BudgetGate::remaining`, of which at most a quarter of the database pool run at once (four at most); more get a retryable 503. |
| `metrics` | Counters and gauges Garmr keeps while it runs (`registry`), the sink that counts finished requests (`sink`, wrapping the usage sink), and the Prometheus text format (`exposition`). Bounded label sets. Served only when `[metrics]` is configured. |
| `metrics_api` | The metrics listener: `GET /metrics`, optional bearer token, memory only. |
| `metering` | Picks a meter from the upstream response and wraps the body so every chunk is metered on its way out. A JSON body is read whole first (`MeteredBody::read_whole`, up to 8 MiB), so its response can carry its settled cost. |
| `record` | The usage record, the sink trait, and the guard that writes exactly one record per request. |
| `usage` | What a response used, whatever format reported it: `Usage` (the four common counts, `cache_writes` and `total_tokens`) with a `UsageDetail` for what only one format reports (`Anthropic(AnthropicUsage)`: the 5m/1h cache-write split, web search and fetch counts, tier, region and speed), `MessageSummary`, `StreamSummary` and `StreamOutcome`. `dimension.rs` holds the tier, region and speed enums. The parsers that fill them are at each provider's edge (`provider::anthropic`). |
| `pricing` | The versioned price catalog and `PriceBook` (ADR 0001): costs from reported usage (matching on its `UsageDetail`), reservations at the dearest rates, org overrides. `Catalogs` (each provider's base catalog) and `PriceBooks` (one org's book per provider, in `OrgRules`). A provider without a book is refused, and unpriced requests are flagged, never free. |
| `model_name` | Cleans model names (requested and reported) into safe labels. |
| `request_id` | Gives every response an `x-garmr-request-id` and opens a tracing span with it. |
| `readiness`, `store_mode`, `banner` | `Readiness`, the flag `/readyz` reads (starting, ready, draining; it only moves forward). `StoreMode` (durable or ephemeral): in ephemeral mode a layer marks every response `x-garmr-store: ephemeral`, and the metrics listener reports `garmr_store_mode`. `Banner`: the startup lines on stderr. |
| `error` | `GatewayError`: static messages, rendered in an `ErrorShape`: Anthropic's by default, OpenAI's (`provider::openai::error`) on `/v1/chat/completions`. The retry headers are the same in both. |
| `cli`, `keygen`, `logging` | Command-line parsing and the commands besides `serve`: `init` (a starter config, never overwriting a file), `check` (loads the config, secrets, ephemeral settings and any seed file as `serve` would, with no network, and prints the routing table built from `Providers`), `version` (with the build commit from `build.rs`); key generation; and a log filter that always keeps usage records. |

## Router and middleware stack

The request passes through the layers from the outside in (`build_app` in `src/lib.rs`). Each layer can answer early, except the two that only bound the body: the body deadline and the 32 MiB limit are enforced when the handler reads the body, after authentication.

```mermaid
flowchart TB
    req(["Incoming request"]) --> storehdr
    storehdr["store_mode::mark_ephemeral<br/>(ephemeral mode only, every route)<br/>adds x-garmr-store: ephemeral to response"] --> rid
    rid["request_id::assign_request_id<br/>(every route)<br/>adds ID to extensions + tracing span<br/>adds x-garmr-request-id to response"]
    rid --> route{"Route?"}
    route -- "GET /healthz" --> health["healthz → 200 ok<br/>(no key needed)"]
    route -- "GET /readyz" --> ready["readyz → 200 ready, or 503<br/>starting / draining (no key needed)"]
    route -- "other" --> notfound["404 / 405"]
    route -- "a route under /v1 or /garmr/v1" --> deadline
    deadline["body_deadline::enforce<br/>(outermost on the API routes, clock starts at the headers)<br/>the body must arrive within server.body_deadline_ms, 60 s by default;<br/>the handler's read answers 408 past it"]
    deadline --> limit["DefaultBodyLimit<br/>32 MiB, checked as the handler reads the body → 413"]
    limit --> framing["framing::check<br/>(route layer, before the key)<br/>a declared content-length over 32 MiB → 413 at once"]
    framing -- "POST /v1/messages,<br/>GET /garmr/v1/budget,<br/>POST /garmr/v1/estimate/messages" --> authmw
    framing -- "POST /v1/chat/completions,<br/>POST /garmr/v1/estimate/chat/completions" --> openaiauth
    framing -- "GET /v1/models" --> clientauth
    authmw["auth::require_identity<br/>(route layer)<br/>401 / 400 / 503 on failure"]
    openaiauth["auth::require_identity_openai<br/>same rules, OpenAI's error shape"]
    clientauth["auth::require_identity_by_client<br/>shape chosen by anthropic-version"]
    authmw --> handler["proxy::messages<br/>owns the UsageRecorder"]
    authmw --> mybudget["my_budget::my_budget<br/>at most a quarter of the pool at once, else 503"]
    authmw --> estmsg["proxy::estimate_messages<br/>kernel phases to admission, then preview:<br/>holds, sends and records nothing"]
    openaiauth --> chathandler["proxy::chat_completions<br/>owns the UsageRecorder"]
    openaiauth --> estchat["proxy::estimate_chat_completions<br/>as above, OpenAI's error shape"]
    clientauth --> models["models::list_models"]
```

The metrics listener is a third router, with no key. Its one route is `GET /metrics`, and anything else is a 404:

```mermaid
flowchart TB
    req(["Incoming request on the metrics listener"]) --> route{"GET /metrics?"}
    route -- "no" --> notfound["404 not found"]
    route -- "yes" --> tok{"GARMR_METRICS_TOKEN set?"}
    tok -- "yes, and not matching" --> unauth["401 with WWW-Authenticate: Bearer"]
    tok -- "no token, or matching" --> render["metrics::render<br/>memory only: counters, outage state,<br/>snapshot age (never Postgres)"]
```

The admin API is a separate router (`admin_api::build_admin_app`) on its own listener, so neither router can serve the other's routes. In single-port mode (`server.single_port`), `single_port::mount` puts the admin router (everything under `/admin/`) and the metrics router (`/metrics`) in front of the gateway's, each whole, so each still checks only its own credential; any other path falls through to the gateway router:

```mermaid
flowchart TB
    req(["Incoming admin request"]) --> rid["request_id::assign_request_id<br/>(every request)"]
    rid --> bounded{"bounded<br/>(every request, matched or not)<br/>could it log in? one Bearer header holding<br/>the bootstrap token or an admin-key-shaped token"}
    bounded -- "yes" --> slot{"one of 8 in-flight slots free?"}
    slot -- "no" --> busy["503 busy, at once"]
    slot -- "yes, slot held to the end" --> timed
    bounded -- "no: takes no slot" --> timed
    timed["10 s for the whole request, body included<br/>→ else 503 unavailable"] --> route{"Route under /admin/v1?"}
    route -- "no" --> notfound["404 not_found"]
    route -- "known path, wrong method" --> notallowed["405"]
    route -- "yes" --> token["admin_api::auth::require_admin<br/>(route layer)<br/>bootstrap token: SHA-256 digest compared in constant time;<br/>admin-key-shaped: looked up in Postgres;<br/>anything else, or no match → 401"]
    token --> limit["DefaultBodyLimit<br/>64 KiB → 413"]
    limit --> extract["Body / Id / Params extractors<br/>bad JSON, unknown field, bad id or page → 400"]
    extract --> handler["handler → admin service or admin::queries<br/>AdminError → status + stable type"]
```

`bounded` (`src/admin_api/mod.rs`) wraps the whole admin router, unknown paths included. Before taking a slot it runs the same shape check `require_admin` starts with (`auth::may_log_in`), so requests that can't log in are bounded in time but take no slot, and a flood of them can't turn away a caller who can. Made-up admin-key-shaped tokens do take a slot each, since only Postgres can refuse them.

## Core types

The types keep the code's own names: `Identity` calls a member `developer`, as the schema's `developers` table does (the [glossary](glossary.md) has the public words).

```mermaid
classDiagram
    class AppState {
        +Arc~KeyStore~ keys
        +Arc~Providers~ providers
        +Arc~UsageSink~ usage_sink
        +Arc~BudgetGate~ budget
        +Arc~Metrics~ metrics
        +new(keys, upstream, budget) Result of AppState
        +from_providers(keys, providers, budget) AppState
        +with_usage_sink(sink) AppState
        +with_metrics(metrics) AppState
    }
    class Providers {
        -Option~Provider~ anthropic
        -Vec~Provider~ others
        -HashMap openai_chat of index
        -Option forward of index
        +from_config(anthropic, others) Result of Providers
        +anthropic() Option of Provider
        +get(slug) Option of Provider
        +route(format, model) Option of Provider
        +route_chat(model) Option of Routed
    }
    class Provider {
        -String slug
        -Quirks quirks
        -Option~String~ catalog
        -BTreeMap models of ModelConfig
        -Option~ModelConfig~ default_model
        -Option~Arc~Catalog~~ prices
        -UnlistedModels unlisted_models
        -Upstream upstream
    }
    class KeyStore {
        <<trait>>
        +resolve(presented_key) Result of Option of Identity
    }
    class ControlCache {
        -RwLock~Arc~ControlSnapshot~~ current
        +replace(snapshot)
    }
    class ControlSnapshot {
        -HashMap by_hash of KeyRecord
        +lookup(hash, now) Option of Identity
    }
    class Refresher {
        <<two tasks>>
        listener, reloader
    }
    class UsageSink {
        <<trait>>
        +record(UsageRecord)
    }
    class LogUsageSink
    class Outbox {
        -Vec~Arc~dyn Consumer~~ consumers
        +deliver(Completed)
    }
    class Consumer {
        <<trait>>
        +consume(Completed)
    }
    class Completed {
        +kind() RequestKind
        +record() UsageRecord
    }
    class Upstream {
        -WireFormat format
        -Client client
        -Url endpoint
        -Option~AuthHeader~ auth
    }
    class Identity {
        +Uuid key_id, membership_id
        +Uuid org_id, team_id, developer_id
        +String key_label, org, team, developer
    }
    class UsageRecorder {
        <<guard>>
        -Option~Draft~ draft
        +start(sink, request_id, identity)
        +with_model(model) UsageRecorder
        +sent_upstream() UsageRecorder
        +fail(error, upstream_status, uncertain) Response
    }
    class MeteredBody~S~ {
        -S inner
        -Option~PendingReport~ pending
    }
    class UsageRecord {
        +request_id, identity, model, alias, response_model
        +status, upstream_status
        +stream, usage, outcome, body_end
        +usage_uncertain, latency
    }

    AppState --> KeyStore
    AppState --> Providers
    Providers --> Provider
    Provider --> Upstream
    AppState --> UsageSink
    KeyStore <|.. ControlCache
    UsageSink <|.. Outbox
    Outbox --> Consumer : delivers in order
    Consumer <|.. LogUsageSink
    Consumer --> Completed : receives
    Completed --> UsageRecord
    ControlCache --> ControlSnapshot
    ControlSnapshot --> Identity
    Refresher --> ControlCache : replaces snapshot
    MeteredBody --> UsageRecorder : owns on success
    UsageRecorder --> UsageSink : writes once
    UsageSink --> UsageRecord : receives
```

## Design rules that shape the code

| Rule | Where it shows |
|---|---|
| Errors carry static text only; the real cause is logged at the call site. | `error.rs`, every `tracing::warn!` or `error!` before a `GatewayError` |
| Storage sits behind traits held as `Arc<dyn …>` in `AppState`. | `KeyStore`, `UsageSink` |
| Exactly-once side effects come from ownership: a guard holds an `Option`, each exit path `take()`s it, and `Drop` is the fallback. | `UsageRecorder`, `MeteredBody` |
| Never trust the client for accounting. | The meter is chosen from the provider's wire format and upstream's `Content-Type`; `model` is only a label |
| Allowlists, not denylists, for headers in both directions. | `provider/anthropic/headers.rs` |

## Keeping the key snapshot current

Authentication never reads the database. The gateway loads a snapshot of every usable key at startup (and refuses to start if it can't), then a `Refresher` keeps it current with two tasks that share a `Notify`:

```mermaid
sequenceDiagram
    autonumber
    participant Admin as Admin change<br/>(seed, psql, admin API)
    participant PG as Postgres
    participant L as listener task
    participant R as reloader task
    participant C as ControlCache
    participant Req as request

    L->>PG: LISTEN garmr_control (own connection)
    L->>R: reload (covers changes before LISTEN)
    Admin->>PG: COMMIT (statement trigger: pg_notify)
    PG-->>L: notice "keys"
    L->>R: reload
    R->>R: wait 50 ms for the rest of a burst
    R->>PG: SELECT usable keys (one statement)
    R->>C: replace(new snapshot)
    Req->>C: lookup(SHA-256 of key, now)
    Note over Req,C: reads memory only, so it keeps<br/>working while Postgres is down
    alt listener connection lost
        L->>PG: reconnect (1 s, doubling to 30 s,<br/>also after 5 min of silence)
        L->>R: reload (notices in between were lost)
    end
    loop every refresh_interval_secs (30)
        R->>PG: SELECT usable keys
    end
    alt a reload fails
        R->>R: warn with snapshot age, keep the last snapshot,<br/>retry after 1 s, doubling to 30 s
    end
```

- **Revocation lands within about 0.1 s** of the commit, and a test holds it under a second. A missed notice is caught by the timer, so the worst case while Postgres is reachable is `refresh_interval_secs` (30 s by default, at most 300). A failed reload is retried after 1 s, doubling to 30 s, not left to the timer. A listener silent for 5 minutes reconnects, in case its connection died without a word. Reloads run read-only, with an 8 s statement and 2 s lock timeout, at least 250 ms apart. Both tasks restart if they panic.
- **Expiry needs no reload:** each lookup compares the key's `expires_at` with the clock.
- **While Postgres is down, existing keys keep working** on the last snapshot, and a warning says how old it is. No key that is not in the snapshot can work. A key revoked during the outage works until the database is back: there is no maximum snapshot age yet. With metrics on, `garmr_snapshot_age_seconds` shows the age.

## Where milestone 2 plugs in

```mermaid
flowchart LR
    subgraph done["Done"]
        Cache["ControlCache<br/>key snapshot from Postgres"]
        Ledger["LedgerSink + writer<br/>settle real cost, batched"]
        Catalog["Price books per provider<br/>catalog + org overrides"]
        AdminSvc["Admin service + audit log,<br/>seed file"]
        Reserve["PgBudgetGate<br/>strict reserve / loose check"]
        Outage["Outage state<br/>in-memory counters + buffer + replay"]
        AdminAPI["Admin API<br/>separate port, bearer token"]
    end
    PG[("Postgres<br/>control plane + ledger")]
    KeyStoreTrait{{"KeyStore trait"}} --> Cache
    SinkTrait{{"UsageSink trait"}} --> Outbox["Outbox<br/>one completed event per request"]
    Outbox --> Ledger
    Recorder["UsageRecorder<br/>(proxy handler)"] --> Reserve
    Ledger --> Catalog
    Cache --> PG
    AdminSvc --> PG
    Reserve --> PG
    Reserve --> Outage
    Ledger --> Outage
    Ledger --> PG
    AdminAPI --> AdminSvc
    AdminAPI --> Cache
```

**Ephemeral mode** (no `DATABASE_URL`, milestone 4b) swaps the three Postgres implementations for memory, behind the same traits: the `ControlCache` holds the dev identity's snapshot (`control::dev`) or a seed loaded into memory (`Seed::snapshot`), `MemoryBudgetGate` replaces `PgBudgetGate`, and `MemorySink` (settles into the same counters) replaces `LedgerSink` as the outbox's money consumer. There is no `Refresher`, writer, outage state or admin API. See [operations](operations.md#ephemeral-mode).

The proxy, metering and parser stay as they are. The admin API reads policies in effect from the same snapshot the gateway enforces. Milestone 2a adds implementations behind the existing traits, a reservation step in the handler before the request is sent, and the admin API on its own listener. The decisions behind this are in [`adr/`](adr/README.md).
