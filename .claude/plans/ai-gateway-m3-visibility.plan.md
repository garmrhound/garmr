# Plan: Milestone 3: Developer visibility

**Source PRD**: `.claude/prds/ai-gateway.prd.md`
**Selected Milestone**: 3. Developer visibility
**Complexity**: Medium-Large (touches the admission hot path, a new public route on the gateway port, and a new listener)
**Status**: Complete (2026-11-06).

## Summary

Developers can't see what they have left, and operators can see Garmr's health only in logs. Milestone 3 adds:

- **Remaining-budget headers** on every response and on budget refusals: the tightest of the caller's own and team budgets, in dollars and tokens.
- **A "my budget" endpoint**, `GET /garmr/v1/budget`, called with the gateway key. It lists each of the caller's own and team budgets with what is left.
- **Explicit retry signals.** Budget refusals carry `x-should-retry: false`, and outage 503s carry `x-should-retry: true` and `retry-after`.
- **Prometheus metrics** on a separate loopback port: requests, refusals by reason, spend by team and model, settlement backlog, outage state and buffer, stuck settlements, and snapshot age.

The headers and the endpoint share one function, so they can't disagree. The org's budget is never shown to developers.

## Decisions (confirmed 2026-11-06 unless marked)

1. **Headers report the tightest budget**, computed per measure, because dollars and tokens can be bound by different budgets. They are measured at admission. Under strict this is after the hold, so the value errs low.
2. **Never the org's.** Org limits and the org counter never feed a header or the endpoint. When the org cap binds first, a developer can see money left and still get a 403 naming the organization. This is documented, not hidden by a misleading number.
3. **The endpoint lives on the gateway port** at `/garmr/v1/budget`, authenticated by the gateway key like `/v1/messages`.
4. **Same source rule as admission.** While the store is up, the endpoint reads Postgres (exact across instances). While it is recovering or down, it reads the in-memory counters (the only correct source then). From the readers' groundwork.
5. **Bounded endpoint.** At most 4 concurrent reads, with a short statement timeout. Past that the answer is a retryable 503, never a queue, because there is no rate limiting until milestone 7. From groundwork; the limit is a named constant.
6. **Metrics on a new optional `[metrics] listen_addr`**, default `127.0.0.1:9464`. It is not on the admin listener: there scrapes would need a full admin credential, share its 8 request slots, and fail during outages. Optional bearer token `GARMR_METRICS_TOKEN` (or `_FILE`). The handler reads only memory, never Postgres. From groundwork.
7. **Hand-written exposition format, no metrics crate.** The metric set is fixed and label values come from the snapshot and the catalog, so cardinality is bounded by construction. This keeps the dependency surface flat. Fallback if it becomes a burden: `prometheus-client` with no default features (about 3 crates). From groundwork.
8. **Labels: team and model by default**, with per-developer labels behind `[metrics] per_developer = true`. The model label is the one the provider reports, through `model_name::label()`, with models not in the catalog grouped as `other`.
9. **Header format** (proposed, change if you prefer):
   - `x-garmr-budget-remaining-usd: 41.25`: exact decimal dollars, trailing zeros trimmed, never negative.
   - `x-garmr-budget-remaining-usd-for: developer/daily`: the scope (`developer` or `team`) and period of that budget.
   - `x-garmr-budget-remaining-tokens: 1200000` and `x-garmr-budget-remaining-tokens-for: team/weekly`.
   - `x-garmr-budget-over-limit: true`, only when an `alert` policy let a request through past a limit.
   - A measure with no applicable limit sends no header.

## Scope

**In:** the headers, the endpoint, retry headers, metrics and their listener, the stuck-settlement log line and metric, snapshot age, docs, and renumbering the stale milestone references in the docs (the 2b follow-up).

