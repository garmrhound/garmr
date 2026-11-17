# Plan: Milestone 2a: Dollar & token budgets

**Source PRD**: `.claude/prds/ai-gateway.prd.md` (row 2a)
**Design**: ADR 0001–0004 in `docs/adr/` (accepted, not reopened here)
**Complexity**: High. This is the first persistent state, the first second listener, and the first code that decides whether a request may spend money. Most tasks get the security review.

> **Terminology.** Anthropic does all the billing; Garmr only enforces budgets. Wherever this plan says a request is **charged** (or "charge the reservation"), it means the amount is **counted against the budget** in Garmr's own ledger and counters. Nothing is billed by Garmr. How Garmr's records are checked against what Anthropic actually billed is under "Provider reconciliation" below.
**Status**: Ready. Open questions answered (see the end).

## Summary

Before forwarding each authenticated `/v1/messages` request, Garmr writes a durable **reservation** to Postgres. The reservation is the input estimate plus `max_tokens`, priced from the catalog. It is checked in one transaction against every budget that applies:
- the org cap;
- the team budget;
- the developer's override, or else the team's default per-developer budget.

Each of those is checked for every period: daily, weekly and monthly, in UTC.

When the response ends:
1. The existing `UsageRecorder` guard carries the reservation into the `UsageRecord`.
2. A new `LedgerSink` prices the real usage, using the **model Anthropic reports in the response**.
3. It hands the settlement to a background writer without blocking.

Requests whose usage is uncertain, truncated or unpriceable count the full reservation against the budget (fail closed): Anthropic probably billed something Garmr couldn't see.

Keys, budgets, policies and price overrides live in Postgres.
- They are managed through an admin API on a separate port, protected by a bootstrap token.
- Every change writes an audit row in the same transaction.
- The gateway serves keys from an in-memory snapshot, kept current by `LISTEN/NOTIFY` plus a periodic refresh. Authentication therefore never touches the database on the request path, and never fails open.
- `docker compose up` starts Garmr and Postgres. A seed file creates demo data.

## Scope

**In**
- Postgres store, embedded migrations, and the full control-plane data model from ADR 0003.
- Price catalog layer 1 (built in, versioned, effective-dated) and layer 3 (org overrides).
- A reserve-then-settle ledger: dollar and token limits, three periods, charged to the period the request started in.
- Policies, per org; a team can only tighten them (2026-11-06):
  - `on_store_unavailable`: allow | block
  - `on_budget_exhausted`: block | alert
  - `on_unknown_model`: charge_reservation | block
  - `enforcement`: strict | loose (added 2026-11-06; see "Enforcement strategies")
- Allow-mode outage path: an in-memory counter mirror, a bounded replay buffer, and a switch to block when the buffer is full.
- Admin API (REST, JSON) on its own listener, with a bootstrap token and an audit log. A seed file applied on first start.
- Compose file, docs and diagrams, README "Not there yet", and a concurrency/overshoot test.

**Out**
- 2b: single sign-on and roles, the `garmr admin` CLI, budget import.
- 2c: the UI.
- *(Note, 2026-11-17: single sign-on with roles and the UI are now planned for the commercial add-on, not this project; [ADR 0008](../../docs/adr/0008-open-source-promise-and-commercial-add-on.md).)*
- M3: remaining-budget headers, the "my budget" endpoint, Prometheus.
- M4: leases and several instances.
- Catalog layer 2 (signed and fetched).
- A cleanup job for orphaned reservations. The schema supports one later: it inserts the missing `settle` entry.
- M1 Task 11 hardening (concurrency cap, body and header timeouts). Still deferred, still listed in the README.

## Key decisions

| Decision | Choice | Why |
|---|---|---|
| Postgres client | **sqlx** (MIT OR Apache-2.0), `default-features = false`. Features: `runtime-tokio, postgres, tls-rustls-aws-lc-rs, migrate, macros, uuid, time`. Confirm the current version and MSRV in Task 1 | Pool, rustls, `PgListener` (LISTEN/NOTIFY with reconnect), embedded migrations and `#[sqlx::test]` built in. Fallback: tokio-postgres + deadpool, isolated in `store/` |
| Query style | Runtime `sqlx::query`/`query_as` with `#[derive(FromRow)]`. **No `query!` macros** | No `DATABASE_URL` at build time, no `.sqlx` offline directory, Docker build unchanged. Every query is exercised by a real-Postgres test instead |
| Migrations | `sqlx::migrate!("./migrations")`, embedded and run at startup (under a Postgres advisory lock) | Self-contained distroless binary |
| Test Postgres | Compose-provided Postgres plus `#[sqlx::test]` (a fresh database per test). **Not testcontainers** | Fewer dev dependencies for `cargo deny` to audit. Docker is already required for development (ADR 0002) |
| Time | The `time` 0.3 crate | Small, MIT/Apache, maps to `timestamptz`/`date` |
| Money | `Micros(i64)`: integer micro-USD. Rates in µUSD per million tokens (i64). Multipliers in ppm. Cost is computed in `i128` and **rounded up once per request** | Published prices are exact at this precision. Rounding always overcharges, by at most $0.000001 per request |
| Ledger shape | Append-only `ledger_entries(request_id, kind ∈ {reserve, settle})`, `UNIQUE(request_id, kind)` | Strictly append-only. Writing an entry twice is harmless. A later cleanup job just inserts the missing `settle` |
| Spend vs limits | `spend_counters` keyed by (subject, period, period_start), never by budget row | ADR 0003: changing a limit never resets spend |
| Counters in 2a | **The database is authoritative for each request**: in strict mode, one reserve transaction before send; in loose mode, one read of the counters before send and the charge written after. The in-memory mirror is used **only** during an allow-mode outage | Matches ADR 0002 |
| Enforcement strategy | **`strict`** (default) or **`loose`**, a policy set per org, which a team can only tighten, like the other three (2026-11-06) | Lets an admin trade exact caps for latency and for not blocking on large `max_tokens` |
| Key cache | `ControlSnapshot` behind `RwLock<Arc<…>>`, swapped whole on reload | No new crate |
| Exactly-once settle | The reservation ticket lives in `UsageRecorder`'s `Draft` and moves into `UsageRecord`. `ledger_entries` uniqueness is the backstop | Mirrors the existing guard and `Drop` pattern |
| `[[keys]]` in gateway.toml | **Removed**, with a friendly startup error saying keys moved to the database and the seed file. `ConfigKeyStore` stays as a test stand-in | One source of truth |

### Module layout

```
src/
  money.rs          Micros: checked ops, ceil_div, exact "12.50" parsing, Display
  period.rs         Period {Daily, Weekly (ISO, Monday), Monthly}; period_start(); PeriodStarts
  pricing/mod.rs    Catalog, ModelPrice, Override, PriceBook; price(); reservation_price(); ceiling rates
  budget/
    mod.rs          BudgetGate trait, ReserveRequest, Reservation (ticket), ReserveError, policy enums, Subject
    facts.rs        RequestFacts::parse(&body): model label, max_tokens, web_search max_uses (replaces proxy::requested_model)
    estimate.rs     input-token estimate, Estimate {input, output, web_searches}
    limits.rs       pure: which limits apply to an identity, from a snapshot
    settle.rs       pure: final_charge(), the fail-closed table
  control/mod.rs    ControlSnapshot, ControlCache (implements KeyStore; in-memory; checks expiry)
  store/
    mod.rs          PgStore: connect, migrate, load_snapshot, load_counters
    reserve.rs      PgBudgetGate: implements BudgetGate (reserve transaction + outage path)
    ledger.rs       LedgerSink (implements UsageSink: log + price + try_send), LedgerWriter task
    listener.rs     LISTEN garmr_control, plus periodic refresh
    health.rs       StoreHealth (Up | DownBuffering | DownBlocking)
  admin/
    mod.rs          admin_router, require_admin middleware
    handlers.rs     REST handlers and validated request bodies
    service.rs      mutations in transactions, each writing exactly one audit row (shared by handlers, seed, and the 2b CLI)
    seed.rs         seed TOML → service calls, applied only if there are no orgs yet
migrations/0001_control_plane.sql, 0002_ledger.sql
catalog/anthropic.toml   built-in catalog, include_str!, validated at startup and in a unit test
```

**Dependencies run one way**: `usage ← pricing ← budget ← record ← metering ← proxy`.
- `control`, `store` and `admin` sit outside this chain.
- `record` imports only the `budget::Reservation` data type.
- `store` implements `KeyStore`, `BudgetGate` and `UsageSink`.
- `proxy` knows only the `BudgetGate` trait.

**AppState** gains `budget: Arc<dyn BudgetGate>`.
- `AppState::new(keys, upstream, budget)` requires it, so production can't silently run unlimited.
- `budget::AllowAll` is a documented test stand-in, used by `tests/common`.
- `main` sets `LedgerSink` through `with_usage_sink`.

**The reservation step in `proxy::messages`** goes between reading the body and the upstream send:

```rust
let facts = match RequestFacts::parse(&body) { Ok(f) => f, Err(e) => return recorder.fail(e, None, false) };
let recorder = recorder.with_model(facts.model_label.clone());
let reservation = match state.budget.reserve(ReserveRequest { … }).await {
    Ok(r) => r,
    Err(e) => return recorder.fail(e.into_gateway_error(), None, false), // no ticket, nothing to settle
};
let recorder = recorder.with_reservation(reservation).sent_upstream();
```

The ticket carries the `Arc<PriceBook>` captured when the reservation was made. That gives two guarantees:
- the request is priced at the rates in effect when it started;
- `Drop` never takes a lock.

**New `GatewayError` variants** (static text only):

| Variant | Status | Error type | Message |
|---|---|---|---|
| `BudgetExhausted(scope)` | 403 | `permission_error` | From a fixed set, such as "monthly budget exhausted for this developer". SDKs don't retry a 403 |
| `BudgetUnavailable` | 503 | `api_error` | "budget service is temporarily unavailable" |
| `ModelNotPriced` | 403 | `permission_error` | "model is not in the gateway price catalog" |
| `BadRequest` | 400 | `invalid_request_error` | "request body is not valid JSON", "max_tokens is required" |

### Enforcement strategies (2026-11-06)

