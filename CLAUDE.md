# CLAUDE.md

Garmr is a lean Rust LLM gateway (axum 0.8, reqwest 0.13 with rustls, tokio). Product goals live in `.claude/prds/ai-gateway.prd.md`. The current milestone plan, including every review follow-up, lives in `.claude/plans/`.

## Commands

```sh
docker compose up -d --wait postgres          # needed by the database tests
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check
ANTHROPIC_API_KEY=... scripts/smoke-test.sh   # manual, real API, costs tokens; runs the compose stack
docker compose up -d --build                  # Postgres plus the gateway (needs ANTHROPIC_API_KEY, GARMR_ADMIN_TOKEN)
docker build -t garmr .                       # ~14 MB distroless image, non-root
```

Diagrams of the architecture, request flows, usage accounting and operations are in `docs/`. Update them in the same commit as the code they describe.

## Module map

| Module | Responsibility |
|---|---|
| `config` | TOML file plus secrets (env, or the file `<NAME>_FILE` names) → validated `Config`, including `[database]`. `deny_unknown_fields`; an old `[[keys]]` table is refused with a pointer to the seed file. `[admin]` (optional) needs `GARMR_ADMIN_TOKEN` (32+ bytes) and a port the gateway doesn't use. `[metrics]` (optional: `listen_addr`, `per_developer`) takes an optional `GARMR_METRICS_TOKEN` (32+ bytes) and a port neither of the others uses. Errors never echo URLs, secrets or file text (`toml_error::RedactedParseError`, shared with the seed). |
| `identity` | `Identity` (key, membership, org, team and developer, by UUID and slug) and the `KeyStore` trait (async, object-safe). |
| `control` | `ControlSnapshot` (usable keys by SHA-256; expiry checked per lookup; `age()` since it was loaded) and `ControlCache`, the gateway's `KeyStore`: the current snapshot behind `RwLock<Arc<…>>`, swapped whole. `ControlCache::attach_metrics` counts reload failures and listener reconnects. Authentication never reads the database. |
| `auth` | Key extraction rules (strict: no fallback between headers) and the `require_identity` middleware. |
| `proxy` | The `POST /v1/messages` handler, with header allowlists both ways and the fixed upstream URL. |
| `usage` | The SSE (`sse.rs`) and JSON (`mod.rs`) usage parser: incremental, monotonic counts, pricing dimensions as enums (`dimension.rs`), the response model; flags uncertainty. |
| `model_name` | `label()`: the one rule for turning a requested or reported model name into a safe label. |
| `metering` | `MeteredBody`: meters chunks as they stream and reports once at end or drop. |
| `record` | `UsageRecord`, the `UsageSink` trait, and the `UsageRecorder` guard (exactly one record per request). |
| `money` | `Micros`: integer micro-USD, exact `12.50` parsing, checked maths, `ceil_div` (the single round-up in pricing). |
| `period` | `Period` (daily, ISO weekly, monthly, UTC) and `PeriodStarts` for one request's start time. |
| `pricing` | The built-in catalog (`catalog/anthropic.toml`, validated at load) and `PriceBook`: `price()` from the reported model and usage, `reservation()` at the dearest rates, `limits()`. Anything it can't price is `Unpriced`, never $0. Catalog numbers come from Anthropic's pricing page, never from memory. |
| `provider` | Provider slugs (the database's `*_provider_format` CHECKs) and `ANTHROPIC`, the only provider so far. |
| `store` | `PgStore`: the Postgres pool and embedded migrations (`migrations/`, applied at startup). `PgBudgetGate` (`gate.rs`): strict locks the request's nine spend counters in key order, checks, adds the estimate and writes the `reserve` entry in one transaction (server-side timeouts; the commit is never cancelled; refusals roll back); loose reads them and refuses only a used-up budget. The org cap uses the org's policies, team budgets the stricter of org and team (teams only tighten); an org missing from the snapshot is a 503. `counters.rs`: the one way to lock a request's nine counters (create missing, lock in key order), shared by admission and settlement. `ledger.rs`: `LedgerSink` (logs, settles, `try_send`, `catch_unwind`; the gateway's `UsageSink`) and the settle write (settle entry, then counters by `final − held`). `writer.rs`: the one writer task, on a small pool of its own (`PgStore::writer_store`): takes whatever is queued (up to 100, never waiting) and writes it, one alone via `ledger.rs`, several in one transaction via `batch.rs` (multi-row inserts, each counter moved once by the sum), falling back to one by one if a batch fails; during an outage buffers, probes every second and replays in order; `finish` flushes at shutdown. `backlog.rs`: back-pressure, queued plus in-flight settlements at 75% of the queue turns new requests away with 503 (only while the store is up). `outage.rs`: `Outage`, shared by gate, sink and writer: health (up, down, recovering), the in-memory spend counters (loaded at startup, moved by every committed or buffered change) and the bounded buffer (an outage admission keeps slots for its writes). `Outage::attach_metrics` (once, from `main`) and `Outage::stats()` (one lock: health, buffer, backlog) feed the metrics. `check.rs`: one rule for whether a charge fits, against Postgres's counters or memory's. A connection failure or timeout (`is_transient`) marks the store down; `on_store_unavailable = allow` then admits from memory, flagged `during_outage`, and `block` refuses. `load_snapshot(catalog)` (keys plus each org's rules, one repeatable-read transaction; `rules.rs`); `Refresher`: a listener task on `garmr_control` (reconnects with backoff) and a reloader task (on notice, reconnect and timer; a failed reload keeps the last snapshot). Errors never echo the database URL. The schema enforces its own rules (`docs/data-model.md`); a refused change raises `FORBIDDEN_CHANGE_SQLSTATE` (`GR001`). |
| `admin` | The admin service: every control-plane change (orgs, teams, developers, memberships, keys, budgets, policies, price overrides) takes `&mut PgConnection`, runs in its own transaction or savepoint, and writes exactly one audit row from an explicit row struct (`Key` and `AdminKey` have no hash field). `admin_keys.rs`: admin service keys (`sk-garmr-admin-…`, SHA-256 at rest, revoked for good) and `find_active_admin_key`, the admin login's lookup. Database errors map to `AdminError` by SQLSTATE and constraint name. `admin::seed`: the seed file, validated before writing and applied once, atomically, as actor `seed`. `admin::queries`: reads for the admin API (lists paged by id, current spend, the audit log). |
| `admin_api` | The admin HTTP API (`/admin/v1`) on its own listener: `build_admin_app`, a route table (`routes()`, kept equal to `docs/admin-api.openapi.yaml` by a test), the bearer-token middleware (the bootstrap token as SHA-256 digests compared in constant time, else an active admin key looked up by hash; gateway keys never work; sets the request's `Actor`), `ApiError` (`{"error": {"type", "message"}}`, stable types, never database or request text), extractors whose rejections are `ApiError`s, and handlers over `admin` and `admin::queries` (paged reads, spend, audit log, admin keys). `Actor` is `Bootstrap` (audited `bootstrap-admin`) or `AdminKey` (audited `admin-key:<name>`); only `Bootstrap` may issue admin keys (403 `permission_error`), any actor may revoke one. |
| `policy` | The enforcement (`strict` default, `loose`), outage, exhaustion and unknown-model policy enums (ADR 0004). |
| `budget` | Admission before send. `view` (`BudgetView`: what the caller has left, own and team budgets only, never the org's; the tightest per measure) and `headers` (the `x-garmr-budget-*` response headers, from a view or a refusal; never from upstream). `BudgetGate::remaining` is the read behind `GET /garmr/v1/budget`. `facts` (one streaming serde pass that keeps no values: model label, `max_tokens`, server tools, and whether input comes from outside the body; repeated fields and a bad body are 400s), `estimate` (bytes ÷ 3, or the whole context window for external input, × server-tool rounds; `max_tokens`; the catalog's largest limits with `anthropic-beta`; priced by `PriceBook::reservation`), the `BudgetGate` trait (the proxy runs `admit` in its own task, owning the recorder, so a hold can't be lost if the client leaves), the `Admission` ticket (strategy, estimate, held amount, captured `PriceBook`), `AdmitError` → 403/503, `rules` (pure: each org's budget, policy and override versions; the limits and policies in force for an identity at an instant), `settle` (pure: `budget_spend`, what a finished request counts: the table in `docs/usage-accounting.md`), and `AllowAll` (admits everything; tests). Garmr enforces budgets; providers bill. Garmr enforces budgets; Anthropic bills. |
| `my_budget` | `GET /garmr/v1/budget` (gateway key): the caller's own and team budgets as JSON, decimal dollars. At most a quarter of the database pool reads at once per gateway (`budget_reads_for`, capped at `MAX_CONCURRENT_BUDGET_READS`, 4); more get a retryable 503, and a busy read never asks the writer to probe. Sent `Cache-Control: no-store`. Holds and writes nothing. |
| `metrics` | Prometheus counters and gauges. `registry.rs` (`Metrics`: fixed atomics, plus team and model maps capped at `MAX_SERIES` label sets, then `other`), `sink.rs` (`MetricsSink`, wraps the usage sink; counts requests, latency, spend and tokens), `exposition.rs` (text format 0.0.4, hand-written). `mod.rs` `render` adds the live gauges. Wired in `main`, and `AppState::with_metrics` makes the gateway count into the instance the listener serves. |
| `metrics_api` | The metrics listener: `GET /metrics` only, optional bearer token (digest, constant time, as the admin token), memory only: never Postgres. |
| `request_id`, `logging`, `cli`, `keygen`, `toml_error` | As named. `keygen` prints a seed-file `[[keys]]` entry. |
| `error` | `GatewayError`: static text in Anthropic's error shape. `retry_headers()` sends `x-should-retry: false` on budget refusals, unpriced models and `Unpriceable`, and `x-should-retry: true` with `retry-after: 1` on the store 503s. |

Accounting modules depend in one direction: `usage ← pricing ← budget ← record ← metering ← proxy`. No module imports a module to its left. `record` also uses `identity`, `error` and `request_id`, and only the `budget::Admission` type.

## Patterns to follow

- **Errors.** `GatewayError` carries only static text and renders Anthropic's error shape. Log the real cause with `tracing` at the call site, then return a variant. No `unwrap`/`expect` outside tests.
- **Storage behind traits.** `KeyStore`, `BudgetGate` and `UsageSink` are `Arc<dyn …>` in `AppState`; `AppState::new` requires a gate. Integration tests use `tests/common/gate.rs` (`allow_all()`, and `FakeGate`, one in-memory limit under either strategy). The key store is `ControlCache`; tests build one from a `ControlSnapshot` (no database). The budget sink plugs in the same way.
- **Exactly-once via ownership.** Anything that must happen once per request (usage records, budget settlement) is a guard holding an `Option<…>` that is taken on every exit path, with `Drop` as the fallback. Sinks run in `Drop`, so they must never block or panic.
- **Never trust the client for accounting.** Choose the meter from upstream's response, not the request. Treat client-supplied fields (such as `model`) as labels only. When tokens might have been spent unseen, set `usage_uncertain` rather than reporting zero.
- **Provider-neutral core.** More providers come later (Bedrock, Vertex AI, open models). Budgets, the ledger, policies, the control plane and admission stay provider-neutral; wire formats, auth, model IDs and price dimensions stay at the Anthropic edge (`proxy`, `usage`, `budget::facts`, the catalog). Key prices, overrides and spend by (provider, model). No `Provider` trait until a second provider exists. See "Provider neutrality" in the plan.
- **Allowlists over denylists** for headers crossing the gateway, in both directions.
- **Postgres.** Runtime `sqlx::query`/`query_as` with bind parameters only; no `query!` macros, so builds need no database. Every query is covered by a `#[sqlx::test]` against the compose Postgres. `DATABASE_URL` comes from `.cargo/config.toml` for local runs, or the environment. Migrations are append-only: never edit a committed one. Name every constraint, and assert the constraint name in schema tests (`tests/schema/`), not just the SQLSTATE.
- **Tests.** Write them first (RED, then GREEN), in Arrange-Act-Assert form, with descriptive names. Unit tests sit beside the code. Integration tests in `tests/` drive the real router against a fake Anthropic: `wiremock`, or `tests/common` scripted TCP servers when timing matters. Tests never call the real API.
- **Known gaps** (rate limiting, revocation or durable records, and the others) are listed in the README under "Not there yet". Keep that list true as milestones land.
- **Secrets.** Keys exist only as SHA-256 hashes, in Postgres and seed files. The Anthropic key, `DATABASE_URL` and the metrics token come only from env (or `*_FILE`), wrapped in `Secret` (redacted `Debug`). Header values holding keys are `set_sensitive`. Usage records and logs never contain prompts, responses or keys.

## Workflow

1. Plan (`/plan`)
2. TDD (`/rust-test`)
3. Run `/rust-review` and `security-reviewer` in parallel. Code touching auth, network, parsing or accounting always gets the security review.
4. Fix CRITICAL and HIGH findings. Record deferrals in the plan's "Review follow-ups".
5. Commit with conventional messages, then push.
