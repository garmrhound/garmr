# Architecture

## System context

Garmr sits between developers and Anthropic. Developers hold **gateway keys** (`sk-garmr-…`); only Garmr holds the operator's **Anthropic key**.

```mermaid
flowchart LR
    subgraph Clients["Developers"]
        SDK["Anthropic SDK / curl<br/>key: sk-garmr-…"]
    end

    TLS["TLS-terminating proxy<br/>or load balancer"]

    subgraph Garmr["Garmr (one container)"]
        GW["HTTP server<br/>:8080 plain HTTP"]
    end

    Anthropic["Anthropic API<br/>api.anthropic.com"]

    subgraph Operator["Operator"]
        Config["gateway.toml<br/>key hashes + labels"]
        Env["ANTHROPIC_API_KEY<br/>(environment)"]
        Logs["Log pipeline<br/>JSON lines on stdout"]
    end

    SDK -- "HTTPS<br/>x-api-key or Bearer" --> TLS
    TLS -- "HTTP" --> GW
    GW -- "HTTPS + operator key<br/>allowlisted headers only" --> Anthropic
    Config -.->|"read at startup"| GW
    Env -.->|"read at startup"| GW
    GW -- "usage records<br/>+ operational logs" --> Logs
```

What crosses each boundary:

| Boundary | Allowed through |
|---|---|
| Client → Garmr | Any request. Only `POST /v1/messages` with a valid gateway key is forwarded. |
| Garmr → Anthropic | The body unchanged. Headers from an allowlist only: `content-type`, `accept`, `anthropic-version`, `anthropic-beta`. Plus `x-api-key` set to the operator key. Redirects are never followed. |
| Anthropic → client | Status and body unchanged, except that 401, 403 and 3xx become 502. Headers from an allowlist only: `content-type`, `content-encoding`, `retry-after`, `request-id`, `x-should-retry`, `anthropic-ratelimit-*`. |
| Garmr → logs | One usage record per authenticated request, plus operational events. Never prompts, responses or keys. |

## Modules

```mermaid
flowchart TB
    main["main.rs<br/>CLI dispatch, startup, shutdown"]
    cli["cli<br/>argument parsing"]
    keygen["keygen<br/>new keys + config entry"]
    logging["logging<br/>log filter"]
    lib["lib.rs<br/>AppState, build_app"]
    config["config<br/>TOML + env → Config"]
    reqid["request_id<br/>ID per request"]
    auth["auth<br/>key extraction, middleware"]
    identity["identity<br/>Identity, KeyStore"]
    proxy["proxy<br/>/v1/messages handler"]
    metering["metering<br/>Meter, MeteredBody"]
    record["record<br/>UsageRecord, UsageSink,<br/>UsageRecorder"]
    usage["usage<br/>JSON + SSE usage parser"]
    error["error<br/>GatewayError"]

    main --> cli & keygen & logging & config & lib & identity & proxy
    keygen --> identity
    lib --> reqid & auth & proxy & record & identity
    auth --> identity & error
    auth -.->|AppState| lib
    proxy -.->|AppState| lib
    proxy --> metering & record & config & error & identity & reqid
    metering --> record & usage
    record --> usage & identity & error & reqid
    identity --> config
```

Accounting modules depend in one direction: `usage ← record ← metering ← proxy`. `usage` is pure parsing, with no I/O and only `model_name` imported from the crate, so it is tested on byte fixtures alone.

The dotted edges are the one deliberate cycle. `lib.rs` defines `AppState` and builds the router from `auth` and `proxy`, while those two modules take `AppState` as their axum state. Cycles between modules inside one crate are normal in Rust. `keygen`'s tests also use `auth` and `config`; that is not shown.