An admin chooses, per org, how budgets are enforced; the default is **strict**. A team can only tighten: the org cap is enforced under the org's own policies, and a team's budgets (and its requests' strategy) under the stricter of the org's and the team's settings. So loose mode must be allowed at org level; a team can then opt back into strict.

| | **strict** (default) | **loose** |
|---|---|---|
| Before forwarding | Reserve the estimate against all nine counters in one transaction. Refuse (403) if any budget can't fit it. | Read the nine counters. Refuse (403) only if a budget is already used up: `spent ≥ limit`, in dollars or tokens. Nothing is held. |
| Ledger on the request path | A `reserve` entry (the estimate), before sending. | None. The writer later inserts a `reserve` entry with amount 0 and the `settle` entry in one transaction, keeping "every settle has a reserve" and request-ID idempotency. |
| When the response ends | Settle: apply `final − reserved` to the counters. | Add `final` to the counters. |
| Usage unknown or cut short | Count `max(reservation, priced known part)` against the budget. | Count `max(estimate, priced known part)` against the budget. The estimate is computed the same way as strict mode's, but only used when real usage is missing. |
| Overshoot | Within about 5% (Task 13 target): only input under-estimates. | Unbounded in principle: everything in flight when the budget runs out still completes and counts against it. Task 13 measures it but doesn't gate on it. |
| Added latency | One write transaction. | One read. |
| Large `max_tokens` near the cap | Can be refused even if the real response would fit. | Never refused for that. |

- **Which budgets apply** is the same in both: org cap, team, then the developer override or the team's default per-developer budget, for every period. The strategy is resolved for the key's team. The first scope and period that refuses is named in the 403, as in strict mode.
- **`on_budget_exhausted = alert`** works with both: nothing is refused, and spend past the limit is flagged `over_limit`.
- **Outage (`on_store_unavailable = allow`)** works with both: the in-memory mirror is checked the same way (strict reserves in it, loose checks it), and the spend is replayed later.
- **Changing the strategy** takes effect for requests that start after the change reaches the snapshot. A request settles under the strategy it started with, carried on its ticket.
- **Schema:** a new migration (migrations are append-only) adds `policies.enforcement` (`strict` | `loose`, NULL inherits) with a named CHECK, and records each entry's strategy on `ledger_entries` (a column or a flag, decided in Task 9).

### Schema sketch

```sql
orgs(id uuid pk, slug unique, name, created_at, archived_at)
teams(id, org_id, slug, name, …, UNIQUE(org_id, slug), UNIQUE(org_id, id))
developers(id, org_id, slug, display_name, email null, …, UNIQUE(org_id, slug), UNIQUE(org_id, id))
memberships(id, org_id, team_id, developer_id, created_at, removed_at,
  UNIQUE(team_id, developer_id), FK(org_id, team_id), FK(org_id, developer_id))   -- composite FKs: no cross-org links
keys(id, membership_id, label, key_sha256 bytea UNIQUE (32 bytes), status active|revoked, expires_at, created_at, revoked_at,
  UNIQUE(membership_id, label))     -- the key's team = the membership's team, which is charged
budgets(id, org_id, scope org|team|team_default_developer|developer, team_id, membership_id,
  period daily|weekly|monthly, limit_micros null, limit_tokens null, enabled, effective_from, created_at, created_by,
  scope/target CHECKs, UNIQUE NULLS NOT DISTINCT (org_id, scope, team_id, membership_id, period, effective_from))
policies(id, org_id, team_id null, on_store_unavailable, on_budget_exhausted, on_unknown_model (null = inherit),
  effective_from, created_at, created_by)
price_overrides(id, org_id, model null (= all), version, effective_from, rates jsonb, discount_ppm, created_at, created_by)
spend_counters(subject_kind, subject_id, period, period_start date, spent_micros, spent_tokens, PK(all four keys))
ledger_entries(request_id, kind reserve|settle, at, org/team/membership/key ids, started_at, amount_micros, tokens,
  requested_model, response_model, input/output/cache_write_5m/cache_write_1h/cache_read tokens, web_search_requests,
  service_tier, catalog_version, override_version, outcome, flags text[], PK(request_id, kind))
admin_audit(id bigserial, at, actor, action, entity_kind, entity_id, before jsonb, after jsonb, request_id)
```

**Integrity rules enforced by the database:**
- A trigger rejects UPDATE and DELETE on `ledger_entries`, `admin_audit`, `budgets`, `policies` and `price_overrides`. Changes are made by adding new versions.
- `keys` and `memberships` allow changes to their status and timestamps only, and every change is audited.
- A statement-level trigger on each control table runs `pg_notify('garmr_control', table)`, so edits from the seed, the admin API and manual psql all reach the cache.
- The minimum supported Postgres version is 15 (`NULLS NOT DISTINCT`).

**The reserve transaction:**
1. Pre-check in Rust: a reservation larger than any applicable limit on its own is refused immediately.
2. Insert the `reserve` ledger entry. On a conflict, the request ID was already reserved; return the existing reservation.
3. Upsert all nine counters (three subjects × three periods) in a fixed order to avoid deadlocks. A conditional check refuses any counter that would go over its limit. In alert mode the check is skipped and the entry is flagged `over_limit`.
4. If fewer than nine counters updated, roll back and return `Exhausted` naming the first scope and period that refused.

All nine counters are always kept up to date, even where no budget exists yet, so a budget added mid-period sees the real spend. A deadlock or serialisation failure is retried once. The whole transaction has a timeout (`reserve_timeout`); a timeout goes to the outage path.

**The settle transaction** runs in the writer, in batches of up to 64:
1. Insert the `settle` entry, ignoring a duplicate.
2. If it was new, apply `final − reserved` (which may be negative) to the reservation's own period counters.
3. On failure, log it; the reservation stays charged.

### Reservation estimate

- **Parsing.** `RequestFacts::parse` makes one serde pass. It reads `model`, `max_tokens` and `tools[].{type, max_uses}`.
  - Body not JSON → 400.
  - `max_tokens` missing or not positive → 400. Anthropic requires it and would reject the request anyway.
  - Both checks happen before any reservation.
- **Output tokens.** `min(max_tokens, catalog max_output(model))`.
- **Input tokens.** `min(ceil(body_len / 3), context_window(model))`. Bytes divided by 3, not 4, because escaping, code and non-Latin text make /4 too low. An estimate that is too low is the only source of overshoot.
- **Price.** From the requested model's rates (with any org override) if it is in the catalog, otherwise from the catalog's highest rates. Each dimension is priced conservatively:
  - input at the highest of the input and cache-write rates;
  - the long-context multiplier if the estimate passes the model's threshold;
  - the largest tier, region and speed multiplier for the model;
  - web searches at `max_uses`, or the configured default of 10.

  Settlement always uses the **response** model.

### Parser changes (`usage.rs`, `metering.rs`, `record.rs`)

- **New `Usage` fields:**
  - `cache_creation_5m_input_tokens` and `cache_creation_1h_input_tokens`;
  - `web_search_requests` and `web_fetch_requests`;
  - `service_tier`, `inference_geo` and `speed`, as small enums. An unknown value becomes a flag, never a free string.
- **Uncached cache writes.** Any cache-creation tokens not covered by the 5m/1h breakdown are priced at the 1-hour rate.
- **Counting rules** stay lenient and keep the larger value. A string field that changes between events marks usage uncertain.
- **`Usage::total_tokens()`** uses saturating arithmetic.
- **The response model** is read from `message_start.message.model` and from the JSON body's `model`. It is sanitised with the existing charset rule and carried through `BodyReport` into `UsageRecord.response_model`.
- **`thinking_tokens`** is not parsed: it is already counted in `output_tokens`.

### Admin API (2a)

- **Listener.**
  - `[admin] listen_addr`, default `127.0.0.1:8081`. Without an `[admin]` section the API is off.
  - The same address as the gateway is a startup error. A non-loopback address logs a warning.
  - Its own router: 64 KiB body limit, request IDs, no CORS.
- **Login.**
  - `Authorization: Bearer <GARMR_ADMIN_TOKEN>`. The token comes from the environment as a `Secret`, at least 32 bytes.
  - Compared by SHA-256 digest in constant time, with no new crate.
  - Gateway keys are never accepted.
  - A 401 gets a throttled log line. The audit actor is `bootstrap-admin`.
- **Errors.** An `AdminError` with static text. A uniqueness clash returns 409 and a foreign-key failure returns 422. Database errors are never echoed.
- **Endpoints** under `/admin/v1`. All request bodies reject unknown fields. Every route is described in an OpenAPI spec, which the 2b CLI and MCP server build on.
  - orgs, teams, developers: create, list, update.
  - memberships: add, remove (soft).
  - keys:
    - create: a new key is returned **once**, and only its hash is stored. Alternatively, accept a `key_sha256` to migrate an existing key.
    - list (metadata only), revoke, set expiry.
  - budgets: create a version, disable, list.
  - org and team policy (including `enforcement`): set, and get the policy in effect.
  - price overrides; `GET /catalog`.
  - `GET /spend`: current counters, read-only.
  - `GET /audit`: id cursor, up to 500 per page.
- **Seed file** (`config/seed.example.toml`): applied through `service` with the actor `seed`, so it is audited, and only when there are no orgs yet.

**Shutdown.** One signal stops both servers.
- The gateway drain shortens from 8 s to 7 s. The admin API drains at the same time.
- The ledger writer then flushes for at most 2 s, which stays under `--stop-timeout 10`.
- Anything left unflushed is logged at `error` with counts.

### Config changes

```toml
[server]   listen_addr
[admin]    listen_addr = "127.0.0.1:8081"            # optional; absent = disabled
[database] max_connections, connect_timeout_secs, reserve_timeout_ms = 250, refresh_interval_secs = 30,
           outage_buffer_entries = 10000, settle_queue_entries = 4096, migrate_on_start = true, seed_file (optional)
[budget]   default_web_search_reservation = 10
```

**Secrets** come from the environment through the existing injectable `env` closure:
- `DATABASE_URL`;
- `GARMR_ADMIN_TOKEN` (required if `[admin]` is set);
- `ANTHROPIC_API_KEY`.

Each also has a `*_FILE` variant. The database URL is never displayed. A non-local database without TLS gets a warning.

## Patterns to Mirror

| Category | Source | Pattern |
|---|---|---|
| Async object-safe trait | `identity::KeyStore::resolve` (BoxFuture) | `BudgetGate::reserve` uses the same shape |
| Injected through AppState | `lib.rs` `AppState`, `with_usage_sink` | `budget: Arc<dyn BudgetGate>`, `LedgerSink` |
| Exactly-once guard | `record::UsageRecorder` / `Draft` / `Drop` | The reservation lives in `Draft` |
| Non-blocking sink | `record::UsageSink` | `LedgerSink::record`: pure pricing, `try_send`, `catch_unwind` |
| Static-text errors | `error::GatewayError` | Budget variants; `AdminError` |
| Injectable env | `config::Config::parse(src, env)` | All new secrets |
| Validation | `config` label and hash checks | Reused for the seed and admin request bodies |
| Lenient monotonic counts | `usage::RawUsage::merge_into` | The new usage fields |
| Throttled rejection logs | `auth::LogThrottle` | Admin 401s |
| Test helpers | `tests/common` | Add `tests/common/pg.rs`, and a TCP relay that can be unplugged for outage tests |

## Files to Change

| File | Action |
|---|---|
| `Cargo.toml`, `deny.toml` | UPDATE: sqlx, time, rust-version |
| `compose.yaml` | CREATE |
| `migrations/*.sql`, `catalog/anthropic.toml` | CREATE |
| `src/{money,period}.rs`, `src/pricing/`, `src/budget/`, `src/control/`, `src/store/`, `src/admin/` | CREATE |
| `src/{lib,main,proxy,record,usage,metering,identity,config,error}.rs` | UPDATE |
| `tests/common/*`, existing `tests/*.rs` | UPDATE: add `max_tokens` to request bodies; `AllowAll`; Postgres helpers |
| `tests/{budget_pg,admin_api,outage,overshoot}.rs` | CREATE |
| `Dockerfile`, `.dockerignore` | UPDATE: allowlist `migrations/` and `catalog/`; drain text |
| `config/gateway.example.toml`, `config/gateway.compose.toml`, `config/seed.example.toml` | UPDATE / CREATE |
| `docs/*.md`, new `docs/admin-api.md`, `README.md`, `CLAUDE.md`, PRD | UPDATE |
| `scripts/smoke-test.sh` | UPDATE: compose; mint a key through the admin API; check ledger rows |

## Tasks

Each task is test-first: RED, then GREEN, with Arrange-Act-Assert tests. 🔒 marks a task that needs the security review as well as `/rust-review`. The gateway keeps running after every task.

### Task 1: Dependencies, Postgres dev environment, migration runner
- **Action**:
  - Add sqlx and time, after confirming the current versions and MSRV; bump `rust-version`.
  - Add `compose.yaml` with a digest-pinned `postgres:17-alpine` and a healthcheck.
  - `store::PgStore::connect` and `migrate()`.
  - Document `DATABASE_URL` and `docker compose up -d postgres` in CLAUDE.md.
  - Record the change in dependency count (`cargo tree -e normal --prefix none | sort -u | wc -l`, before and after).
- **Mirror**: `Upstream::new`: fallible setup with a typed error that echoes nothing.
- **Validate**: `#[sqlx::test]` applies migrations and runs `SELECT 1`; `cargo deny check` passes; the Docker build still works.
- **Done (2026-11-05)**:
  - sqlx 0.9.0 (MSRV 1.94) with `tls-rustls-aws-lc-rs`, the same TLS backend reqwest already uses; time 0.3.55. `rust-version` 1.85 → 1.94, which also enabled clippy's `collapsible_if` for let-chains (one fix in `usage.rs`).
  - Dependencies: 182 → 268 crates (`-e normal`); 161 → 225 compiled into the binary (`-e normal,no-proc-macro`). Swapping `macros` for `derive` does not reduce it. `cargo deny` passes; new duplicate-version warnings only (`sha2`, `digest`, `base64`, `hashbrown`, `syn`).
  - Image unchanged at 14.3 MB: nothing calls the store yet, so sqlx is not linked in. Expect growth at Task 7.
  - `build.rs` reruns the build when `migrations/` changes. `.cargo/config.toml` sets the dev `DATABASE_URL`; `.dockerignore` keeps it out of the image.
  - The unreachable-server test takes 5 s (sqlx retries until `ACQUIRE_TIMEOUT`).
  - Review fixed: older replicas tolerate newer migrations (`ignore_missing`, expand-only rule in `migrations/README.md`); wrong-password leak test; `PgConnectOptions` Debug warning; doc comments.
  - **Review follow-ups (deferred):**
    - Task 7 🔒: reject any `sslmode` weaker than `verify-full` after parsing (this also catches `PGSSLMODE` from the environment), with a static `StoreInitError::InsecureTransport`. Allow plaintext only through an explicit config flag for local development, never inferred from the host. Support a private CA (`sslrootcert`). Test that `prefer` and a missing `sslmode` are rejected.
    - Task 7: `main` reads `DATABASE_URL` (or `DATABASE_URL_FILE`) as required, with no default. Never use `env!`/`option_env!` for it: the `.cargo/config.toml` value is for local runs only.
    - Task 7: consider `disable_statement_logging()` once queries carry sensitive SQL text.
    - Task 5: the migration test asserts `migration_count() > 0` once the first schema lands (today it passes with 0 migrations).

### Task 2: Money and periods (pure)
- **Action**: `Micros` with exact decimal parsing (at most 6 decimal places; no negatives, exponents or overflow), checked operations and rounding up. `period_start` for UTC daily, ISO-week and monthly periods.
- **Validate**: month, year and leap-year boundaries; Sunday to Monday; 23:59:59.999 vs 00:00; parsing round-trips.
- **Done (2026-11-05)**: `src/money.rs`, `src/period.rs`, 16 tests. `time` gains the `macros` feature in dev-dependencies only (for `date!`/`datetime!` in tests). Periods take `time::UtcDateTime` (the gateway clock only), which cannot panic, unlike converting an `OffsetDateTime`.
  - Review fixed: input length cap (`TooLong`); `Display` honours width; zero, large-`i128` and Unicode-digit tests.
  - **Review follow-ups (deferred):**
    - Task 4: one pricing helper (tokens × rate × multipliers → `ceil_div`) so the `i128` widening and the argument order live in one place.
    - Task 3/5: decide where `Micros` converts to and from JSON and `BIGINT` (`serde` and `sqlx` impls on `Micros`, not `.get()` at call sites). Add `is_negative`/sum helpers when the budget gate needs them, not before.
    - Task 5: `CHECK (… >= 0)` on limits, prices and reservations.
    - Task 6/12: validated constructors at the admin boundary: a price must be above $0 and at most a named maximum; a budget limit at most a named maximum (so `spent + reservation` stays far from overflow). Zero limits are allowed (they block everything).
    - Task 9: period starts come from the gateway's clock. Replicas with skewed clocks can disagree near a boundary by the skew; document this tolerance, or use the database's `now()` for both reserve and settle.

### Task 3: Usage parser extensions and response model 🔒
- **Action**: as in "Parser changes". `BodyReport` and `UsageRecord` gain `response_model`, and the log sink logs the new fields.
- **Validate**:
  - fixtures with the cache-creation breakdown and `server_tool_use`, in a real-shaped `message_start`;
  - invalid values are flagged, and the response model is sanitised;
  - the existing split-chunk tests still pass;
  - no prompt text appears in logs.
- **Done (2026-11-05)**:
  - Field names and values checked against the live API reference: `service_tier` is `standard`/`priority`/`batch`, `speed` is `standard`/`fast`. `inference_geo` is a free string in the schema; the pricing page names `global` and `us` (1.1×), so it is an enum with `Unknown` for anything else.
  - `usage.rs` split into `usage/{mod,dimension,sse}.rs` first (no behaviour change), and the model-name rule moved from `proxy` into `model_name`.
  - `Usage::from_message_json` became `MessageSummary::from_json`, which also flags invalid counts in JSON bodies (previously only streams did). `Usage::ZERO` for struct literals.
  - Review fixed (both reviewers, no CRITICAL/HIGH): uncertain when usage lacks `input_tokens`/`output_tokens` or a valid response model, when a completed stream has no `message_delta`, on any `Unknown` dimension, on a cache breakdown that disagrees with the total, on a non-zero unknown key in `cache_creation`/`server_tool_use`, and on fractional counts (rounded up). A model that changes mid-response becomes `invalid`; an overlong response model is `invalid` (`model_name::exact_label`), not cut. `Usage::cache_writes()` puts unexplained cache writes at the 1-hour rate. Lean wire types (`usage/wire.rs`) skip unknown keys without building a `serde_json::Value` tree (the 8 MiB JSON cap could otherwise inflate to ~100 MB). One `Merger` per response, with `finish()` giving the verdict.
  - **Review follow-ups (deferred):**
    - Task 4 🔒: one documented rule for dimensions. Price only from `response_model`; `invalid` or an unlisted name takes the unknown-model path. Never fall back to the requested model. (Done: see Task 4.)
    - Task 10 🔒: `usage_uncertain` means "charge the reservation, or the worst case if higher", never a cosmetic flag. A truncated stream, or a stream with no usage, is settled from the reservation (so the parser does not also mark it uncertain).
    - Task 10: `Usage` gains `Deserialize` if the ledger reads records back.

### Task 4: Built-in price catalog and pricing 🔒
- **Action**:
  - Write `catalog/anthropic.toml`. **Take the numbers from Anthropic's current pricing page or the `claude-api` skill at implementation time; never guess.**
  - `PriceBook`, `price()`, `reservation_price()`, ceiling rates.
  - An unknown model or dimension is flagged, never priced at $0.
- **Validate**:
  - hand-computed costs for each dimension;
  - rounding always goes up;
  - an override replaces a rate, and a discount applies;
  - the right version is picked by effective date;
  - an unknown model is flagged and gets the ceiling price;
  - the catalog file is internally consistent (positive rates, 1h cache write ≥ 5m ≥ input, no duplicate aliases).
- **Done (2026-11-05)**:
  - `catalog/anthropic.toml`, version `2026-11-05`, from the pricing page, models overview and the Opus 4.5 / Sonnet 4.5 model pages, read that day. 16 models still served by the Claude API (dated snapshot IDs as aliases). Retired models and Mythos Preview (no published price) are left out, so they are unpriced.
  - Pricing rules (module docs of `pricing`): price only the reported model; tier/region/speed multiply every token rate; batch 0.5×; `us` 1.1× and `fast` 2× only where the catalog lists them; Haiku 5.5 long-prompt rates over 100K prompt tokens; web search $10 per 1,000, web fetch free; unexplained cache writes at the 1h rate.
  - **Unpriced, never $0** (charged the reservation in Task 10): unknown or `invalid` model, the priority tier (no published price; a negotiated commitment), `us`/`fast` on a model without it, an `Unknown` dimension, a prompt beyond the context window, overflow. This replaces the Task 3 note's "highest multiplier" idea with ADR 0001's own rule.
  - An unreported dimension prices at its default (standard, global, standard speed): current responses always report all three.
  - Multipliers scale the rates first, rounding each up to a whole µ$/MTok (exact for every published price), so the cost stays inside `i128`; the cost is still rounded up once.
  - Overrides: a model-specific one wins over an org-wide one, never stacked; rates replace the catalog's at every prompt length; the discount applies to the whole cost, up to 99.9999%.
  - Reservation: input at the dearest input-side rate, long-prompt rates past the threshold, `us` and `fast` multipliers; an unknown model gets the dearest rates and multipliers across the whole catalog.
  - `catalog/` added to the Docker build context.
  - Review fixed (no CRITICAL/HIGH; catalog numbers independently re-checked against the pricing page, no mismatches): an unreported region or speed prices at the dearest the model offers (an omission is never billed low; models without the option are unaffected); a reservation for an unlisted model ignores overrides (settlement may land on a different one); reservations use long-prompt rates from 75% of the threshold; `reservation()` returns `Result<_, Unpriced>`; `Priced::charge_or(reservation)` for settlement; `Estimate.web_fetches`; catalog fields `pub(super)`; rates capped at $1,000/MTok; tests pin `deny_unknown_fields` through `flatten` and one model per ID.
  - **Review follow-ups (deferred):**
    - Task 8 🔒: the estimate must be an upper bound. Count the tool-use system prompt (up to ~800 tokens), web search results (billed as input; allow per `max_uses`), and the newer tokenizer (~1.3× on 4.7+), not just `body_len / 3`. Reserve with the request's own `speed`/`inference_geo` when it sets them, instead of always the dearest (avoids false denials near a limit).
    - Task 10 🔒: price settlement at the request's start time (the same `at` as the reservation), so an override or catalog change in between doesn't change the price. Use `Priced::charge_or`. If the settled amount exceeds the reservation, the overrun is still recorded (not lost).
    - Task 10: `inference_geo` values other than `global`/`us` (e.g. a future `not_available` on models without the option) are `Unknown`, so charged the reservation: safe but costly; map them if Anthropic documents one.
    - Task 6/12: an override may make a model nearly free ($0.000001/MTok and 99.9999% off); admins are trusted (ADR 0003), but the admin API should confirm very large discounts.
    - Known gap (README): code execution container time is not billed by Garmr.
    - Task 10: confirm streamed responses carry `inference_geo` and `speed` in `message_start`/`message_delta`; if they don't, unreported values price at the dearest (up to 2.2× on Opus 5.5), which over-charges. An unreported tier is assumed standard (priority reports itself when it applies).
    - Task 10: a known-model reservation uses the requested model's override; settlement uses the reported model's. If they differ, the settled cost can exceed the reservation; the overrun is recorded.

### Task 5: Control-plane and ledger schema 🔒
- **Action**: migrations as sketched, including the append-only and NOTIFY triggers.
- **Validate** (`#[sqlx::test]`):
  - links across orgs, a key for a missing membership, and duplicate key hashes are all rejected;
  - UPDATE or DELETE on the append-only tables raises an error;
  - the budget scope CHECKs hold;
  - NOTIFY fires.
- **Done (2026-11-05)**:
  - `migrations/0001_control_plane.sql` (orgs, teams, developers, memberships, keys, budgets, policies, price_overrides) and `0002_ledger.sql` (spend_counters, ledger_entries, admin_audit). Diagram and rules in `docs/data-model.md`.
  - Deviations from the sketch:
    - price-override rates are five typed columns (all or none), not `jsonb`;
    - `spend_counters.subject_kind` is `org | team | membership`;
    - the ledger also records `web_fetch_requests`, `inference_geo` and `speed`.
  - Every refused change raises SQLSTATE `GR001` (`store::FORBIDDEN_CHANGE_SQLSTATE`). Task 6 maps it, plus 23505 → 409 and 23503 → 422. Constraints are named, so later migrations can replace them and errors can name the rule.
  - Beyond the sketch:
    - no row is ever deleted or truncated, including spend counters;
    - control tables change only through per-table column allow-lists;
    - a revoked key stays revoked;
    - spend-counter identity columns are frozen by an `UPDATE OF` trigger, which the hot path never fires.
  - Review fixes. No CRITICAL findings; four from security and two from the database review were rated HIGH, all fixed:
    - **A settle must match its reserve:** same org, team, membership, key and `started_at`, enforced by a trigger raising 23503 `ledger_entries_settle_matches_reserve`.
    - **Locale-independent text rule:** `garmr_is_display_text()` refuses control, invisible, bidi and line-separator characters and leading or trailing spaces. Slugs can't be UUID-shaped.
    - **Audit documents can't hold a field named like a hash,** and are capped at 16 KiB.
    - **Amounts, tokens and limits are capped at 10^15,** so no sum overflows a bigint.
    - **Reserve rows carry no settle-only fields; settles need an `outcome`.**
    - **`override_version` must name an override of the same org.**
    - The flags check is per element.
    - Effective dates and ledger times must be finite.
    - Plain CHECKs, not domains, on the ledger and audit tables, so a later rule change never rescans the ledger.
    - A second round verified these. It caught three more problems, now fixed and tested:
      - the key-hash check gave up silently on any document with a scalar before the field (now `garmr_has_hash_field()`, objects only);
      - the size cap measured compressed size (now the text length);
      - weekly and monthly counters accepted `infinity`.

      It also widened the text rule (space lookalikes, fillers, tags, private use, variation selectors).
  - **Review follow-ups (deferred):**
    - Task 7/14 🔒 **Database roles.** Triggers stop bugs, not the tables' owner. They can be dropped, or skipped with `session_replication_role = replica`. Document and test two roles:
      - a migration/owner role, used to apply migrations;
      - a runtime role with `SELECT, INSERT` on all tables, `UPDATE` only on `spend_counters` and, column-level, on the allow-listed control columns, and no `DELETE`, `TRUNCATE`, `TRIGGER`, `REFERENCES` or ownership.

      Also `REVOKE CREATE ON SCHEMA public FROM PUBLIC`. `migrate_on_start` then needs the migration credentials, or migrations are run as a separate step.
    - Task 10/14 **Counters vs ledger.** A spend counter can still be lowered by a plain UPDATE (refunds need that), and `subject_id` has no foreign key (it is polymorphic). Add a reconciliation query (counter = sum of the ledger per subject and period) with an alert. Run it in the Task 13 test.
    - Task 9 🔒 **Reserve throughput.** All requests of one org serialise on its three org counter rows: about 1,240 tps at 8 clients, 6.5 ms average, on Docker for Mac. Measure in Task 13. Options:
      - `SET LOCAL synchronous_commit = off` on the reserve transaction (loses at most the last few ms of reserves on a crash);
      - leases (M4).

      Reserve and settle must lock counters in the **same** order: `ORDER BY subject_kind, subject_id, period, period_start`. `membership < org < team` alphabetically, and settle batches must sort the same way.
    - Task 9/10 🔒 **Error classes.**
      - Only connection-class errors (08, 53, 57) and timeouts mean "store unavailable".
      - `GR001` and integrity errors (class 23) are bugs and must reject. Under `on_store_unavailable = allow` they must never admit a request unmetered.
      - The settle path updates counters (never upserts): the reserve made them, and an upsert's proposed negative row fails `spent_* >= 0`.
      - The settle trigger runs before `ON CONFLICT`, so one settle without a matching reserve (lost reserve, overflowed outage buffer) raises 23503 and rolls back its whole batch. The writer must not let it block the others: use a savepoint per row, or `INSERT … SELECT … WHERE EXISTS (matching reserve)` and handle zero rows. Dead-letter and log the offender at error. Test a batch holding one orphan.
      - In one multi-row INSERT, a reserve must come before its settle.
    - Task 7 🔒 **Snapshot loading.**
      - Read all control tables in one `REPEATABLE READ` transaction.
      - Load the version in force plus future ones, not all history.
      - Re-check `effective_from` on a timer: NOTIFY fires when a future version is inserted, not when it takes effect.
      - The listener needs a direct connection (not transaction-pooled PgBouncer), and reloads on reconnect and on a timer.
      - Debounce and cap reloads: any connected role can `NOTIFY garmr_control`.
    - Task 6/7 🔒 **Archiving and removal.**
      - `archived_at`/`removed_at` can be cleared (un-archive). That is deliberate for now; say so in ADR 0003.
      - A key is valid only if the key, membership, developer, team and org are all active (Task 7 acceptance).
      - Task 6 refuses new keys, budgets or memberships under archived or removed parents, and revokes a removed membership's keys.
    - Task 6 **Audit serialisation.** The audit service writes before/after documents from an explicit field list, never `to_jsonb(row)`. The CHECK is the backstop.
    - Task 6 **Text rule.** `garmr_is_display_text()` is a denylist by code point (control, space lookalikes, invisible, bidi, fillers, tags, private use). Combining marks are allowed (real scripts need them), so stacked "zalgo" text is possible within the length cap. The function can be replaced with `CREATE OR REPLACE` if a new character class needs blocking. Never write raw invisible characters into a migration: use `\x`, `\u` or `\U` escapes.
    - Task 12 **Escaping.** The admin API and UI escape names and emails on output: the database refuses only control and invisible characters.
    - Task 6/12 **Backdating.**
      - Budget, policy and override versions may be backdated, for example a monthly budget created mid-month from the 1st. Settled charges are never re-priced, because the ledger records them.
      - Overrides' `version` order is not tied to `effective_from` order. The admin service assigns versions.
    - Later (reporting, cleanup job) **Ledger indexes and partitioning.**
      - Add indexes such as `(org_id, started_at)` and `(started_at) WHERE kind = 'reserve'` when a reader needs them, using a `-- no-transaction` migration with `CREATE INDEX CONCURRENTLY`.
      - The ledger stays one unpartitioned table, because idempotency needs `request_id` alone to be unique. Retention or archiving is a later design.

### Task 6: Admin service layer, audit log, seed
- **Action**: `admin::service` mutations inside transactions, each writing exactly one audit row. `admin::seed`.
- **Mirror**: the raw-then-validated pattern in `config.rs`.
- **Validate**:
  - one audit row per mutation, with the right before and after;
  - a failed mutation writes no audit row;
  - key audit rows contain no hash;
  - the seed applies once, and a bad seed fails startup with a clear message;
  - changing a limit leaves spend untouched.

- **Done (2026-11-05)**:
  - `src/admin/` (`directory`, `keys`, `limits`, `audit`, `model`): every control-plane change takes `&mut PgConnection` and runs in its own transaction (a savepoint inside a caller's). It writes exactly one `admin_audit` row from an explicit row struct; `Key` has no hash field.
  - `AdminError` maps database errors:
    - 23505 → `Conflict`, 23503 → `BadReference`;
    - 23514 → `Invalid` with the constraint name, and 23502 or class 22 → `Invalid` with `not_null` or `malformed_value`;
    - 40001/40P01 → `Busy`, `GR001` → `Forbidden`;
    - anything else → `Store`.
  - `src/admin/seed/` (`raw`, `validate`, `mod`): raw then validated, as `config.rs` does. Every reference, duplicate and value is checked before writing. It is applied once, atomically, as actor `seed`, under an advisory lock, at READ COMMITTED with a 60 s lock timeout. Example: `config/seed.example.toml`.
  - `src/policy.rs` holds the policy enums. `Period::as_str`, `GeneratedKey::sha256`, and `PriceOverride::check_terms` (now also capping rates at $1,000/MTok, a Task 2 follow-up).
  - Earlier follow-ups done:
    - nothing is created under an archived or removed parent, and nothing is restored under an archived org;
    - removing a membership revokes its keys in the same audited change;
    - audit documents come from explicit fields;
    - limits are validated (zero allowed; at most $1B or 10^15 tokens).
  - Review fixes. No CRITICAL findings; the Rust and database reviews raised two HIGH each, and security found none. All HIGH and MEDIUM findings were fixed or recorded below:
    - **Re-adding a removed developer restores the same membership** (`membership.restore`): spend carries on, so leaving and rejoining can't reset a developer budget mid-period. The old keys stay revoked.
    - **Version lookups use `IS NULL` / `=`, not `IS NOT DISTINCT FROM`,** so the unique indexes answer them.
    - **A defaulted `effective_from` is `clock_timestamp()`,** so a write that waited for a lock is never shadowed by one that started later. Versions written in one transaction get distinct starts.
    - **Version writes lock their org row `FOR NO KEY UPDATE`,** so the audit `before` is exact and override version numbers never race. Every lock-then-update uses `FOR NO KEY UPDATE`, which doesn't block the ledger's foreign-key checks on keys and memberships.
    - **At most 100 active keys per membership,** so a removal's audit row (which lists the revoked keys, sorted) always fits under the 16 KiB cap.
    - **Seed parse errors keep the line and a redacted message,** never the TOML snippet, which could quote a pasted key. Seed text in errors has its control and bidi characters escaped. The all-zero example hash is refused.
    - **Empty updates are refused (`NoChange`); a no-op update writes no audit row.**
    - New tests:
      - a failed change just before the caller's commit;
      - a change whose audit insert fails rolls back;
      - a NUL character in a name.
    - A second review round verified these. It caught a lock-order inversion the key cap had introduced: key issuing locked membership then org, while developer budgets lock org then membership. Key issuing is now serialised by a per-membership advisory lock instead, and a test runs both concurrently.
      - Restores now lock the org before the team or developer, the same order as version writes. Asking to restore anything under an archived org is refused.
      - Seed parse errors keep only the text before the first quote plus the parser's "expected …" list, because values can contain quotes.
      - `shown()` escapes the schema's full character list and caps the escaped length.
      - Expired-but-unrevoked keys count towards the 100-key cap, because a removal revokes them too. Revoke them to make room.
  - **Review follow-ups (deferred):**
    - ~~Task 7 🔒 `config.rs` has the same parse-error leak~~ (done in Task 7): `ConfigError::Parse(#[from] toml::de::Error)` carries the source line in its chain. Redact it like `SeedError::Parse` when Task 7 reworks config.
    - ~~Task 7: the seed runs before the gateway or admin listener serves~~ (done in Task 7): it is one long transaction with a savepoint per change. More than 64 savepoints overflow Postgres's per-backend subtransaction cache while it runs.
    - Task 12 🔒 **Admin API.**
      - The actor comes from the server, never from the request. `ChangeContext` isn't validated beyond the audit CHECK, so an invalid actor would surface as a 422.
      - Scope every call to the caller's org once roles arrive (2b), and answer cross-org lookups with a uniform 404, so errors don't reveal other orgs' entities. Collapse `keys_sha256_unique` to a generic conflict.
      - Map `AdminError` to statuses: 404, 409 (Conflict, Inactive, Busy → 503), 422, 500. Log `Store` with `Display` only.
      - Add read/list functions.
      - Consider typed enums in the row structs, and confirming very large discounts or tiny override rates (an admin can make a model nearly free).
    - Task 12/ADR 0003: restoring an archived team, developer or org makes its unrevoked keys work again, without a row per key. Document it, or list the keys that come back in the restore's audit row.
    - Later: `admin_audit (entity_kind, entity_id, id)` index when the per-entity history endpoint lands. An `effective_from` earlier than an existing future-dated version is accepted and is shadowed by it.

### Task 7: Snapshot key store, NOTIFY and refresh, main on Postgres 🔒
- **Action**:
  - `ControlSnapshot` and `ControlCache` (implements `KeyStore`; checks status and expiry).
  - `Identity` gains UUIDs.
  - The listener does a debounced reload on NOTIFY, a reload on reconnect, and a periodic refresh.
  - Config: `[database]`, `DATABASE_URL`, `*_FILE` secrets, and the `[[keys]]` migration error.
  - main: connect, migrate, seed, load the snapshot. **Exit non-zero on failure**: never start with an unknown key set.
  - Budgets are still `AllowAll` in this task, with a startup warning saying so.
- **Validate**:
  - a revoked key is rejected within 1 s;
  - an expired key gets 401;
  - with the database down after startup, existing keys still work;
  - a missed NOTIFY is caught by the periodic refresh;
  - config tests pass;
  - the smoke test runs against compose.

- **Done (2026-11-05)**:
  - `src/control/`: `ControlSnapshot` (usable keys by SHA-256; expiry checked on every lookup) and `ControlCache` (`RwLock<Arc<…>>`, swapped whole, the old snapshot freed outside the lock), the gateway's only `KeyStore`. `ConfigKeyStore` and `KeyEntry` are gone; tests build a cache from a snapshot.
  - `Identity` carries the key, membership, org, team and developer ids, plus slugs and the key label. Usage records log `key_id` (UUID) and `key_label`.
  - `src/store/snapshot.rs`: one read-only statement (8 s statement and 2 s lock timeout) loads every active, unexpired key whose membership, team, developer and org are live.
  - `src/store/refresh.rs`: `Refresher`, two supervised tasks (restarted after a panic):
    - the listener: `LISTEN garmr_control`; reload on every notice and (re)connect; reconnect with backoff, reset only after 30 s up; reconnect after 5 min of silence (half-open connections);
    - the reloader: on request (50 ms debounce), timer, or retry; at least 250 ms apart; a failure keeps the last snapshot and retries after 1 s, doubling to 30 s.
  - Config: `[database]` (`max_connections` 4–1000, `connect_timeout_secs`, `refresh_interval_secs` 1–300, `migrate_on_start`, `seed_file`); `DATABASE_URL`; `*_FILE` for both secrets (regular file, at most 64 KiB, not both forms); `[[keys]]` refused with a pointer to the seed file; parse errors redacted through `toml_error::RedactedParseError`, now shared with the seed (the Task 6 follow-up).
  - `main`: connect, migrate, seed, load; any failure exits 1. Warns when `DATABASE_URL` reaches a remote server without a verified certificate, when no keys are usable, and that budgets aren't enforced yet. The seed runs before either listener serves (the Task 6 follow-up).
  - `keygen` prints a seed-file `[[keys]]` entry. The smoke test runs on a throwaway database in the compose Postgres and checks that a revoked key gets 401 a second later.
  - Verified with the real binary (fake upstream, nothing sent to Anthropic): a bad URL exits 1 without the password; an old `[[keys]]` config exits 1 with the move message; seed applied, then skipped on restart; a key revoked in psql got 401 after 0.07 s.
  - Review (Rust, security, database in parallel). No CRITICAL; one HIGH (Rust): a failed reload waited for the timer, up to a day. Fixed with retries, plus a test that fails without them. Also fixed: task supervision, half-open listener, backoff reset, dealloc under the write lock, refresh interval capped at 300 s, pool minimum 4, `sslmode=require` now warned about (no certificate check), `*_FILE` must be a regular file, at least 250 ms between reloads, server-side reload timeouts, docs now give the real worst case for revocation, test margins and the listener lookup.
  - A second review round verified the fixes and found two problems they introduced. Both are fixed:
    - **The listener now subscribes on a one-connection pool of its own**, outside the main pool. Dropping a listener whose connection died silently sends `UNLISTEN` first and can block for minutes, so idle reconnects could pile up held pool slots.
    - **A restarted reloader loads straight away.** A panic mid-reload would otherwise lose that request until the next tick.
  - **Review follow-ups (deferred):**
    - **Maximum snapshot age** (security, database MEDIUM): during an outage, a key revoked meanwhile works until Postgres is back. Options: an optional `max_snapshot_age` after which `resolve` answers 503 (fails closed but turns an outage into a full outage), and/or `/healthz` (or a readiness endpoint) reporting the snapshot's age. A design decision for the maintainer; M3 (observability) at the latest.
    - **Raw SQL membership removal** (security MEDIUM): the service revokes keys when it removes a membership; a hand-written `UPDATE memberships SET removed_at` doesn't, and clearing `removed_at` later revives the keys. Documented ("revoke them first"). Task 12, or a new migration: a trigger that revokes a membership's keys when `removed_at` is set.
    - Narrow notices to the tables the snapshot reads (budgets, policies and overrides also notify; Task 9 will read them, so revisit then). Statement triggers fire on zero-row updates too.
    - Warn above some key count (each reload reads every key; 130 ms at 100k keys, measured).
    - `localhost.` and `*.localhost` count as remote in the TLS warning (harmless false positive).
    - The smoke test assumes the compose Postgres on port 5432.

### Task 8: Request facts, estimate, `BudgetGate`, admission in the recorder 🔒
- **Action**: `budget::{facts, estimate}`, the `BudgetGate` trait, the new error variants, `UsageRecorder::with_admission`, `UsageRecord.admission`, and the proxy step. Add a test-only in-memory `FakeGate` that supports both strategies.
  - `BudgetGate::admit(request) -> Result<Admission, AdmitError>`. An `Admission` (the ticket) carries the strategy, the estimate, the amount held (the estimate in strict mode, zero in loose), and the `Arc<PriceBook>` captured at admission.
  - `Enforcement { Strict, Loose }` joins the policy enums in `policy.rs`.
  - **Anthropic's request ID.** The recorder keeps the upstream `request-id` response header as `UsageRecord.upstream_request_id`, validated (at most 128 characters of `[A-Za-z0-9_-]`, anything else becomes `invalid`), and the usage log line includes it. It lets a disputed request be raised with Anthropic support.
- **Validate** (wiremock):
  - strict: a request that doesn't fit gets 403 with the exact message, and **zero** upstream calls;
  - loose: a request is forwarded while the budget has any room left, even one far bigger than the room, and gets 403 with zero upstream calls once the budget is used up;
  - an unavailable store in block mode gets 503;
  - missing `max_tokens` or a non-JSON body gets 400 with no admission;
  - the ticket, with its strategy, reaches the record on every exit path;
  - the estimate is capped by the context window, and handles unknown models and `max_uses`;
  - Anthropic's `request-id` reaches the record (and a malformed one becomes `invalid`); a request that never reached Anthropic has none.

- **Done (2026-11-06)**:
  - `src/budget/`:
    - `facts`: one streaming serde pass that keeps no JSON values, whatever the body's size. It reads the model label, `max_tokens` (else 400), web search and fetch `max_uses` (summed; unset or malformed is unlimited, over 1000 is a 400), other server-side tools (any type that isn't `custom` or a client-run Anthropic tool), and whether input comes from outside the body (`file_id`, a `url`/`file` source, `mcp_servers`, `container`, or any server tool). It compares after JSON unescaping, and refuses repeated fields.
    - `estimate`: bytes ÷ 3, or the whole context window for external input; × (1 + server-tool rounds); `max_tokens` capped by the model; the catalog's largest limits when `anthropic-beta` is sent; priced by `PriceBook::reservation`.
    - The `BudgetGate` trait, the `Admission` ticket (strategy, start time, estimate, estimated cost, held amount, captured `PriceBook`; `Debug` leaves the book out), `AdmitError` → 403 `permission_error` with fixed messages (nine, naming only the period and whose budget) or 503, and `AllowAll`, which `main` uses until Task 9 (tickets say loose, holding nothing).
  - `policy::Enforcement` (strict default, loose). `[budget] default_server_tool_uses` (10).
  - Proxy: large bodies (over 1 MiB) are parsed on a blocking thread; admission runs in its own task that owns the recorder, so a client leaving mid-admission can't lose a hold (tested). Anthropic's `request-id` is validated and kept in the record and the usage log, with `enforcement`, `estimated_cost_micros` and `held_micros`.
  - `tests/common/gate.rs`: `allow_all()` and `FakeGate` (one in-memory limit under either strategy, optional delay).
  - Review (Rust and security in parallel). No CRITICAL. HIGH, all fixed:
    - estimates a client could make far too low in strict mode: file and URL sources, MCP, server-tool loops, the beta header;
    - memory blow-up from a wide `tools` array (now a streaming pass);
    - a client-triggered 500 from a huge `max_uses` (now 400);
    - a hold lost if the client left mid-admission.
  - Also fixed: repeated fields (a parser differential with Anthropic), large-body parsing off the async threads, the unpriced log level, test helper names, a `debug_assert` on double admission. The review fixes were written with their tests, not test-first.
  - A verification round on the fixes found no CRITICAL or HIGH. Fixed from it: a tool call's `input` (the client's own JSON) no longer counts as external content; each tool's `max_uses` is capped on its own, so an unlimited tool beside it can't hide a large value; nesting past 128 levels gets its own 400 message; the admission task keeps the request's tracing span.
  - **Review follow-ups (deferred):**
    - Task 9: the ticket gains what settlement needs to find its hold (the budget rows it was checked against, the resolved policies), decided with the gate. Settlement's queue-full path must not leak a hold (Task 10, already planned as "overcharge, never under-count").
    - Task 10/13: whether output is billed per server-tool round (the estimate multiplies input only); measure with a real web-search request.
    - Code execution, tool search and similar tools have no per-use price in the catalog; their time-based or per-use charges aren't counted (README "Not there yet" already lists code execution).
    - `default_server_tool_uses` can be 0; it's a policy, not a bound. Revisit a minimum with the admin API.
    - JSON nested deeper than 128 levels is a 400 ("nested too deeply", serde's limit).
    - Tool definitions aren't searched for external input; none takes a file or URL today (commented in `facts.rs`).
    - `anthropic-beta` is still forwarded as-is (allowlist deferred to M3); every catalog model already has the largest limits, so the beta rule changes nothing today.

### Task 9: Postgres reserve transaction and policies 🔒
- **Action**:
  - `budget::limits`: org cap, team, then developer override or team default; the latest `effective_from` at or before the start time; disabled versions.
  - Policy resolution, including `enforcement`: the org's (else the default) for the org cap; the stricter of the org's and the team's for the team's budgets and the request's strategy.
  - Migration `0003`: `policies.enforcement`, the strategy on `ledger_entries`, and `ledger_entries.upstream_request_id` (nullable, with a named CHECK on length and characters). For provider neutrality (see "Provider neutrality"): a `garmr_provider` domain; `provider` on `ledger_entries` and `price_overrides` (`anthropic` for existing rows), with override versions unique per (org, provider); and `ledger_entries.usage_detail jsonb` for provider-specific dimensions.
  - `PriceBook` and the catalog loader take the provider (only `anthropic` exists); the `Admission` ticket records it. The seed file and `admin::set_policy` accept `enforcement`.
  - `PgBudgetGate::admit`: strict reserves in one transaction; loose reads the nine counters and refuses only a used-up budget. Both handle alert mode and `on_unknown_model = block`.
  - main switches to `PgBudgetGate`.
- **Validate** (`#[sqlx::test]`):
  - each layer refuses on its own, and the dollar and token limits each refuse on their own, under both strategies;
  - loose admits while `spent < limit` and refuses at `spent ≥ limit`; it writes nothing on admission;
  - the team's strategy overrides the org's, and an unset one inherits; the default is strict;
  - the team default applies, and an override wins over it;
  - all three periods are enforced;
  - a repeated request ID is harmless;
  - an exhausted reservation leaves the counters unchanged;
  - alert mode lets requests through and flags them;
  - raising a limit keeps the spend;
  - 50 concurrent reservations across two teams cause no deadlock.

- **Done (2026-11-06)**:
  - Migration `0003`: `garmr_provider` domain; `provider` on `price_overrides` (one version per provider, model and start; version numbers stay per org so the ledger's reference holds) and `ledger_entries`; `enforcement` on `policies` and `ledger_entries`; settle-only `upstream_request_id` and `usage_detail jsonb` (an object, at most 4 KiB); a settle must match its reserve's provider and strategy. New columns default to `anthropic` and `strict`, what an older gateway writes, so rolling deploys work (expand only).
  - `src/provider.rs` (the slug rule, `ANTHROPIC`); the catalog names its provider; `PriceBook` is per provider; the admin service and seed take `enforcement` and an override's `provider` (default `anthropic`).
  - `budget::rules` (pure): `OrgRules` (budget, policy and override versions per org), `policies(team, at)` (each setting from the team's latest version, else the org's, else the default: strict, ADR 0004's allow/block/charge_reservation) and `limits(identity, at)` (org, team, then the developer's own budget or the team default; disabled versions remove a budget; ordered so the first refusal named is stable).
  - The control snapshot carries each org's rules, loaded with the keys in one repeatable-read transaction (`store::rules`); the refresher reloads them on the same notices.
  - `store::PgBudgetGate`: strict creates and locks the nine counters in primary-key order, checks, adds the estimate (micros and tokens) and writes the `reserve` entry in one transaction with server-side statement and lock timeouts (`[database] reserve_timeout_ms`, 250), retried once on deadlock or serialisation failure; a replayed request ID holds nothing twice. Loose reads the counters and refuses only `spent ≥ limit`, writing nothing. Alert mode admits and flags `over_limit`; `on_unknown_model = block` refuses an unlisted model. A database failure is a 503 for now (the `allow` path is Task 11). `main` runs on it, with a startup warning that spend isn't settled yet.
  - Tests: 16 `#[sqlx::test]` in `tests/budget_pg` (every Validate item), 8 pure rules tests, 6 schema tests, seed tests. The gate's tests were written after the gate (the rules were test-first); two mutations (loose `>=` → `>`, strict skipping its check) each failed them.
  - Verified with the real binary: an admitted request wrote one reserve and nine counters.
  - Review (Rust, security, database in parallel). No CRITICAL in Rust or security; the database review found one: the new `provider` column was a domain type, which rewrites `ledger_entries` under an exclusive lock (5.5 s per 2M rows, measured). Fixed, with the HIGHs:
    - **Migration:** `provider` is plain `text` with named CHECKs (no rewrite); the ledger's new CHECKs are `NOT VALID` (no scan under the lock; they still apply to new rows); `SET LOCAL lock_timeout = '5s'`.
    - **A team policy could loosen the org cap** (security HIGH). The maintainer chose "teams only tighten": the org cap is checked under the org's policies, and the team's budgets and the request's strategy under the stricter of the two. Tests: a loose, alerting team can't pass a strict org cap; an alerting org's cap only flags while the team's own blocking budget refuses.
    - **An org missing from the snapshot was admitted with no limits** (Rust and security HIGH). Every live org now has an entry; a key whose org has none gets 503.
    - **A timeout could cancel the commit**, leaving a hold behind a 503 (Rust HIGH). The timeout now covers only the work before the commit; refusals and replays roll back explicitly.
    - **The deadlock retry could never fire** (the 250 ms lock timeout always wins against the 1 s deadlock timeout); removed.
    - Also: all nine counters must lock (else 503); a limit already reached refuses in both modes, so a zero limit blocks everything; the counter update and the reserve insert are one statement; the ticket carries `held_tokens` for settlement.
    - New tests: 20 concurrent requests racing a limit that fits 5 admit exactly 5; a lock-timeout outage refuses in under 2 s and holds nothing; zero limits; tighten-only; an org missing from the snapshot.
  - **Review follow-ups (deferred):**
    - **Task 10, blocking:** loose mode enforces nothing until settlement writes the counters; strict holds stay at the estimate. Add a test that loose spend accumulates and then refuses. The loose writer inserts a zero `reserve` with its `settle` (the trigger requires a reserve).
    - Task 10: settlement must lock the nine counters with the same `ORDER BY … FOR NO KEY UPDATE` (reuse `Counters::spent`); an unordered `UPDATE … IN (unnest)` deadlocked against reserves in the database review's test.
    - Task 10/later: a reserve whose commit outcome is unknown (connection lost after `COMMIT` was sent), or a crash between reserve and settle, leaves a hold with no settle; the planned cleanup job releases those. (2026-11-16, `ci/green`: the commit now gets at least 2 s for its answer, so a slow one is admitted rather than left holding; with no answer, or a lost connection, the reservation's transaction is looked up on another connection (`pg_xact_status` of the ID the reserve statement returns), so only a commit Postgres can't confirm within 1 s leaves a hold that may stand, which memory keeps counting; the README lists the gap.)
    - Task 13: one org's counter row serialises its requests (about 1.4k reservations/s per org locally; 69 ms average at 64 concurrent). Measure; shard the org counter or recommend loose for big orgs if needed. The reservation is five round trips (begin, timeouts, counter insert, lock, update-and-reserve, commit); locking first and inserting only missing counters could save one.
    - A later migration: `VALIDATE CONSTRAINT` the ledger's `NOT VALID` checks (no exclusive lock).
    - A replayed request ID is checked after the limits; only a bug can replay (IDs are server-generated).
    - A verification round on the fixes found no CRITICAL or HIGH. Fixed from it: `commit` and `rollback` are now bounded too (a half-open connection could hang them for minutes); a commit that times out has an unknown outcome and is reported as unavailable (the hold may stand, for the cleanup job). Its other MEDIUM, a client disconnect cancelling the commit, was already covered: the proxy runs admission in its own task (Task 8).
    - Spend counters grow by one row per subject and period, forever; retention later. Reloads read every budget and policy version ever written; fine at today's size.


### Task 10: Settlement, LedgerSink, writer, shutdown flush 🔒
- **Action**: `budget::settle::budget_spend`, a pure function implementing this table (the amount counted against the budget; Anthropic's billing is untouched):

  | Case | Counted against the budget |
  |---|---|
  | No ticket | nothing |
  | Connection never established (not uncertain, no upstream status) | 0 (release the reservation) |
  | Upstream non-2xx and not uncertain (including 401/403→502 and 529) | 0 |
  | 2xx, usage known and certain, completed, model and every dimension known | the priced actual. It may exceed the reservation, flagged `exceeded_reservation` |
  | Anything else: uncertain, truncated, errored, client gone, upstream failed, no usage, unknown model or dimension | `max(reservation, priced known part)`, with flags |

  The `settle` entry stores the record's `upstream_request_id`.

  The same table applies to loose tickets, with the **estimate** in place of the reservation. A loose ticket's writer inserts a zero `reserve` entry and the `settle` entry together, and adds `final` (not `final − reserved`) to the counters.

  Also `LedgerSink` (a full queue logs an error and leaves the reservation charged), `LedgerWriter`, and the main drain and flush.
- **Validate**:
  - a pure test for every row of the table;
  - Postgres tests:
    - a replayed settle changes nothing;
    - a negative delta lowers the counter;
    - a settle after a period rollover is charged to the start period;
    - an unknown response model is charged the reservation;
    - a full queue overcharges and never under-counts;
  - end-to-end, for each strategy: a completed SSE stream writes reserve and settle rows, and a client leaving mid-stream is charged the reservation (strict) or the estimate (loose);
  - the flush runs on shutdown.
- **Check before implementing**: confirm from Anthropic's docs that errored requests (4xx, 5xx, 529) are not billed.

- **Done (2026-11-06)**:
  - **Checked first** (Anthropic's errors, streaming, pricing and rate-limits pages, 2026-11-06): the docs **don't say** whether an errored request is billed. The only explicit rule is that a failed web search isn't billed. So an error status counts 0 but is flagged `upstream_error` for the milestone 3 reconciliation to check against Anthropic's reports, and an error mid-stream (after a 200) counts at least the estimate.
  - `budget::settle::budget_spend` (pure) implements the table, with the estimate standing in for both a strict hold and a loose ticket. Outcomes `completed`, `not_sent`, `upstream_error`, `incomplete`; flags `exceeded_estimate`, `counted_estimate`, `upstream_error`, the incomplete reasons (`truncated`, `errored`, `upstream_failed`, `usage_uncertain`, `no_usage`), the unpriced reason, and `over_limit` carried from admission.
  - `store::counters`: the one way to lock a request's nine counters, shared with admission (moved out of `gate.rs`), plus `add` (never below zero).
  - `store::ledger`: `LedgerSink` (logs, settles under `catch_unwind`, `try_send` into a bounded queue; full or closed is logged with the amount) and the writer task (per settlement, one transaction: a loose ticket's zero `reserve`, the `settle` entry, and if it was new, the counters by `final − held` or `final`; one retry, then an error log). `LedgerWriter::finish` flushes at shutdown.
  - `main`: the gateway's sink is the `LedgerSink`; shutdown drains for 7 s, drops the server (so every sink is gone), then flushes settlements for up to 2 s, logging what's left. `[database] settle_queue_entries` (4096). The "not settled yet" startup warning is gone.
  - Tests: 9 pure settle tests (one per table row, test-first), 7 `#[sqlx::test]` in `tests/settle_pg`: a strict hold settles down to the real cost; a replay changes nothing; a request counts against the period it started in; an unknown model or a cut-short stream keeps the estimate; a full queue overcounts but never undercounts; **loose spend accumulates and then refuses** (Task 9's blocking item); a request through the real router writes reserve and settle. Two mutations (strict forgetting the hold, loose skipping its reserve) each failed them.
  - Verified with the real binary: requests that never reached the provider settled at 0 and released their holds; SIGTERM flushed and exited 0.
  - Review (Rust + security combined, and database, in parallel). No CRITICAL; the database review ran 13k mixed reserves and settles on the same hot counters with no deadlock. Fixed:
    - **Shutdown didn't drop every sink after a drain timeout** (HIGH): axum's connection tasks hold the router, so the writer never saw its queue close. `finish` now tells the writer to close the queue and drain it; anything recorded afterwards is refused and logged. Test: shutdown finishes promptly with a sink still alive, writes what was queued, refuses the late one.
    - **A permanent error stalled the single writer** (HIGH): every error was retried, holding the queue up to ~10 s (it fills in ~5 s at the measured ~850 settles/s). Now only transient errors are retried (twice), with a 2 s write timeout; permanent ones are logged at once.
    - **A lost settlement left nothing to replay from** (HIGH): every "not written" log line now carries the org, team, membership and key, start time, provider, strategy, held amount and tokens, final amount and tokens, and outcome. README "Not there yet" says loose spend can be lost this way.
    - A refund that would take a counter below zero is logged as an error (an accounting bug) before the clamp; the panic guard covers the log line too; the loose reserve has its own small insert; stale comments fixed (metering said "Anthropic does not bill failed requests"; the docs don't say).
  - A verification round on the fixes found no CRITICAL or HIGH. Fixed from it: when the shutdown flush runs out of time, the writer now logs each settlement left (with its replay fields) instead of only a count; a writer panic is logged; logging a usage record has its own panic guard, so it can't cost a settlement.
  - **Review follow-ups (deferred):**
    - Task 11: settlements that can't be written during a database outage go to the outage buffer and replay, instead of being lost (loose) or left at the estimate (strict).
    - Task 13: one writer does ~850 settles/s locally (7 round trips strict, 8 loose; ~100–125/s with 1 ms of network latency). Measure; batch settlements per transaction (keys merged and sorted) if needed, and cut round trips (timeouts per connection, counter insert in a CTE).
    - Whether to count the estimate for 5xx/529 rather than 0: kept at 0 (an overloaded Anthropic would otherwise drain budgets on retries), flagged `upstream_error`; revisit with milestone 3's reconciliation data.

### Task 11: Outage policy: allow or block, bounded buffer, replay 🔒
- **Action**:
  - `StoreHealth`. A reserve timeout or connection error marks the store down until a probe (every 1 s) succeeds.
  - **Allow mode**: check the in-memory mirror (strict reserves in it; loose checks `spent < limit`) and increment it. Flag the ticket `during_outage`, and buffer the reserve. A reserve is admitted only if there are **two free slots**, one for it and one for its later settle.
  - A full buffer switches to blocking: 503 until it drains, with an error log.
  - **Block mode**: 503.
  - Replay runs in order, flagged `during_outage`.
- **Validate** through a test TCP relay that can be unplugged:
  - allow mode keeps serving within the mirror's limits;
  - block mode returns 503;
  - after replay, the ledger and counters equal an outage-free run;
  - a full buffer trips block mode;
  - keys keep working throughout.

- **Done (2026-11-06)**:
  - `store::outage::Outage`, shared by the gate, the ledger sink and the writer: health (`Up`, `Down`, `Recovering`), the **in-memory spend counters** (the current periods' counters loaded at startup, then moved by every change the gateway commits or buffers; additive, so order doesn't matter; exact for one instance), and the **bounded buffer** (`[database] outage_buffer_entries`, 50 000, at most 200 000). An outage admission keeps a slot for its settlement (strict needs two free slots, loose one); an entry being replayed keeps its slot. Up only with an empty buffer.
  - `store::check`: one rule for whether a charge fits, used against Postgres's locked counters and against memory.
  - Errors are classified `Down` (connection refused or reset, a handshake cut short, the server shutting down), `Busy` (lock or statement timeout, deadlock, serialisation failure, exhausted pool, client timeout) or `Other`. Down marks the store down. Busy is a 503 for that request and asks the writer to probe on a fresh connection; only a failed probe marks it down.
  - **Gate:** `Down` → `block` refuses at once; `allow` judges and holds in memory, buffers a strict hold, flags `during_outage`. `Recovering` → written to Postgres, judged by memory read while the nine rows are locked (the hold is added to memory before the commit, undone if it fails). `decide` split into `plan` and the strategies.
  - **Writer** (`store::writer`, split from `ledger`): one `select!` in every state (so shutdown is always seen); Down buffers and probes every second; Recovering replays oldest first, taking turns with new settlements, which are written directly unless their hold may still be buffered. Every write has a client-side limit. At shutdown, anything still buffered is logged entry by entry with the count and amount.
  - A loose ticket's zero reserve carries `during_outage` when its settlement does; `budget_spend` flags outage tickets.
  - Tests: 17 unit tests in `outage.rs` (test-first), 9 `#[sqlx::test]` in `tests/outage_pg` through an unpluggable relay: allow serves within the in-memory budget (counting the hold taken before the outage); block is a 503 without waiting; **after replay the ledger and counters equal an outage-free run** (both strategies; every slot given back); a full buffer refuses until it drains; keys keep working through the real router; a request admitted before the outage settles after it; shutdown mid-outage and mid-replay stop in time and leave nothing buffered; a busy counter is a 503 but not an outage.
  - **Found while testing:** a proxy that accepts and then closes the connection shows up as `sqlx::Error::Protocol`, which wasn't treated as an outage (a 503 instead of the `allow` path; about one run in 50). Classified as Down, with a regression test.
  - Review (Rust, security, database in parallel). No CRITICAL. Fixed, from the HIGHs all three shared:
    - **A busy database was taken for a down one**: one lock timeout or a full pool moved the whole gateway into outage mode for every org, and could keep it there. Now Busy/Down as above.
    - **Replay could never drain** (~240 writes/s measured, one writer; every strict request added two entries while Recovering). Now Recovering writes new requests to Postgres, so the buffer only shrinks.
    - **Shutdown during Recovering was ignored** and an abort logged nothing per entry. Fixed as above, plus client-side write limits.
    - Also: in-flight slots; a retried settlement found already written counts in memory; logs outside the mutex; notify only on transitions; per-request block-policy refusals log at debug (the outage is logged once); the buffer's maximum lowered to 200 000.
  - **Review follow-ups (deferred):**
    - **One shared buffer** (security HIGH): one org flooding requests during an outage can fill it for every org. Needs a per-org share or rate limiting (README "Not there yet").
    - Replay throughput: batch entries per transaction (with Task 13's settlement batching).
    - The in-memory counters are never re-read from Postgres; lost settlements and hand edits leave them off until restart. Re-read the current periods on `Recovering → Up` (racing in-flight holds needs care).
    - `Outage::load` scans all of `spend_counters` (107 ms at 2M rows, measured); add an index on `(period_start, period)` in a later migration, built concurrently.
    - A settlement written directly while Recovering adds to memory just after its commit; a reservation on the same counters in that instant reads memory without it (tiny undercount window).
    - The buffer is lost if Garmr stops before Postgres is back (decided 2026-11-05); every entry is logged.
  - A verification round on the fixes found no CRITICAL or HIGH. Fixed from it: probes are always real (a cached "reachable" could swallow a suspicion); SQLSTATE 25006 (read-only, a demoted primary after failover) is Down and class 53 (too many connections, out of resources) is Busy; a loose outage ticket isn't queued behind a hold it doesn't have; no retries once shutdown has started. Deferred from it:
    - While Recovering, replay and new settlements take turns, halving direct settlement throughput (~120/s locally); above that the settlement queue overflows and logs lost settlements. Task 13, with batching.
    - If `finish` has to abort the writer, settlements still in its queue are counted in the log but not logged one by one.
    - An entry that keeps failing as Busy while the probe succeeds is retried every 100 ms with no "stuck" alert; add one with the metrics (milestone 3).

### Task 12: Admin HTTP API and second listener 🔒 (critical surface)
- **Action**: the admin router, login middleware, request bodies, handlers over `service`, `build_admin_app`, and main serving it with shared shutdown.
  - Publish an **OpenAPI spec** for the admin API (`docs/admin-api.openapi.yaml`) with stable error shapes. The 2b CLI and MCP server generate their tool definitions from it.
- **Validate**:
  - a missing token, a wrong token or a gateway key gets 401;
  - admin routes return 404 on the gateway port, and the gateway API returns 404 on the admin port;
  - both on the same address is a startup error;
  - unknown fields, an oversize body, a bad slug or a bad decimal each get 400 with a static message;
  - a uniqueness clash gets 409;
  - a created key is returned once, only its hash is stored, and it works on the gateway within 1 s;
  - every mutation adds one audit row, and audit pagination works;
  - a test checks that every admin route appears in the OpenAPI spec, and that the spec lists no route the router lacks;
  - logs never contain the admin token, a key or `DATABASE_URL`.
- **Done (2026-11-06)**:
  - `admin_api`: its own router (`build_admin_app`) under `/admin/v1`, served by `main` on `[admin] listen_addr` (default `127.0.0.1:8081`; same port as the gateway is a config error; non-loopback warns). One signal stops both servers; they drain together (7 s), then the ledger flushes (2 s). If either server fails, both stop.
  - Login: one `Authorization: Bearer` header; `GARMR_ADMIN_TOKEN` (or `_FILE`, at least 32 bytes) kept as its SHA-256, compared in constant time. Gateway keys never work. 401 logged at most once a second, never the token. Actor `bootstrap-admin`; the request ID goes into every audit row.
  - 28 routes over the admin service (orgs, teams, developers, memberships, keys, budgets with disable, policies, price overrides) and new reads in `admin::queries` (paged lists, current spend in one repeatable-read snapshot, the audit log), plus the policies in effect from the gateway's own snapshot and today's catalog.
  - `ApiError`: `{"error": {"type", "message"}}` with stable types; static messages (the admin service's, naming schema rules); parser and database text never echoed; 503 carries `Retry-After`. Bodies at most 64 KiB (413, not the 400 the Validate list said: more accurate), unknown fields refused.
  - `docs/admin-api.openapi.yaml` (OpenAPI 3.1), kept equal to the route table by a test, plus a test that every table route answers 401 without the token.
  - Tests: 30 in `tests/admin_api` (written straight after the handlers, then mutation-checked: breaking the token check, the spec or the body limit each fails them), 6 config unit tests (test-first), key-hash and token unit tests. Validate items all covered; a new key is accepted by the snapshot within 1 s.
  - **Found while testing:** the log-capture test was flaky two ways: `sqlx::test`'s multi-threaded runtime moves the task off a thread-local subscriber (fixed with `WithSubscriber`), and the only routine admin log line is throttled process-wide (the test now also triggers an unthrottled error line).
  - Review (Rust, security, database in parallel). No CRITICAL. Fixed:
    - **Admin calls shared the gateway's pool, without limits** (database HIGH; security and Rust MEDIUM): a burst, or a slow page, could starve admission and settlement. The admin API now has its own pool (`PgStore::admin_pool`: 4 connections, `statement_timeout` 5 s, `lock_timeout` 2 s, idle-in-transaction 5 s), at most 8 requests in flight (more get 503 `busy`), 10 s per request including the body.
    - **`$n IS NULL OR id > $n` paging degraded to a scan under generic plans** (database HIGH; 125 ms at 1.9M audit rows, measured). Cursors now `id > COALESCE($n, nil)`, an index condition.
    - Spend read in one repeatable-read statement, with every counter key bound (cursor inside each union branch); `try_join` so one server's failure stops both; a JSON 405 (after the token check, so methods aren't revealed); a miswired path parameter is a 500, not "bad UUID".
  - **Review follow-ups (deferred):**
    - One all-powerful token: no per-admin identity in the audit log, no rotation without a restart, no brute-force throttling beyond the token's length (32+ bytes). SSO and per-org admins are milestone 2b.
    - Slow-header (slowloris) protection on both listeners: axum's `serve` doesn't expose hyper's header timeout. Same as M1 Task 11's deferral; the admin port should stay on loopback or behind the TLS proxy.
    - Tokens of low entropy pass (only length is checked).
    - Indexes for paging: `memberships (team_id, id)`; `(org_id, id)` on budgets, policies and price overrides if their versions grow. Later migration.
    - A full page always yields a `next_after`, so a client may fetch one empty page (fetch `limit + 1` to avoid it).
    - A key whose create response is lost after commit has no known secret; revoke and reissue (documented in operations).
    - The 401 line logs the request path (escaped, throttled); consider dropping it.

### Task 13: Concurrency, overshoot and latency (PRD targets)
- **Action**: `tests/overshoot.rs`.
  - Set a $1.00 developer cap plus a team cap, and send 200 concurrent requests.
  - Run three upstream scenarios: actual usage equal to the estimate, 120% of the input estimate, and uncertain or truncated.
  - Run them under both strategies. The 1.05× bound below is for strict; for loose, record the overshoot and the number of requests in flight when the cap was reached, and assert only that nothing is admitted once `spent ≥ limit` is visible.
  - Assert:
    - the counters never exceed the cap;
    - final settled spend is at most **1.05 ×** the cap in strict block mode;
    - accepted plus rejected equals 200, and rejections are 403;
    - alert mode lets everything through and flags the overrun;
    - the ledger sum equals the counters.
  - Measure the added latency (p50 and p99) of strict's reserve transaction and loose's counter read against local Postgres, and record both in this plan. Not a CI gate.
  - **Agent-fleet profile** (see "Client types" below). The cap test above is one developer's key; agent fleets are many keys in one org, all queuing on the same org counter rows. Set one org with 5 teams and 50 keys, each with budgets far from their caps, and send 5,000 requests at 64 concurrent, under both strategies. Assert:
    - every request is admitted and settled: no settlement is lost or dead-lettered, and the ledger sum equals the counters;
    - the settlement queue never fills.

    Record, in this plan:
    - admissions per second for the org;
    - settlements per second;
    - the largest settlement-queue depth;
    - p50 and p99 added latency.

    If admissions or settlements fall short of the fleet's request rate, this task also takes on settlement batching (the Task 10 and 11 follow-ups). If the org counter is the limit, shard it or recommend loose for big orgs.
  - **Long agent run.** A key with a $1.00 cap sends sequential tool-loop requests until it is refused. Assert:
    - the refusal is a 403 whose error type SDKs treat as not retryable;
    - nothing is admitted after it;
    - under `on_budget_exhausted = alert` the run continues, flagged `over_limit`.
- **Validate**: passes 10 runs in a row.
- **Done (2026-11-06)**:
  - `tests/overshoot/` (not one file: `harness`, `tenants`, `cap`, `agent`, `fleet`, `backlog`, `capacity`, `latency_proxy`). The real router, Postgres gate and ledger writer on the production defaults, against a wiremock Anthropic.
    - **Cap** ($1 developer cap inside a $2 team cap, 200 at once): usage = estimate, input at 120%, no usage, cut-short stream, under strict and loose. The 120% case reports all input as 1h cache writes, US-only and fast, so it is the estimate's own dearest rates.
    - **Long agent run**: a $1 cap in a sequential loop ends in a 403 `permission_error` (no `x-should-retry: true`), and the retries after it are refused too. Alert runs on, flagged.
    - **Fleet**: one org, 5 teams, 50 keys, 5,000 requests 64 at a time, under both strategies. Every 200 is reserved and settled, the queue never fills, and the ledger equals the counters (`mismatched_counters`, the reconciliation query asked for in the Task 10/14 follow-up). A few retryable 503s are allowed on a loaded machine.
    - **Burst**: 200 at once on one key; at least 95% admitted.
    - **Back-pressure**: with the writer stalled, a 64-entry queue turns requests away with 503 and loses nothing; admission resumes once it drains.
    - **Capacity sweep** (`#[ignore]`, release build, by hand): concurrency, orgs and bursts, with `GARMR_TEST_PG_DELAY_US` adding delay to every Postgres round trip through a thread-based proxy (tokio's timer rounds to whole milliseconds).
  - **Overshoot results** (strict, $1 cap): usage = estimate, no usage and cut short all spend exactly their holds, 0.986× the cap (16 admitted). Input at 120% reaches 1.042× (within the 5% target). The bound is about 20% × input's share of the estimate, which is 29% here; a request whose estimate is mostly input can go further. Loose, 200 at once, spends 10–11× the cap (as designed: everything in flight completes).
  - **Found by the measurements** (before the fixes, at a 1.1 ms round trip):
    - the writer settled one at a time, ~200/s locally and ~70/s at 1 ms, so under fleet load the queue filled and about 850 of 5,000 settlements were lost (loose spend undercounted, strict overcounted);
    - the 250 ms reservation timeout included the wait for a pool connection, so a burst of 200 on one key got about a third 503s;
    - strict admission took 7 round trips (pool ping, BEGIN, timeouts, counter insert, lock, hold, commit).
  - **Fixed in this task:**
    - **Settlement batching** (`store::batch`): the writer takes whatever is queued, up to `MAX_BATCH` = 100, never waiting. Multi-row inserts via `unnest` (flags as comma-joined text), counter moves summed per counter, zero moves locked but not rewritten. A refused batch is rewritten one by one; a timeout or lost connection probes, then buffers the whole batch if the store is down. The writer has its own 2-connection pool (`PgStore::writer_store`).
    - **Back-pressure** (`store::backlog`): a slot is reserved as admission starts (count first, then check), given back if the request isn't admitted, and released when the sink hands the settlement over. Refused at 75% of the queue, except while the store is down. This caps one instance at ~3,000 requests in flight by default.
    - **Connection wait**: no longer inside the 250 ms reservation timeout; bounded at 2 s (`CONNECTION_WAIT`), a 503 past that.
    - **One round trip saved**: `BEGIN; SET LOCAL statement_timeout …; SET LOCAL lock_timeout …` as one simple query (gate, single settle, batch).
  - **After** (release build, 1.06 ms round trip; tables in `docs/operations.md#capacity`):

    | | Before | After |
    |---|---|---|
    | Settlements/s | ~70 | ~1,800 |
    | Strict admissions/s, one org | ~320 | ~320 |
    | Strict, one at a time (p50 / p99) | 8.7 / 12 ms | 8.6 / 17 ms |
    | Loose, one at a time (p50 / p99) | 2.2 / 8.1 ms | 2.3 / 5.0 ms |
    | 200 at once on one strict key | 129 of 200 got 503 | 8 got 503 |
    | Fleet of 5,000 | ~850 settlements lost | none lost |

    Strict p99 rose because settlement batches now hold an org's counters while strict reservations wait.
  - **Decisions:** latency targets split. Loose stays under 5 ms p99; strict is under 20 ms p99, because it makes a durable reservation before sending. The PRD gains a capacity section (one instance, Postgres round trip ≤ 1 ms), with targets proposed from these numbers.
  - **Review** (Rust, security, database in parallel, then a verification round). No CRITICAL. Fixed:
    - **Lock-order inversion** (all three; HIGH). An attempt to skip the counter insert, by locking existing counters first and inserting missing ones after, could deadlock against the batch, which inserts then locks, at a period rollover. Reverted to insert-then-lock everywhere; this also undid a regression the sweep had shown (503s on a cold start).
    - **Back-pressure overrode `on_store_unavailable = allow`** (HIGH): now off while the store is down, on while recovering.
    - **Headroom not tied to requests in flight** (HIGH): in-flight requests are now counted, not only queued ones. The verification round then found the check wasn't atomic with the count (HIGH), so the slot is now reserved first.
    - **One key's flood could starve the writer** on the shared pool (HIGH): the writer now has its own pool, and admission's connection wait is bounded.
    - **Batch fallback** (MEDIUM): only a refused row is rewritten without "may have committed". Duplicates are released, not counted twice in memory. Past the shutdown deadline, the rest of a batch is logged as lost.
    - Zero moves skipped, misplaced doc comments fixed, and a test that proves batches form (`count(DISTINCT at)`).
  - **Review follow-ups (deferred):**
    - **Strict per-org throughput** (~320/s at 1 ms) is the next limit. Options, in order: reserve in one statement (a SQL function that locks, checks and holds, so the lock is held only for the commit); `SET LOCAL synchronous_commit = off` for the writer's transactions only (the database reviewer advised never for the gate); then leases (milestone 4). Redis (atomic counters in one round trip) only if leases fall short, behind a counter-store interface with the Postgres ledger kept as the record. ADR 0002 rejected it as a dependency, and it fixes neither settlement nor durability.
    - **Loose could check the in-memory counters** (ADR 0002 as written) instead of reading Postgres: under 1 ms. Decided 2026-11-06: spend is corrected only through the admin API, so hand edits in Postgres needn't be handled (a correction endpoint must then also notify every gateway). Still open: each instance's memory sees only its own spend, so with several instances a memory check overshoots by the others' spend. Do it with milestone 4 (leases, or memory refreshed from Postgres every second or so), not before.
    - **No per-org fairness**: the in-flight cap, the pool and the writer are shared, so one org's flood can 503 the others. Per-org concurrency limits come with rate limiting.
    - The skipped pool ping (`test_before_acquire(false)`, one round trip) was not taken: a stale connection would then look like an outage.
    - `src/store/outage.rs` is 928 lines (was 892 before this task, mostly tests); split its tests out.
    - Batches cross orgs, so one hot org's counters can hold a batch, and so other orgs' settlements, for up to the 2 s lock timeout. Group by org if that shows up.
    - `WRITE_LIMIT` (2.5 s) is less than the sum of a batch's statement timeouts, so a slow batch is cut off client-side and redone one by one. That is safe, but slow.
    - The back-pressure 503 has no `Retry-After` header.
    - One `DATABASE_URL` serves the pool, the change listener (`LISTEN`) and the migration lock, so a transaction-mode pooler (PgBouncer) can't sit in front yet. Add a separate listener and migration URL before many instances (Task 14 docs say so).
    - Generic plans for the `unnest` joins on a large `spend_counters` table (a seq scan risk): `EXPLAIN` at about 1M rows.
    - Tests not written: a shutdown with a batch in flight; the `CONNECTION_WAIT` 503; concurrent admissions racing the mark.
    - One full-suite run (of about 20) had an extra failure that didn't come back; watch for flakiness in `tests/overshoot`.

### Task 14: Compose, seed, image, docs, README, PRD
- **Action**:
  - **Compose:**
    - the `compose.yaml` garmr service: health-gated start, ports on 127.0.0.1, `stop_grace_period: 10s`;
    - `config/gateway.compose.toml` and `config/seed.example.toml`;
    - `.dockerignore` allowlists `migrations/` and `catalog/`.
  - **Smoke test:** compose up, mint a key through the admin API, stream, check the ledger rows.
  - **Docs:**
    - architecture, request flow, usage accounting and operations;
    - new `docs/admin-api.md`;
    - new `docs/clients.md`, connecting clients (see "Client types" below):
      - developer tools: Claude Code (`ANTHROPIC_BASE_URL`, plus `ANTHROPIC_AUTH_TOKEN` or `apiKeyHelper`; managed settings that pin both, so developers can't sign in with a personal subscription or switch to Vertex or Bedrock mode), the Anthropic SDKs, and other Anthropic-format tools;
      - agents: register each agent as its own developer with its own key and budget, keep the key in a secret manager, and reach Garmr over a private network behind TLS;
      - what doesn't work yet: OpenAI-format tools (milestone 3b), tools that send requests from their vendor's cloud, Claude through Vertex AI or Bedrock (milestone 6), and endpoints other than `POST /v1/messages`;
  - **Client check (manual, real API, run by the maintainer):** run Claude Code through Garmr for a short session, then list the paths Garmr answered with 404 (from its logs). Record them in this plan; any path Claude Code needs becomes a pass-through item for milestone 3.
    - optional ADR 0005 for the money unit and the estimate rules.
  - **README "Not there yet":**
    - remove "no budgets", "revocation needs a restart" and "records are not durable";
    - add:
      - single instance only (M4);
      - one admin token, no roles (2b);
      - no remaining-budget headers (M3);
      - strict: full-`max_tokens` reservations can block near the cap; loose: spend can overshoot the cap by whatever is in flight;
      - a crash leaves reservations charged;
      - the outage buffer is lost if Garmr stops mid-outage;
      - catalog prices update only with releases;
      - no rate limiting;
      - the admin API is plain HTTP, for private networks only.
  - **Capacity follow-ups from Task 13 (added 2026-11-06):**
    - raise the default `database.settle_queue_entries` from 4,096 to 16,384 (about 16 MB). Streamed replies last 10–60 s, so an enterprise at ~200 requests/s has ~4,000 requests in flight, more than today's cap of ~3,000 (three quarters of the queue);
    - `docs/operations.md`, "Running more than one instance":
      - what holds: budgets, because counters and reservations live in Postgres; and key changes reach every instance;
      - what scales with instances: settlements, loose admissions and the in-flight cap. What doesn't: strict admissions per org (~320/s in total);
      - recommendations:
        - `on_store_unavailable = block` (each instance's in-memory counters see only its own spend);
        - PgBouncer, with a direct connection for `LISTEN`;
        - a stop grace period of at least 10 s, and long streams cut at scale-in are charged at their estimate;
        - expose one admin API;
        - scale on requests in flight and the 503 rate, not CPU;
    - an enterprise sizing example in the capacity section: one org, 2,000 developers and 300 agents, about 210 requests/s at peak, checked against each limit.
  - **Also:** update the CLAUDE.md module map, and mark PRD row 2a complete with a link to this plan.
- **Validate**: `docker compose up` from clean works following the README; the smoke test passes; every doc claim is checked against the code.
- **Done (2026-11-06)**:
  - **Compose:**
    - a `garmr` service, built from the Dockerfile, started once Postgres is healthy;
    - `ANTHROPIC_API_KEY` and `GARMR_ADMIN_TOKEN` passed through from the shell (unset means Garmr refuses to start, with the variable's name in the error);
    - ports 8080 and 8081 on 127.0.0.1 only, and `stop_grace_period: 10s`;
    - `config/gateway.compose.toml`, with the demo seed `config/seed.example.toml` mounted. `.gitignore` had hidden the compose config (security review, HIGH); it is now un-ignored. `.dockerignore` already allowlisted `migrations/` and `catalog/`.
    - Checked from clean: `docker compose down -v`, then `up -d --build`; the seed applied, the admin API answered, and no error was logged.
  - **Smoke test** (`scripts/smoke-test.sh`) rewritten for the compose stack:
    - a throwaway admin token per run; the setup goes through the admin API (org, team, developer, membership, key, $1 budget), and the new key is probed live without reaching Anthropic;
    - requests: one normal, one streaming;
    - checks: the ledger has a reserve and a settle for each, the spend endpoint counts them, a bad key and a key revoked through the API get 401, SIGTERM exits 0, there are two usage records, and no key or token appears in the logs;
    - secrets stay out of argv, inside a `umask 077` mktemp directory, and IDs are checked as UUIDs.
    - A dry run (the Anthropic calls cut) passes; **the full run is the maintainer's** (real key).
  - **Capacity follow-ups:**
    - `settle_queue_entries` now defaults to 16,384 (test first), which allows ~12,000 requests in flight;
    - operations gains "Sizing example" and "Running more than one instance".
  - **Docs:**
    - `docs/admin-api.md`, the task-by-task guide; every command was run against compose, and the run fixed the audit field names and the order of expire then revoke;
    - `docs/clients.md`: Claude Code (environment variables, `apiKeyHelper`, managed settings with `allowedProviders: ["customEndpoint"]`, egress blocking as the real enforcement), the SDKs, agents, and what doesn't work yet. The Claude Code facts were checked against its docs.
    - the README: a compose quick start (not production), new "Not there yet" items, and the smoke test text;
    - the docs index, the CLAUDE.md commands, the Dockerfile comment (7 s drain plus 2 s flush), and the PRD (2a complete).
  - **Review** (security, plus a docs-accuracy check of every claim against the code). No CRITICAL. Fixed:
    - the ignored compose config (HIGH);
    - secrets in `grep`'s arguments;
    - files the guide writes are now created `umask 077`;
    - the PgBouncer advice: Garmr's one `DATABASE_URL` also serves `LISTEN` and the migration lock, so transaction mode can't work yet;
    - stale multi-instance lines in operations;
    - removing a membership revokes its keys;
    - sizing arithmetic (~220/s);
    - a 403 can also mean an unpriced model.
  - **Found:** Claude Code posts to `/v1/messages?beta=true`. Garmr serves it, but the query isn't forwarded (betas travel in `anthropic-beta`); the client check should confirm nothing depends on it. It also tries `count_tokens` (optional; it falls back to an estimate) and `HEAD /api/hello`.
  - **Smoke test passed (2026-11-06, the maintainer's run, real API).** Every step passed. Two requests on `claude-haiku-5-5` (about 12 in and 14 out each) cost 18 micro-USD, matching the catalog (8.2, rounded up to 9, per request).
    - The response carried fields Garmr doesn't read: `output_tokens_details.thinking_tokens` and `diagnostics`. They are skipped, which is safe only if thinking tokens are already inside `output_tokens`. Confirm against Anthropic's docs, then in the milestone 3 reconciliation; if not, it is a pricing dimension to add.
  - **Added for the client check (2026-11-06):** Garmr didn't log 404s, so the check couldn't be read from its logs.
    - Unknown paths now get an Anthropic-style `404 not_found_error` (it was axum's empty body), and the line "no such route" is logged at info. The line carries the method and path, never the query. Segments starting `sk-`, or over 32 bytes, are `<redacted>`, and the path is capped at 128 bytes. It has its own one-line-a-second throttle.
    - Tested first (`tests/not_found.rs`, plus unit tests for the path). A security review found nothing above LOW; the key-in-path LOW is fixed.
  - **Claude Code client check (done, 2026-11-06, the maintainer's run):**
    - Claude Code reached Anthropic through Garmr, but every request was refused (400, "Your credit balance is too low to access the Anthropic API") on an org with about $200 of credit. Garmr passed the error through and counted nothing (`upstream_error`).
    - A trace through mitmproxy showed one request: `claude-haiku-5-5`, `max_tokens` 128000, thinking on, and 13 betas.
    - Bisecting with tiny requests through Garmr: plain, `max_tokens` 128000 and thinking all succeed; any request carrying `anthropic-beta: claude-code-20250219` is refused, alone or with the others. The other 12 betas succeed alone.
    - So the cause was on Anthropic's side: buying credits fixed it. The org's existing ~$200 balance was accepted for plain API calls but not for Claude Code traffic (possibly a restricted or promotional grant; not confirmed). Garmr is right to forward the header unchanged.
    - **Paths:** Claude Code called only `POST /v1/messages?beta=true` (200 through Garmr) and `HEAD /api/hello` (Garmr's 404, harmless; once per session). There was no `count_tokens` and no `/v1/models`, so no pass-through items for milestone 3 from Claude Code.
    - **Metering:** every successful request had certain usage, one of them streamed. Claude Code makes many small non-streaming Haiku calls besides the conversation. The 400s (refusals) counted nothing.
    - **Spend:** `alice` was counted 61,590 tokens and $0.007427 today (Claude Code, plus 15 bisect requests and one tiny Opus test), about $0.12 per million tokens, plausible for input-heavy Haiku 5.5 traffic at $0.10 in and $0.50 out.
  - **Skipped:** the optional ADR 0005 (money unit and estimate rules); `docs/usage-accounting.md` and the code comments already state both.

## Validation

```bash
docker compose up -d postgres && export DATABASE_URL=postgres://garmr:garmr@127.0.0.1:5432/garmr
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check
docker compose up --build && scripts/smoke-test.sh
```

## M1 review follow-ups: addressed or deferred

| Item | In 2a |
|---|---|
| Fail closed on no or uncertain usage; bill truncated streams conservatively; reserve from `max_tokens` | Done (Tasks 8–10) |
| `Usage::total()` saturating; flag counts above the context window | Done (Tasks 3–4) |
| Cache TTL breakdown, `server_tool_use`, `service_tier`/`inference_geo`/`speed` | Done (Task 3) |
| Price from the response model; fail closed if unknown | Done (Tasks 3, 10) |
| Durable sink | Done (the ledger) |
| A sink must never panic in `Drop` (`catch_unwind`) | Done (Task 10) |
| `requested_model` parses up to 32 MiB | Replaced by one `RequestFacts` pass; bounding deferred until profiling |
| Confirm Anthropic doesn't bill 4xx, 5xx or 529 | Checked in Task 10 |
| `anthropic-beta` allowlist | Deferred to M3. Pricing keys off response usage, and an unknown dimension charges the reservation |
| Upstream billing errors reaching clients; `anthropic-ratelimit-*` passthrough | Deferred to M3 |
| Flush on shutdown | Ledger flush added |
| `ANTHROPIC_API_KEY_FILE` | Done for `ANTHROPIC_API_KEY` and `DATABASE_URL` (Task 7); `GARMR_ADMIN_TOKEN_FILE` comes with the admin API (Task 12) |
| Rest of M1 Task 11, CI, Renovate, per-IP 401 throttling, HMAC pepper | Still deferred; listed in the README |

## Risks

| Risk | Likelihood | Mitigation |
|---|---|---|
| The reserve transaction pushes added latency past 5 ms p99 | Medium | Measured in Task 13; ADR 0002 accepts one durable write in 2a; leases in M4 |
| Hot org or team counter rows serialise requests | Medium | Short transaction, fixed lock order, deadlock retry; leases in M4 |
| Over-reservation (large `max_tokens`, base64 media) blocks developers whose real spend is under the cap | High | Documented; a media-aware estimate later; open question 2 |
| Input under-estimate leads to overshoot | Low–Medium | Bytes ÷ 3, ceiling rates, the Task 13 bound |
| Outage buffer lost on a stop or crash mid-outage | Low | Loud error with counts; the two-slot rule |
| `DATABASE_URL` or the admin token leaks through logs | Medium | `Secret`, no `Display` of connect options, log-scan tests |
| sqlx's weight conflicts with the "lean" pitch | Medium | Dependency delta measured in Task 1; tokio-postgres fallback isolated in `store/` |
| Catalog numbers wrong or stale | Medium | Sourced at implementation; consistency tests; overrides |

## Client types (2026-11-06)

Two kinds of client will call Garmr. They need different things.

| | Developer tools (Claude Code, Cline, Zed and similar) | Agents (managed agent platforms such as Google Cloud's agent platform or Amazon Bedrock AgentCore; self-hosted agent frameworks) |
|---|---|---|
| Who holds the key | A person: one key per developer per team | A workload: no person behind it |
| Traffic | Bursty, a few requests at a time; large contexts and `max_tokens`; heavy prompt caching | Sustained and parallel; many keys in one org; long tool loops |
| How it reaches Claude | Anthropic's API with a custom base URL: works today | Often through the cloud provider's own model service (Claude on Vertex AI or Bedrock), with that cloud's credentials: **not supported until milestone 6** |
| A refusal (403) | A person reads the message | The task fails partway, with no one watching |
| Main risks | Going around Garmr (personal subscription, Vertex or Bedrock mode); strict refusals near the cap because of large reservations | Org counter throughput; runaway loops (no rate limiting yet); spend not attributable below the agent |

**In 2a:**
- An agent is registered as a developer (a membership with its own key and budget). That gives per-agent budgets with no schema change.
- Task 13 measures the agent-fleet load shape.
- Task 14 documents how to connect both kinds of client.

**Open (PRD open questions):**
- whether the Vertex AI provider moves ahead of milestone 6;
- a first-class non-human identity;
- spend attribution below the key (per end user or per agent run);
- where rate limiting lands;
- which endpoints besides `POST /v1/messages` to pass through.

## Provider neutrality (2026-11-06)

Garmr will route to more providers later: Amazon Bedrock, Google Vertex AI (including Model Garden), and open models, which are usually self-hosted behind an OpenAI-compatible API (vLLM, Ollama). So the budget core must not be Anthropic-specific. There are two separate axes:
- **Client API format**, what developers send: the Anthropic Messages API now, an OpenAI-compatible endpoint in milestone 3.
- **Upstream provider**, where Garmr sends it: Anthropic now; Bedrock, Vertex and self-hosted in milestone 6. Bedrock and Vertex also serve Claude in the Messages format, but with their own auth, URLs, model IDs and prices.

**Where things stand:**

| | Modules |
|---|---|
| Provider-neutral (keep it so) | `money`, `period`, `policy`, `control`, `identity`, `auth`, `store`, `admin`, `record`, the `BudgetGate` and `Admission` interface (amounts and token counts), the ledger's amounts and counters |
| Anthropic-specific, at the edge (fine) | `proxy` (Messages API, `x-api-key`, `request-id`), `usage` (Anthropic's SSE events), `budget::facts` (the Messages body), `catalog/anthropic.toml` and its price dimensions (5-minute and 1-hour cache writes, tiers, region, speed, web search) |
| Anthropic-specific in **data** (fix in Task 9, while it's cheap) | the ledger has no provider; prices and overrides are keyed by model ID alone, but the same model has different IDs and prices per provider |

**Decisions:**
1. **Data is keyed by (provider, model).** Task 9's migration adds a `provider` (a slug domain, `anthropic` for now) to `ledger_entries` and `price_overrides` (an override names its provider; a NULL model still means every model of that provider). Catalogs are one file per provider (`catalog/<provider>.toml`, as now), and `PriceBook` looks prices up by provider and model.
2. **Common usage columns, plus a detail column.** The ledger's input, output, cache read and cache write totals, amount and tokens are common to all providers. The Anthropic-only columns stay (migrations are append-only; they're nullable). Any further provider-specific dimension goes in a `usage_detail jsonb` column added in Task 9, not in new columns.
3. **No `Provider` trait yet.** Designed against one provider it would guess wrong. When the second provider lands (milestone 6), the proxy, usage parser, request parser and price dimensions move under `provider/anthropic/`, behind a trait shaped by two real providers. Until then: no Anthropic specifics in neutral modules, and neutral names for neutral things (as with `upstream_request_id`).
4. **Gateway keys aren't tied to a provider.** Choosing the provider for a request (by model, with fallback) is milestone 6 routing; budgets apply whichever provider serves it.
5. **Reconciliation is per provider** (milestone 3): Anthropic's Usage and Cost API first, then adapters for Bedrock (AWS Cost and Usage Reports) and Vertex (Cloud Billing export). The reconciliation table carries the provider.
6. **Errors follow the client's API format** (Anthropic's error shape for Messages, OpenAI's for the OpenAI-compatible endpoint), not the upstream's.

## Provider reconciliation and provider cost (planned 2026-11-06; milestone 3)

Garmr's ledger is its own record, kept to enforce budgets. Anthropic's bill is the truth. A report-only job compares the two, and the provider's figures are kept so a dashboard can show them beside Garmr's.

**What Anthropic offers** (checked 2026-11-06, `platform.claude.com/docs/en/manage-claude/usage-cost-api`; re-check before building):
- A usage report (`GET /v1/organizations/usage_report/messages`): tokens in 1-minute, 1-hour or 1-day buckets, grouped by `api_key_id`, `workspace_id`, `model`, `service_tier`, `inference_geo`, `speed`, `context_window`. Fields: uncached input, 5m and 1h cache writes, cache reads, output, web searches.
- A cost report (`GET /v1/organizations/cost_report`): USD, **daily only**; the legacy endpoint groups by workspace, not key, and leaves out Priority Tier. The newer Analytics API (`/v1/organizations/analytics/usage` and `/analytics/cost`) is recommended for new integrations and can group cost by `api_key_id`. Prefer it.
- Both need an **Admin API key** (`sk-ant-admin01-…`). Data usually lands within 5 minutes. There is **no per-request lookup**, and Anthropic sees only the operator's key, never which developer made a request.

**Design:**
- **Config:** an optional `[reconciliation]` section: `interval = "hourly" | "daily"` (required when the section is present), `drift_warn_percent` (default 2), and the Admin key from `ANTHROPIC_ADMIN_KEY` or `ANTHROPIC_ADMIN_KEY_FILE`, a `Secret`, read only by this job, never on the request path. Without the section the job is off. Startup warns that an Admin key is a powerful credential (it can manage the Anthropic org) and should be dedicated to this.
- **Scope:** Garmr should have its own Anthropic key, or its own workspace, so the provider's totals cover exactly Garmr's traffic. The job filters by that key's `api_key_id` (configured, or looked up once).
- **Each run** (on the hour, or at a set UTC hour daily, for the previous complete bucket plus a lag of at least 10 minutes for Anthropic's data to land, and re-checking the last few buckets, since late data can arrive):
  1. Fetch the provider's usage (and, daily, cost) for the bucket, by model and pricing dimension.
  2. Sum Garmr's settled ledger entries for the same bucket and dimensions.
  3. Store both in a new `provider_reconciliation` table (provider, bucket start and width, model, dimension, provider tokens and cost, Garmr tokens and cost, drift), append-only like the ledger; a re-check of a bucket adds a newer row, never edits one.
  4. Log a warning when drift exceeds `drift_warn_percent`, in tokens (which isolates catalog-price errors from traffic differences) and, daily, in dollars.
- **Hourly vs daily:** hourly compares **tokens** each hour, with the cost comparison still daily, since Anthropic's cost report is daily only. Daily compares both once a day.
- **Never adjusts budgets.** Drift can't be traced to a developer. It is a signal for the operator: catalog prices out of date, traffic using Garmr's key directly, things Garmr can't meter (code-execution container time), or Garmr's deliberate over-counting of cut-short responses (Garmr's total should sit slightly *above* Anthropic's).
- **Per-request disputes:** each ledger `settle` entry keeps Anthropic's `request-id` (Tasks 8–10), to quote to Anthropic support.

**Dashboard:**
- The admin API gains `GET /admin/v1/provider-costs` (read-only, paged): per bucket and model, the provider's tokens and USD beside Garmr's, and the drift. This gives the 2c web UI (and the 2b CLI and MCP server) one source.
- The 2c UI shows it as a chart of provider cost over time against Garmr's recorded spend, with drift highlighted and a per-model breakdown. Per-team and per-developer views stay Garmr-only (the provider can't split them), labelled as Garmr's records.
- M3's Prometheus metrics add the latest provider cost and drift as gauges.

**Fits:** milestone 3 (budget visibility), building on the ledger from 2a. The `request-id` column lands in 2a now (Task 9).

## Decisions on enforcement strategies (2026-11-06)

1. **The strategy is a policy**, set per org, unset inheriting. Revised in Task 9's review: **a team can only tighten** (the maintainer's choice), for every policy, not only enforcement.
2. **The default is strict.**
3. **Loose mode counts the estimate against the budget when usage is unknown or cut short**: `max(estimate, priced known part)`, like strict mode's fallback.

The admin "console" for this is the seed file now and the admin API (Task 12); the web UI is milestone 2c.

Also decided: **Anthropic's `request-id` is stored** on every ledger entry; **provider reconciliation** is a report-only job, configurable as hourly or daily, with the provider's cost shown in the dashboard (milestone 3; see "Provider reconciliation"). The Admin key it needs is accepted as a cost: optional, dedicated, read only by that job.

## Decisions on the open questions (2026-11-05)

1. **A developer's budget is per team membership.** Alice in Payments and Alice in Search have separate developer budgets, each under its team's budget.
2. **Reservations cover the full `max_tokens`.** Near the cap, a request asking for a large `max_tokens` is blocked. Overshoot comes only from input under-estimates.
3. **Rejected requests (403, 503) are recorded as log lines only.** The ledger holds only requests that could cost money.
4. **The outage buffer is lost if Garmr stops mid-outage.** The container stays stateless, and Garmr logs the lost count and dollar amount at error level on exit.

## Acceptance
- [ ] Tasks 1–14 complete, each reviewed (`/rust-review`, plus the security review where marked)
- [ ] Overshoot ≤ 5% in default mode (Task 13)
- [ ] `docker compose up` quick start works from clean
- [ ] Docs, README, CLAUDE.md and PRD updated