**Out:** reconciliation with providers' reports (milestone 6); rate limits (milestone 7; the endpoint is bounded by a semaphore until then); dashboards and alert rules (examples in docs only); OpenTelemetry; showing the org's budget to anyone but admins (the admin API's spend view already does).

## Patterns to Mirror

| Category | Source | Pattern |
|---|---|---|
| Admission decision | `src/store/check.rs` `Check::judge`, `SpentBy::of(counters.subject(scope), period)` | The remaining calculation uses the same lookup as enforcement, so it can't drift |
| Limits for an identity | `src/budget/rules.rs` `OrgRules::limits` (org → team → developer, then daily → weekly → monthly) | Same order gives deterministic tie-breaks; filter out `BudgetScope::Org` |
| Source by store health | `src/store/gate.rs` `decide` (Postgres when up, memory when recovering or down) | The endpoint's `BudgetGate::remaining` picks its source the same way |
| Trait injection | `budget::BudgetGate`, `AllowAll`, `tests/common/gate.rs` `FakeGate` | Add `remaining` to the trait; fakes implement it |
| Exactly-once sink | `record::UsageSink`, `LogUsageSink`, `LedgerSink` (`catch_unwind`, never blocks) | `MetricsSink` wraps the usage sink the same way |
| Errors | `src/error.rs` `GatewayError` (`status()`, `error_type()`) | Add `headers()`; static text only |
| Secrets and second listener | `src/admin_api/auth.rs` `AdminToken` (digest, constant time), `config` `[admin]` overlap and loopback warning | The metrics token and `[metrics]` config mirror them |
| Gateway routes | `src/lib.rs` router with `route_layer(require_identity)` | `/garmr/v1/budget` sits inside it; unmatched paths still hit the logged 404 |
| Tests | `tests/budget_admission.rs`, `tests/overshoot/`, `tests/outage_pg/`, `tests/admin_api/logs.rs` | Real router, fake upstream, compose Postgres, log capture |

## Files to Change

| File | Action | Why |
|---|---|---|
| `src/store/check.rs` | UPDATE | `budget_view()`: remaining per non-org limit, and the tightest per measure |
| `src/budget/mod.rs` | UPDATE | `BudgetView` type; `Admission.view`; `BudgetGate::remaining`; refusal reasons |
| `src/store/gate.rs`, `src/store/outage.rs` | UPDATE | Return the spend already read (strict, loose, outage); `remaining()`; reason at each refusal site |
| `src/budget/headers.rs` | CREATE | Header names and formatting (pure) |
| `src/proxy.rs` | UPDATE | `Admission::run` returns the view; headers on success and refusal |
| `src/error.rs` | UPDATE | `GatewayError::headers()`: `x-should-retry`, `retry-after` |
| `src/my_budget.rs` | CREATE | The `/garmr/v1/budget` handler, response shape, semaphore |
| `src/lib.rs` | UPDATE | Route, metrics state in `AppState` |
| `src/metrics/{mod,exposition,registry}.rs` | CREATE | Fixed atomics plus the team-and-model map; text encoder |
| `src/metrics/sink.rs` | CREATE | `MetricsSink` (requests, latency); spend and tokens fed from `LedgerSink` |
| `src/store/{writer,backlog,refresh,ledger}.rs`, `src/control/mod.rs` | UPDATE | Counters and gauges; `loaded_at` on the snapshot; the missing replay-busy log line |
| `src/config.rs`, `src/config_tests.rs`, `src/main.rs` | UPDATE | `[metrics]`, `GARMR_METRICS_TOKEN`, a third server |
| `tests/budget_headers.rs`, `tests/my_budget.rs`, `tests/metrics.rs` | CREATE | Integration tests |
| `tests/overshoot/{cap,agent}.rs` | UPDATE | Assert `x-should-retry == "false"`, not just `!= "true"` |
| `docs/clients.md`, `docs/operations.md`, `docs/usage-accounting.md`, `docs/architecture.md`, `docs/request-flow.md`, `README.md`, `CLAUDE.md`, `docs/adr/0004-…` | UPDATE | Headers, endpoint, retry semantics, metrics, renumbered milestones |

## Tasks

Each task is test-first (RED, then GREEN) with Arrange-Act-Assert tests. 🔒 marks a task that also gets the `security-reviewer` pass. The gateway keeps working after every task.

### Task 1: The budget view (pure)
- **Action**: In `src/store/check.rs`, add `budget_view(limits, counters, spent, charge) -> BudgetView`. It computes, for each limit that isn't the org's, what is left after `charge` (clamped at 0), and the tightest per measure. `BudgetView` (in `budget`) holds the per-limit list, the tightest dollars and tokens with their scope and period, and `over_limit`.
- **Mirror**: `Check::judge`.
- **Validate**: unit tests for: dollars-only, tokens-only and both; no limits (empty view); a team default developer budget (reported as `developer`); alert mode past the cap (0, `over_limit`); ties broken team before developer and daily before monthly; an org limit tighter than every other, which changes nothing in the view (the org-privacy guard).

### Task 2: Carry the view through admission 🔒
- **Action**: Strict returns the locked spend it already read; loose returns its read; the outage path returns the memory spend. `Admission` gains `view`. `proxy::Admission::run` returns it with the recorder. `AllowAll` and `FakeGate` return an empty or test view. Rename `proxy::Admission` to avoid the clash with `budget::Admission`.
- **Mirror**: `gate.rs` `decide`, `prepare_reservation`, `check_loosely`; `outage.rs` `admit`.
- **Validate**: Postgres tests that strict, loose and outage admissions each carry the view matching the counters; no extra query (count statements in a test, or assert through the existing latency test that p50 doesn't move); the `AlreadyHeld` path gets a view too.

### Task 3: Remaining-budget headers 🔒
- **Action**: `src/budget/headers.rs` formats the view as headers (decision 9). The proxy adds them after the upstream allowlist, so a spoofed upstream `x-garmr-*` is still dropped, for streaming and non-streaming. Budget refusals (403) carry the headers for the refusing budget unless it is the org's.
- **Mirror**: `proxy.rs` `client_response_headers`; `request_id.rs` header insertion.
- **Validate**: integration tests for: headers on a 200 and on a stream (headers present before the first event); none when no limits apply; an upstream `x-garmr-budget-remaining-usd` is not passed through; a refusal by the team budget carries team headers and one by the org carries none; org numbers never appear in any header, using a test with an org cap tighter than everything else.

### Task 4: Retry signals 🔒
- **Action**: `GatewayError::headers()`. `BudgetExhausted`, `ModelNotPriced` and `Unpriceable` send `x-should-retry: false`. `BudgetUnavailable` and `AuthUnavailable` send `x-should-retry: true` and `retry-after: 1`. Upstream responses keep passing `x-should-retry` through unchanged.
- **Mirror**: `src/admin_api/error.rs` `Retry-After` on 503.
- **Validate**: unit test per variant; integration tests on the gateway; `tests/overshoot/{cap,agent}.rs` assert `== "false"`; a new pass-through test for an upstream `x-should-retry` (none exists today).

### Task 5: `GET /garmr/v1/budget` 🔒
- **Action**: `BudgetGate::remaining(&Identity, at)`. `PgBudgetGate` reads Postgres when the store is up and memory otherwise, with one unlocked read and a statement timeout. The handler is in `src/my_budget.rs`, behind a 4-permit semaphore (`busy` gives 503 with retry headers). Response: `{"as_of", "budgets": [{"scope", "period", "limit_usd_micros", "remaining_usd_micros", "limit_tokens", "remaining_tokens"}], "tightest": {...}}`, own and team only. An org missing from the snapshot gives 503, as admission does.
- **Mirror**: `src/admin/queries.rs` spend read; `lib.rs` routing; `GatewayError` shape.
- **Validate**: integration tests for: the right numbers for own and team; no org field anywhere in the JSON; a bad key gets 401; while Postgres is down it answers from memory; the semaphore turns a burst into 503 `busy`, not a stall; the endpoint and the headers agree for the same state (one test drives both); other `/garmr/...` paths still get the logged 404.

### Task 6: Metrics registry and exposition (pure)
- **Action**: `src/metrics/`: a fixed struct of atomics; a bounded map keyed by team and model (and developer when enabled), behind a lock taken only on the record path and at scrape; histograms with fixed buckets. Encoder for text format 0.0.4: `HELP`/`TYPE` once per name, `_total` counters, label escaping (`\\`, `\"`, `\n`; other control characters replaced), sorted output, trailing newline, content type `text/plain; version=0.0.4; charset=utf-8`.
- **Mirror**: `model_name::label()` for safe labels.
- **Validate**: unit tests for each escape; a golden test of the full output; a test that label values not from the snapshot or catalog become `other`; optionally `promtool check metrics` in CI if available.

### Task 7: Wire the metrics in 🔒
- **Action**:
  - `MetricsSink` around the usage sink: requests by status, team and model, plus request latency.
  - `LedgerSink` feeds settled spend and tokens.
  - Refusals counted by reason at each site: exhausted, model not priced, unpriceable, backlog, outage block, buffer full, store busy, org missing.
  - An admission-latency histogram.
  - Gauges for settle queue depth, in flight, backed up and capacity.
  - Outage health, outage duration, buffer use and buffer full.
  - Writer failures by kind, and settlements lost.
  - Replay stalled seconds for the stuck case, plus a throttled warning there; the replay-busy loop has no log line today.
  - Snapshot age, from a new `loaded_at` on `ControlSnapshot`, plus reload failures and listener reconnects.
- **Mirror**: the existing log sites the groundwork listed; `catch_unwind` in `LedgerSink`.
- **Validate**:
  - Integration tests: a request moves the right counters; a refusal moves its reason; an outage moves health and buffer; a stuck replay shows a growing stalled gauge and logs once.
  - Overshoot latency test: strict p99 still under target.
  - Log capture: no key, token or URL in metric output.

### Task 8: The metrics listener 🔒
- **Action**: `[metrics]` config: `listen_addr`, `per_developer`, and an optional token through `GARMR_METRICS_TOKEN` or `_FILE`, compared like the admin token. It may not share a port with the gateway or admin listener, and gets a warning beyond loopback. It runs as a third server with the shared shutdown. `GET /metrics` is its only route.
- **Mirror**: `[admin]` config and `admin_api::auth`; `main.rs` `serve_until_stopped`.
- **Validate**: config tests (overlap, unknown fields, bad token); the endpoint without a token, with a required token, and with a wrong token (401); it answers while Postgres is down; it isn't reachable on the gateway or admin ports.

### Task 9: Docs
- **Action**:
  - `docs/clients.md`: the headers, the endpoint, retry semantics, and that the org cap may refuse first.
  - `docs/operations.md`: a metrics section with the metric table, a scrape config, and alert examples (store down, stalled replay, snapshot older than 5 minutes, backlog backed up).
  - `docs/usage-accounting.md`: headers are admission-time estimates.
  - Request-flow and architecture diagrams.
  - README: API surface, known gaps, status.
  - CLAUDE.md module map.
  - ADR 0004: the outage metric delivered.
  - Renumber stale milestone references in `docs/` to the re-prioritised PRD.
- **Validate**: every route in the gateway router is in the README table; `rg "milestone [0-9]" docs README.md` shows only current numbers (ADRs excepted).

### Task 10: Review and checkpoint
- **Action**: `/rust-review` and `security-reviewer` in parallel. The security review checks org leakage through headers, the endpoint and metrics; endpoint abuse; metrics exposure; and header spoofing. Fix CRITICAL and HIGH, and record deferrals here. Extend `scripts/smoke-test.sh`: headers on a real response, the endpoint, a metrics scrape. Then the full validation.
- **Validate**: below.

## Validation

```bash
docker compose up -d --wait postgres
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check
ANTHROPIC_API_KEY=... scripts/smoke-test.sh   # manual, real API
```

## Risks

| Risk | Likelihood | Mitigation |
|---|---|---|
| Org spend leaks to developers through a header, the endpoint, or the choice of "tightest" | Medium | Org filtered out in one pure function; a test where the org cap is tightest asserts nothing changes; security review |
| Metrics slow the hot path (the team-and-model map lock on every record) | Medium | Lock only on the record path, off admission; sharded or read-mostly map; check with the existing overshoot latency test |
| The endpoint starves admission's Postgres pool | Medium | 4-permit semaphore, short statement timeout, `busy` instead of queueing; milestone 7 adds rate limits |
| Developers read the header as exact | Low | Documented as an admission-time estimate; strict errs low |
| Unbounded metric cardinality | Low | Label values only from the snapshot and catalog, `other` otherwise; per-developer off by default |
| A hand-written exposition gets the format wrong | Low | Golden test; escaping tests; `promtool` if available |
| Developers see money left but get refused by the org cap | Medium (by design) | The refusal names the organization; documented in `docs/clients.md` |

## Acceptance

- [x] Headers on every successful response and on budget refusals, never the org's
- [x] `GET /garmr/v1/budget` agrees with the headers and is bounded
- [x] Budget refusals send `x-should-retry: false`; outage 503s send `true` and `retry-after`
- [x] `/metrics` on its own port, reading memory only, with the listed metrics
- [x] Stuck settlements are visible (metric and log); snapshot age is visible
- [x] Coverage ≥ 80%; `cargo deny` passes with no new crates
- [x] Docs, README, CLAUDE.md updated; stale milestone numbers fixed
- [x] Reviews done; CRITICAL and HIGH fixed

## Progress (2026-11-06)

- **Task 1 done.**
  - Added `budget::BudgetView`, `Remaining` and `Tightest` (in `src/budget/view.rs`), and `Check::view`, sharing one `refuses` rule with `Check::judge`.
  - 6 unit tests. One is the org guard: an org cap tighter than everything else, plus a passed org alert limit, changes nothing in the view.
- **Task 2 done.**
  - `Check::assess` returns `Judged { over_limit, view }` from the same spend as the decision. Strict, loose from Postgres, loose from memory, and the outage path all carry it.
  - `Admission.view` is added. `FakeGate` reports its one developer budget.
  - 3 Postgres tests and 1 outage test.
- **Task 3 done.**
  - `src/budget/headers.rs` holds `view_headers` and `refusal_headers`. The proxy adds them after the upstream allowlist on success, streams and upstream errors.
  - `proxy::Admission` is renamed `AdmissionTask`.
  - 4 unit and 7 integration tests, including spoofing from upstream and no org header.
  - **Changed from the plan:** a refusal carries only `x-garmr-budget-exhausted: team/daily` (or `developer/...`), not remaining amounts. The refusal path knows which budget refused but not how much is left of it, and "nothing" is what the refusal means.
- **Task 4 done.**
  - `GatewayError::retry_headers`. `BudgetExhausted`, `ModelNotPriced` and a new `Unpriceable` variant (previously a generic 500) send `x-should-retry: false`. `BudgetUnavailable` and `AuthUnavailable` send `x-should-retry: true` and `retry-after: 1`.
  - The overshoot asserts now require `"false"`. Upstream `x-should-retry` pass-through is tested.
- **Task 5 done.**
  - `BudgetGate::remaining`. `PgBudgetGate` reads Postgres (unlocked, under the gate's timeouts) while up, and memory while recovering or down. A lost connection marks the store down and answers from memory, as admission does; busy suspects the store and gives a 503.
  - `check_for` is shared by admission and the read. `src/my_budget.rs` holds `GET /garmr/v1/budget` behind a 4-permit semaphore (503 with `x-should-retry: true`). `BudgetScope::as_str` is shared with the headers.
  - Tests: 6 HTTP, 2 Postgres, 1 outage.
  - **Changed from the plan:** the endpoint returns decimal dollars (`"limit_usd": "1000.00"`), not micro-dollars, to match the headers.
- **Task 6 done.**
  - `src/metrics/exposition.rs` holds the 0.0.4 text format: HELP and TYPE once, sorted samples, label escaping (other control characters become `?`), histograms, `NaN` and `+Inf` spellings.
  - `src/metrics/registry.rs` holds `Metrics`:
    - requests by status, team and model; spend and tokens by team and model; developer optional;
    - each labelled family capped at `MAX_SERIES` (10,000), with `other` past that;
    - `Refusal` reasons and `Event` failure counters, written at zero from the first scrape;
    - admission and request histograms;
    - poisoned locks recovered, never panics.
  - 11 unit tests. No new crates.
- **Task 7 done**, as designed below.
  - Tests: 2 `MetricsSink` unit tests (counted, spend from `budget_spend`, unknown model as `other`, record still passed on); 2 render tests; a Postgres test of refusal reasons (`org_missing`, `exhausted`, zeros present); an outage test (`garmr_store_down_total 1`, stats down).
  - **Not tested:** the stuck-replay event (`garmr_replay_busy_total` and its throttled warning). It needs a store that answers probes while one write keeps failing as busy, which the relay can't produce. Left to review.
- **Task 8 done.**
  - `[metrics]` config: `listen_addr`, default `127.0.0.1:9464`, not shared with the gateway or admin port; `per_developer`; an optional `GARMR_METRICS_TOKEN` (or `_FILE`) of at least 32 bytes.
  - `src/metrics_api.rs` holds `GET /metrics`, the optional bearer token compared as a digest through `AdminToken`, and 404 for anything else. It reads only memory.
  - `main` builds `Metrics` only when `[metrics]` is set. It attaches them to the outage state and the cache, wraps the ledger sink in `MetricsSink`, and serves a third listener under the shared shutdown, with a warning beyond loopback.
  - Tests: 6 config tests (written just after the code, so guards) and 4 listener tests, one driving a real gateway request into a scrape. The full suite passes.
- **Changed from the plan (Task 7):** the "replay stalled seconds" gauge was not built. The stuck case is `garmr_replay_busy_total` plus a throttled warning; alert on its rate.
- **Task 9 done** by a doc writer: clients, operations (metrics section, scrape config, alert rules), usage accounting, request flow and architecture diagrams, README, CLAUDE.md, ADR 0004 note, `config/gateway.example.toml`. Stale milestone numbers in `docs/` and README were renumbered (ADRs keep theirs). Updated after the review fixes (`allow_unauthenticated`, `store_error`, the pool-sized read limit, the endpoint versus header wording). The gateway 404 text now names both routes.
- **Smoke test extended:** remaining-budget headers on a real normal and streamed response, `/garmr/v1/budget`, and a metrics scrape. Compose publishes `127.0.0.1:9464` and sets `allow_unauthenticated`.
- **Smoke test passed** (manual, real API, run by the maintainer, 2026-11-06, `claude-haiku-5-5`). Every step passed:
  - Headers on both responses: `x-garmr-budget-remaining-usd: 0.999983`, $1.00 less the first request's hold.
  - Ledger: reserve and settle for both requests, 18 micro-USD spent.
  - `/garmr/v1/budget`: $0.999982 left, which is $1.00 less the 18 micro-USD settled, as expected.
  - Metrics: a scrape with 23 families, counting both 200s, store up.
  - Bad and revoked keys got 401; shutdown was clean; 2 usage records; no key or token in the log.
- **Task 10 review.** `/rust-review` and `security-reviewer` in parallel, on `src/` and `tests/`. Neither found anything CRITICAL or HIGH.
  - The security review confirmed:
    - org privacy holds in `Check::view`, `refusal_headers` and `read_remaining`'s short-cut, with no content or timing oracle;
    - no cross-tenant read;
    - no header spoofing beyond the documented `x-should-retry` pass-through;
    - metric labels can't carry secrets or attacker text, and escaping is sound;
    - nothing fails open.
  - Fixed:
    - **Unauthenticated metrics beyond loopback** (security MEDIUM): config now refuses a non-loopback `[metrics] listen_addr` without `GARMR_METRICS_TOKEN` unless `allow_unauthenticated = true`. The compose demo sets it, since compose publishes the port on loopback only. Tested.
    - **The budget endpoint could take the whole pool** (security MEDIUM): reads are capped at a quarter of `max_connections` (`my_budget::budget_reads_for`, at most 4, at least 1, `AppState::with_budget_reads`). A busy read no longer calls `suspect()`. Tested.
    - **`Failure::Broken` counted as `store_busy`** (Rust MEDIUM): a new `store_error` reason.
    - **"Never disagree" overstated** (Rust MEDIUM): `my_budget.rs` and `view.rs` now say the headers also subtract this request's strict hold.
    - **Refusal and event counters untested through real code** (Rust MEDIUM): tests now cover `model_not_priced`, `outage_block` and `buffer_full` through the gate, plus the earlier `org_missing`, `exhausted` and `store_down`.
    - **LOW:** `Cache-Control: no-store` on the endpoint; the misplaced `backlog.rs` doc comment and the inaccurate `Outage::stats` doc; enum indexes are `self as usize`, with a test that each matches its place in `ALL`.
  - **Deferred** (recorded, not fixed):
    - No test drives `replay_busy`, `listener_reconnect`, `snapshot_reload_failed`, `settlement_lost`, `ledger_write_retries` or `backlog` through real code: each needs a failure mode the test relay can't produce. Covered by the registry tests and review only.
    - `AlreadyHeld` returns an empty view (needs a bug to reach).
    - The endpoint's limit is per instance, not per key, so one key can take all of it (until rate limits, milestone 7).
    - `retry-after: 1` for every store 503, backlog included (consider jitter).
    - A team slug of literally `other` merges with the overflow series.
    - Per-request metric allocations, and spend and tokens in two maps: fine at current scale.
    - `store::writer` imports `auth::LogThrottle`: move the throttle to a neutral module.
- **Task 7 design:**
  - No global state, so tests stay isolated.
  - `Outage` already joins the gate, `LedgerSink` and the writer, so `Outage::attach_metrics(Arc<Metrics>)` (a `OnceLock`) carries refusal reasons from the gate sites:
    - `plan`: org missing, unpriceable, model not priced;
    - `decide`: exhausted, busy or broken store;
    - `during_outage`: block;
    - `outage.admit`: buffer full;
    - `admit`: backlog.
  - It also carries events: store down in `mark_down`; settlements lost in `ledger::lost`, `writer::abandoned` and `log_lost`; write retries and batch fallbacks in `writer.rs:281-310`; replay busy at `writer.rs:407-413`, plus a new throttled warning there.
  - `ControlCache::attach_metrics` carries snapshot reload failures and listener reconnects from `refresh.rs`. `ControlSnapshot` gains `loaded_at` for snapshot age.
  - `MetricsSink` wraps the usage sink. It counts requests and latency, and spend and tokens via `budget::settle::budget_spend`, the same pure function the ledger settles with. The proxy times admission in `AdmissionTask::run`.
  - Scrape-time gauges come from `Outage::stats()` (health, outage duration, buffer, backlog, settle queue, in one lock) and the snapshot age.
- **Observed, not caused by this milestone:** `settle_pg`'s two loose tests failed once in a full parallel run and passed in four later runs. One failure asserts the loose policy was in force: the policy starts at Postgres's `now()` while the test admits at the host's clock. Unconfirmed hypothesis: the Docker VM clock leads the host's by a few milliseconds. Fix later by starting the test's policies in the past.

## Answered (2026-11-06)

1. **Header format:** decimal dollars (`41.25`), as in decision 9.
2. **Org cap signal:** silent. No header ever reflects the org's budget, not even as a flag.