| Module | Responsibility |
|---|---|
| `config` | Parses the TOML file and env secrets into a validated `Config`. Unknown fields, duplicate keys and bad labels are errors. Errors never echo URLs or secrets. |
| `identity` | `Identity` (key id, developer, team, org) and the `KeyStore` trait. `ConfigKeyStore` looks keys up by SHA-256 in a hash map. |
| `auth` | Strict key extraction rules and the `require_identity` middleware. Rejected requests get a throttled warning. |
| `proxy` | The `POST /v1/messages` handler: header allowlists, the fixed upstream URL, status mapping. |
| `metering` | Picks a meter from the upstream response and wraps the body so every chunk is metered on its way out. |
| `record` | The usage record, the sink trait, and the guard that writes exactly one record per request. |
| `usage` | Reads token counts, pricing details and the response model from JSON bodies (`mod.rs`) and from SSE streams, incrementally (`sse.rs`). `dimension.rs` holds the tier, region and speed enums. |
| `pricing` | The versioned price catalog and `PriceBook` (ADR 0001): costs from reported usage, reservations at the dearest rates, org overrides. Unpriced requests are flagged, never free. |
| `model_name` | Cleans model names (requested and reported) into safe labels. |
| `request_id` | Gives every response an `x-garmr-request-id` and opens a tracing span with it. |
| `error` | `GatewayError`: static messages rendered in Anthropic's error shape. |
| `cli`, `keygen`, `logging` | Command-line parsing, key generation, and a log filter that always keeps usage records. |

## Router and middleware stack

The request passes through the layers from the outside in. Each layer can answer early.

```mermaid
flowchart TB
    req(["Incoming request"]) --> rid
    rid["request_id::assign_request_id<br/>(every route)<br/>adds ID to extensions + tracing span<br/>adds x-garmr-request-id to response"]
    rid --> route{"Route?"}
    route -- "GET /healthz" --> health["healthz → 200 ok<br/>(no key needed)"]
    route -- "POST /v1/messages" --> authmw
    route -- "other" --> notfound["404 / 405"]
    authmw["auth::require_identity<br/>(route layer on /v1)<br/>401 / 400 / 503 on failure"]
    authmw --> limit["DefaultBodyLimit<br/>32 MiB"]
    limit --> handler["proxy::messages<br/>owns the UsageRecorder"]
```

## Core types

```mermaid
classDiagram
    class AppState {
        +Arc~KeyStore~ keys
        +Arc~Upstream~ upstream
        +Arc~UsageSink~ usage_sink
        +with_usage_sink(sink) AppState
    }
    class KeyStore {
        <<trait>>
        +resolve(presented_key) Result of Option of Identity
    }
    class ConfigKeyStore {
        -HashMap by_hash
    }
    class UsageSink {
        <<trait>>
        +record(UsageRecord)
    }
    class LogUsageSink
    class Upstream {
        -Client client
        -Url messages_url
        -HeaderValue api_key
    }
    class Identity {
        +String key_id
        +String developer
        +String team
        +String org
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
        +request_id, identity, model, response_model
        +status, upstream_status
        +stream, usage, outcome, body_end
        +usage_uncertain, latency
    }

    AppState --> KeyStore
    AppState --> Upstream
    AppState --> UsageSink
    KeyStore <|.. ConfigKeyStore
    UsageSink <|.. LogUsageSink
    ConfigKeyStore --> Identity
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
| Never trust the client for accounting. | The meter is chosen from upstream's `Content-Type`; `model` is only a label |
| Allowlists, not denylists, for headers in both directions. | `proxy.rs` |

## Where milestone 2 plugs in

```mermaid
flowchart LR
    subgraph today["Milestone 1"]
        CKS["ConfigKeyStore<br/>(TOML)"]
        LUS["LogUsageSink<br/>(log lines)"]
    end
    subgraph m2["Milestone 2a"]
        CacheKS["Cached KeyStore<br/>keys + identities from Postgres"]
        Ledger["Ledger sink<br/>settle cost per record"]
        Reserve["Reserve before send<br/>developer + team budgets"]
        Catalog["Price catalog<br/>built-in + org overrides"]
        Admin["Admin API<br/>separate port, audit log"]
        PG[("Postgres<br/>control plane + ledger")]
    end
    KeyStoreTrait{{"KeyStore trait"}} --> CKS
    KeyStoreTrait -.-> CacheKS
    SinkTrait{{"UsageSink trait"}} --> LUS
    SinkTrait -.-> Ledger
    Recorder["UsageRecorder<br/>(proxy handler)"] -.-> Reserve
    Ledger -.-> Catalog
    CacheKS -.-> PG
    Reserve -.-> PG
    Ledger -.-> PG
    Admin -.-> PG
```

The proxy, metering and parser stay as they are. Milestone 2a adds implementations behind the existing traits, a reservation step in the handler before the request is sent, and the admin API on its own listener. The decisions behind this are in [`adr/`](adr/README.md).
