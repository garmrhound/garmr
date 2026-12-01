# Plan: Milestone 4b: First run and developer experience

**Source PRD**: `.claude/prds/ai-gateway.prd.md`
**Selected Milestone**: 4b. First run and developer experience
**Complexity**: Large. Postgres becomes optional, which touches config, startup and every store-backed trait. A new CLI surface and two new response surfaces (`/v1/models`, the cost header). The maintainer-facing vocabulary is renamed with aliases, and the release and community engineering starts from nothing (there is no `.github/` yet).
**Status**: DONE (2026-11-16, merged in #29). Confirmed by the maintainer on 2026-11-15, with Decision 8 as recommended. Task 1, Wave 1, Wave 2 step 1 (Tasks 3, 4, 5, 7 and 10) and Task 9 (renames with aliases, the vocabulary freeze) done and merged into `main` (2026-11-16; see Progress); the hardening branch (from the dependency review) and Task 15b (first contributions) done and merged; next: the remaining 4b tasks (the CHANGELOG, the README rewrite, `scripts/first-run.sh`, the ephemeral bench, the rest of 19, then 20 and 21).

## Summary

Today a first request needs Postgres, a config file, a seed file and an Anthropic key. Milestone 4b makes Garmr something a stranger can try and an organisation can adopt:

- **Zero to first request.** One image runs in two modes, chosen by `DATABASE_URL`. In **ephemeral** mode, keys, budgets and spend live in memory, behind the traits `AppState` already uses.
  - It follows a container contract: `$PORT`, `/readyz`, logs on stdout, a clean shutdown on SIGTERM.
  - New commands: `garmr init`, `check` and `version`.
  - New responses: `GET /v1/models`, an `x-garmr-cost-usd` header, and stable refusal reason codes in both error shapes.
  - **Metric:** a first request within 5 minutes and 3 commands.
- **The vocabulary freeze.** The glossary's names reach config, the seed, the admin API and the docs. The old names keep working as deprecated aliases. The schema is unchanged: names are mapped at the edges.
- **Open-source readiness.** The work splits into four groups:
  - public CI on every PR;
  - signed multi-arch releases with an SBOM and provenance;
  - the governance, security and contribution files, plus `#![forbid(unsafe_code)]`, a CHANGELOG and an MSRV policy;
  - a README rewrite, `docs/limitations.md`, a page of platform gotchas, and a check, run in CI, that a fresh clone reaches a first request.

## Decisions (defaults proposed; confirm or change before the task that needs them)

1. **The ephemeral dev key** (Task 2). `GARMR_DEV_KEY`, if set, is used, so the key can be pinned across restarts. Otherwise Garmr generates one key at startup and prints it once. It goes to **stderr** as plain text, outside the JSON log stream, so log shippers that read stdout never carry it. The startup banner says where the key went.
2. **The ephemeral budget** (Task 2). A $5 daily hard cap for the dev member, overridable with `GARMR_DEV_DAILY_USD`. Enforcement is strict. `on_store_unavailable` doesn't apply, since there is no store to lose.
3. **The cost header** (Task 7). Headers leave before a stream's usage is known. So:
   - **Non-streamed JSON:** `x-garmr-cost-usd` is the **settled** cost. The body is buffered up to `MAX_METERED_JSON_BYTES` before the headers are sent. A non-stream client waits for the whole body anyway.
   - **Streams, and bodies over the cap:** the header is the **admission estimate**, marked `x-garmr-cost-basis: estimate`.
   - **Refusals:** `0`.
   - The ledger stays the record. The header is a convenience, documented as such.
4. **Reason codes** (Task 8).
   - Both shapes get an additional `garmr` object inside `error`: `{"reason", "request_id", "resets_at"?}`. They also get an `x-garmr-reason` header.
   - OpenAI's `code` keeps its current values (`insufficient_quota` and the others), because SDKs and agents already branch on them.
   - This deliberately ends the "Anthropic shape byte-for-byte unchanged" rule for error bodies. The SDKs ignore unknown fields. The CLAUDE.md rule is reworded.
5. **The member rename** (Task 9). In the admin API, `/admin/v1/members` becomes the name and `/admin/v1/developers` stays as an alias until 1.0. The `developer` field names in the JSON follow, with the old names accepted on input.
   - Metrics labels are renamed **without** an alias, since nobody depends on them yet: `developer` becomes `member`.
   - Rust names and the schema stay as they are (internal).
6. **`[[extensions]]`** (Task 11). A design draft in an ADR only. Config refuses the table with a pointer to milestone 5 (YAGNI: nothing reads it yet).
7. **Deferred out of 4b** (recorded in the PRD). The OpenSSF Best Practices badge and GitHub Discussions are things you do on GitHub after the repo is public. Changed by the maintainer on 2026-11-16: issue templates and 15 to 20 labelled good-first issues are done before launch (Task 15b). The callout schema crate goes to milestone 5, which defines `garmr-callout/v1`.
8. **Public-release decisions** (decided 2026-11-15):
   - **Git history is not rewritten**, unless the pre-publication scan finds a real secret or personal data. Checked on 2026-11-15:
     - all 65 commits use the GitHub no-reply address;
     - no real key pattern (`sk-or-v1`, `sk-proj`, `sk-ant-api`) appears anywhere in `git log -p`.
     - A rewrite would break the commit references the PRD uses and lose an honest history.
   - **`.claude/` stays tracked** as public design history (the PRD and the milestone plans), lightly curated:
     - a short `.claude/README.md` says these are working documents and the plans are historical, with the ADRs and `docs/` as the reference;
     - a pass edits wording meant only for the maintainer, never deleting history;
     - `.gitignore` covers `.claude/settings.local.json` and any local session or memory files.

9. **After Wave 1** (decided by the maintainer, 2026-11-15):
   - `MAINTAINERS.md` lists the maintainer as "Independent".
   - The ephemeral-only variables are refused in durable mode, never warned about and ignored: `GARMR_DEV_KEY` (and `_FILE`), `GARMR_DEV_DAILY_USD`, `GARMR_SEED_FILE` and `GARMR_ALLOW_EPHEMERAL`.
   - The generated dev key keeps going to stderr. The docs say container runtimes store stderr with stdout, and recommend `GARMR_DEV_KEY` beyond a local trial.
   - The CI and release workflows merge before the repo is public. The Scorecard upload, and possibly the arm64 release jobs, fail until it is.
   - `GARMR_DEV_DAILY_USD=0` stays a kill switch that refuses everything, free models included, as a $0 budget does everywhere. Free models cost $0, so a positive cap never stops them. "Free models only" is a model allowlist (milestone 6). A token cap for ephemeral mode is added only if needed.
   - The strict latency target (under 20 ms p99) is per request, one request at a time on a budget. Concurrent requests on one budget queue on its counter rows: reported separately, with their own target in milestone 5 (reservation redesign). The PRD's Success Metrics say so.

## Design

### Store modes

| | Ephemeral (`DATABASE_URL` unset) | Durable (`DATABASE_URL` set) |
|---|---|---|
| `KeyStore` | `ControlCache` over a `ControlSnapshot` built in memory: the dev key, or a seed from `GARMR_SEED_FILE` (needs `GARMR_ALLOW_EPHEMERAL=1`) | as today |
| `BudgetGate` | `MemoryBudgetGate`: the same `store::check` rule over in-memory counters (the ones `Outage` keeps today, extracted) | `PgBudgetGate` |
| `UsageSink` | logs plus metrics (`MetricsSink` over `MemorySink`, which logs and settles into the memory counters) | ledger, logs plus metrics |
| Admin API | `[admin]` refused at config load | as today |
| Signals | startup banner, `garmr_store_mode{mode="ephemeral"}`, `x-garmr-store: ephemeral` on every response | `garmr_store_mode{mode="durable"}` |

`Config` gets `store: StoreConfig { Ephemeral, Durable(DatabaseConfig) }` instead of a required `database`. A config file is optional. Without one, the defaults are:
- listen on `0.0.0.0:$PORT` (default 8080) in the image, and `127.0.0.1:8080` outside it;
- the providers come from the provider keys that are set (`ANTHROPIC_API_KEY` gives `anthropic`, `OPENAI_API_KEY` gives `openai`, each with its built-in catalog);
- no provider at all is allowed. Garmr starts, and every routed request is a 404 with a reason code saying no provider is configured.

### Container contract

- `GARMR_LISTEN_ADDR` replaces `server.listen_addr`, and `$PORT` replaces only its port (never widening the bind). The image sets `GARMR_LISTEN_ADDR=0.0.0.0:8080`.
- `/healthz` is liveness (unchanged).
- `/readyz` returns 200 only once the key snapshot has loaded, and 503 during shutdown drain.
- Logs are JSON on stdout (already).
- SIGTERM drains (already, `main.rs:448`).
- Secrets come from env or `*_FILE` (already).
- **Single-port mode** (`server.single_port = true`, off by default) mounts the admin router at `/admin/v1/...` and metrics at `/metrics` on the gateway listener, each keeping its own token middleware. When it is on, a separate `listen_addr` for either is refused.

### CLI

| Command | Does |
|---|---|
| `garmr` / `garmr serve` | Runs the gateway (`serve` is new, an explicit alias) |
| `garmr init [--path P]` | Writes a commented starter `garmr.toml` using only frozen names. Refuses to overwrite. No secrets in the file. |
| `garmr check [--config P]` | Loads and validates config and secrets (values never printed). Prints the routing table (model → provider → price source: catalog version or `config`, or `forward`/`unpriced`) and the store mode. Exit 0, or 1 with the validation error. Opens no network connections. |
| `garmr version` | Crate version, git commit (`build.rs`), built-in catalog versions, MSRV |
| `garmr keygen`, `help` | Unchanged |

## Patterns to Mirror

| Category | Source | Pattern |
|---|---|---|
| CLI parsing | `src/cli.rs:37` `parse_args` | Hand-written match over the args, `USAGE` constant, exit 64 on bad usage, no parsing crate |
| Startup | `src/main.rs:97` `run` | `anyhow` context on every step; "never serve with an unknown key set"; one log line per provider, never its URL |
| Config | `src/config.rs:325` `Config::load` | `deny_unknown_fields`, secrets via `secret()`/`optional_secret()` with `*_FILE`, errors never echo values (`toml_error::RedactedParseError`) |
| Storage behind traits | `src/budget/mod.rs:314` `BudgetGate`, `src/control/mod.rs:39` `ControlSnapshot::new` | `Arc<dyn …>` in `AppState`; a snapshot built without a database, as the tests already do |
| Memory admission | `src/store/check.rs`, `src/store/outage.rs:94` | One rule for whether a charge fits, against Postgres's counters or memory's |
| Errors | `src/error.rs:17` `GatewayError`, `into_response_as(ErrorShape)` | Static text, one render per shape, `retry_headers()` |
| Deprecated alias | `[upstream]` → `anthropic` (`Config::upstream`), the old `[[keys]]` refused with a pointer | Accept the old name, warn once at load naming the new one |
| Tests | `tests/healthz.rs`, `tests/common/gate.rs`, `tests/example_config.rs` | Real router against fakes; AAA; descriptive names; Postgres tests via `#[sqlx::test]` |
| Scripts | `scripts/live-openai-compatible.sh` | bash 3.2-safe, never prints a key, clear stop messages |

## Files to Change

| File | Action | Why |
|---|---|---|
| `src/config.rs`, `src/config/*.rs`, `src/config_tests.rs` | UPDATE | Optional file and `[database]`, `StoreConfig`, `$PORT`, `GARMR_CONFIG`, env-derived providers, `single_port`, renamed keys with aliases, `[[extensions]]` refused |
| `src/store/memory.rs` (or `src/memory/`) | CREATE | `MemoryBudgetGate` and the memory counters, extracted from `outage.rs` |
| `src/store/outage.rs`, `src/store/check.rs` | UPDATE | Share the extracted counters |
| `src/control/dev.rs` | CREATE | The ephemeral dev identity and snapshot |
| `src/admin/seed/*` | UPDATE | Seed into a memory snapshot (ephemeral); renamed keys with aliases |
| `src/main.rs` | UPDATE | Mode dispatch, banner, readiness flag, single-port wiring |
| `src/cli.rs`, `src/cli/{init,check,version}.rs`, `build.rs` | UPDATE/CREATE | New commands; git commit embedded |
| `src/lib.rs`, `src/models.rs` | UPDATE/CREATE | `/readyz`, `GET /v1/models`, `x-garmr-store`, single-port mounts |
| `src/proxy/*`, `src/metering.rs` | UPDATE | The cost header (buffered JSON, estimate otherwise) |
| `src/error.rs`, `src/provider/openai/error.rs`, `src/budget/headers.rs` | UPDATE | `ReasonCode`, the `garmr` error object, `x-garmr-reason`, `resets_at` |
| `src/admin_api/*`, `docs/admin-api.openapi.yaml` | UPDATE | `members` paths, slugs in every path parameter, `limit_usd`, renamed policy values |
| `src/metrics/*` | UPDATE | `garmr_store_mode`, `member` label |
| `src/lib.rs`, `src/main.rs` | UPDATE | `#![forbid(unsafe_code)]` |
| `Cargo.toml` | UPDATE | `rust-version` per the MSRV policy |
| `Dockerfile` | UPDATE | `ENV PORT=8080`, bind `0.0.0.0`, no config file needed |
| `.github/workflows/{ci,release,scorecard}.yml`, `.github/dependabot.yml` | CREATE | CI, release, Scorecard |
| `SECURITY.md`, `GOVERNANCE.md`, `MAINTAINERS.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `CHANGELOG.md`, `docs/ai-assistance.md` | CREATE | Open-source commitments |
| `README.md`, `docs/limitations.md`, `docs/platforms.md`, `docs/operations.md`, `docs/clients.md`, `docs/architecture.md`, `docs/adr/0005-extensions-config.md` | UPDATE/CREATE | Quickstart, caveats, gotchas, the extensions draft |
| `scripts/first-run.sh`, `scripts/stub-upstream.py`, `scripts/bench/*` | CREATE | The 5-minute fresh-clone check; a benchmark anyone can rerun |
| `tests/ephemeral.rs`, `tests/readyz.rs`, `tests/models.rs`, `tests/cost_header.rs`, `tests/reason_codes.rs`, `tests/single_port.rs`, `tests/aliases.rs` | CREATE | Integration coverage |
| `CLAUDE.md`, PRD | UPDATE | Module map, the shape rule, row 4b, "To check later" |

## Tasks

Each task is test-first (RED, then GREEN) with Arrange-Act-Assert tests. 🔒 marks a task that also gets the `security-reviewer` pass. Durable mode must behave exactly as today unless a task says otherwise: the whole suite stays green after every task.

### Phase 1: Zero to first request

#### Task 1: Optional config file and database, `GARMR_CONFIG`, `$PORT` 🔒
- **Action**:
  - Make `[database]` and the config file optional, through `StoreConfig`. `GARMR_CONFIG` becomes the variable, with `GATEWAY_CONFIG` as a deprecated alias: a warning, and an error if both are set and differ.
  - `$PORT` overrides the listen port.
  - Without a file, providers come from the provider keys that are set, with no provider required.
  - `[admin]` without a database is a config error.
- **Mirror**: `Config::load`, the `[upstream]` alias.
- **Validate**: config tests for the following, plus the full suite unchanged:
  - no file;
  - no database;
  - `[admin]` refused in ephemeral mode;
  - `PORT` valid and invalid;
  - both config variables set;
  - env-derived providers;
  - zero providers.

#### Task 2: Ephemeral stores 🔒
- **Action**:
  - Extract the in-memory spend counters from `Outage` into a shared type.
  - Write `MemoryBudgetGate`, which admits and settles with `store::check`.
  - Build the dev identity and snapshot (`GARMR_DEV_KEY` or a generated key, the daily cap from Decision 2).
  - Add an ephemeral `UsageSink` (built as `MemorySink`: it logs and also settles into the memory counters, so strict holds are released; see Progress).
  - A seed file (`GARMR_SEED_FILE`) loads into a memory snapshot only with `GARMR_ALLOW_EPHEMERAL=1`.
- **Mirror**: `PgBudgetGate`'s outage path, `tests/common/gate.rs` `FakeGate`.
- **Validate**:
  - unit tests: hold, settle and release are exact; a refusal holds nothing; strict refuses at the cap; daily reset at UTC midnight;
  - integration tests against a fake Anthropic and a fake OpenAI: the dev key works, a wrong key gets 401, the cap refuses with 403;
  - the generated key never appears on stdout or in a log line;
  - a seed without the flag is refused with a pointer.

#### Task 3: Startup banner, readiness and store mode
- **Action**:
  - The banner: mode, listen address, providers, where the dev key went, and "ephemeral: spend is lost on restart".
  - Add `/readyz`, plus `garmr_store_mode` and `x-garmr-store: ephemeral`.
  - The Dockerfile sets `GARMR_LISTEN_ADDR=0.0.0.0:8080` (so a platform's `PORT` changes only the port), drops its fixed `GARMR_CONFIG`, and runs with no mounted config.
- **Validate**:
  - `/readyz` returns 503 before the snapshot loads and during drain, and 200 otherwise;
  - the header is present on every response in ephemeral mode, including refusals and 404s, and absent in durable mode;
  - metrics test;
  - `docker run -e ANTHROPIC_API_KEY garmr` starts with no other flags (manual, recorded here).

#### Task 4: Single-port mode 🔒
- **Action**: `server.single_port` mounts the admin and metrics routers on the gateway listener, each keeping its own token. If it is on, a separate `listen_addr` for either is refused.
- **Validate**:
  - a gateway key never opens `/admin/v1` or `/metrics`, and an admin token never opens `/v1/*`;
  - off by default, the gateway listener serves no `/admin` or `/metrics` paths (404);
  - a config with both single-port and a separate address is refused.

#### Task 5: `garmr init`, `check`, `version`, `serve`
- **Action**: as in the CLI table above. The `check` routing table reuses `Providers` and `Catalog` (no network). `version` reads the git commit from `build.rs`.
- **Mirror**: `src/cli.rs`, `keygen`'s output.
- **Validate**:
  - `parse_args` tests for each command;
  - `init` refuses to overwrite and its output passes `check`, tested like `tests/example_config.rs`;
  - `check` prints the expected routing table for a two-provider config and never prints a secret value;
  - `check` exits 1 on an invalid config.

#### Task 6: `GET /v1/models` 🔒
- **Action**: Gateway-key auth. Lists the models the caller can route: configured models and catalog models per provider. A forwarding provider shows only its listed models (what it forwards is open-ended), as `docs/clients.md` says. The shape depends on the request:
  - with an `anthropic-version` header, Anthropic's (`data[].type = "model"`, `has_more`, `first_id`, `last_id`);
  - otherwise, OpenAI's (`object: "list"`, `data[].owned_by` = provider slug).
- **Validate**:
  - the shape for each header;
  - sorted and stable;
  - 401 without a key, in the matching shape;
  - lists no model of an unconfigured provider;
  - checked against how the OpenAI and Anthropic SDKs parse it (from their documented shapes; no real API).

#### Task 7: `x-garmr-cost-usd` 🔒
- **Action**: Decision 3. Decimal dollars, six places, never negative. The header is added after the upstream filter, so an upstream can never set it.
- **Mirror**: `src/budget/headers.rs`.
- **Validate**:
  - non-streamed: the header equals the settled ledger cost (Postgres test);
  - a stream gets the estimate with `x-garmr-cost-basis: estimate`;
  - a body over the cap falls back to the estimate;
  - refusals get `0`;
  - an upstream-sent `x-garmr-cost-usd` is dropped;
  - a forwarded, unpriced model gets an estimate of `0` with basis `unpriced`;
  - latency: a non-streamed body is sent in full only once, with no change to the stream path.

#### Task 8: Stable refusal reason codes
- **Action**: `ReasonCode`, a closed enum with stable snake_case strings, one per `GatewayError` and `AdmitError` cause. The full list goes in `docs/clients.md`, with what to do next for each. Every error body gets the `garmr` object (`reason`, `request_id`, and for budget refusals `resets_at` from the period that refused) and the `x-garmr-reason` header (Decision 4).
- **Validate**:
  - one test per reason in each shape;
  - `resets_at` is the next daily, weekly or monthly UTC start;
  - existing error tests are updated for the new object, with no other field changed;
  - the text stays static (no request data).

### Phase 2: The vocabulary freeze

#### Task 9: Renames with aliases 🔒
- **Action**:
  - `on_unknown_model` becomes `on_unpriced_model`, and `charge_reservation` becomes `hold_estimate`, in config, the seed and the admin API. They map to the existing schema values at the edge, with no migration.
  - `developer` becomes `member` in the admin API and seed (Decision 5).
  - `[upstream]` gets a deprecation warning. `garmr init` writes only `[[providers]]`.
  - Reserve ADR 0006's names in the glossary and docs, with no config yet: *model alias* (the canonical name clients send), *pinned alias* (an operator-declared name that goes to one provider, never falling back), *provider location* (a provider slug per location, such as `vertex-global`). Milestone 8 adds them without renaming anything after the first public release.
  - Every alias is accepted on input, warns once at load or per admin call (logged), and is documented with its removal at 1.0.
  - Output always uses the new names.
- **Validate**: `tests/aliases.rs`:
  - each old name still works;
  - the new names work;
  - both forms in one document are refused;
  - output uses only the new names;
  - the schema tests are unchanged.

#### Task 10: Slugs and `limit_usd` in the admin API 🔒
- **Action**: Every path parameter takes a UUID or a slug (org, team, member, key name where unique). Every money field in a response gets a decimal `*_usd` string next to its micros. The OpenAPI file is updated, and the route-table test keeps it in step.
- **Validate**: admin API tests:
  - for each resource, by slug and by UUID;
  - a slug that matches nothing is 404;
  - a slug can never be confused with a UUID (UUID-looking slugs are already invalid, or are refused at creation);
  - `limit_usd` equals micros ÷ 10⁶ exactly.

#### Task 11: The `[[extensions]]` draft
- **Action**: ADR 0005 holds the config shape (`slot`, `url`, `timeout_ms`, `on_failure`, `capabilities`) and the glossary. Config refuses `[[extensions]]` with "planned for milestone 5" (Decision 6).
- **Validate**: config test; `scripts/check-diagrams.sh` if a diagram is added.

### Phase 3: Open-source readiness

#### Task 12: Code hygiene for release
- **Action**:
  - Add `#![forbid(unsafe_code)]` to `lib.rs` and `main.rs`; there is no `unsafe` today.
  - The MSRV policy is latest stable minus two. Today that means `rust-version = "1.98"` (stable 1.100.0, released 2026-11-09), from the 1.94 that was in `Cargo.toml`.
  - Add `CHANGELOG.md` (Keep a Changelog). It starts at 0.1.0 and sums up milestones 1 to 4b.
- **Validate**: `cargo +1.98 check --all-targets` passes; the full validation passes.

#### Task 13: CI on every PR
- **Action**:
  - `ci.yml`: fmt, clippy `-D warnings`, tests against a Postgres service container, `cargo llvm-cov --fail-under-lines 80`, `cargo deny check`, an MSRV check, `scripts/check-diagrams.sh`, and the first-run check from Task 17.
  - `scorecard.yml`: the OpenSSF Scorecard.
  - `dependabot.yml`: Cargo, GitHub Actions and Docker.
  - Actions pinned by commit SHA, with least-privilege `permissions:`.
  - Once Task 17 lands, uncomment the `first-run` job in `ci.yml` and add `first-run` to the `ci` job's `needs`.
- **Validate**: a PR on a branch goes green. Scorecard's results are reviewed, and the real issues are fixed or recorded here.

#### Task 14: Signed multi-arch releases 🔒
- **Action**: `release.yml` runs on a `v*` tag and produces:
  - an amd64 and arm64 image on GHCR (buildx);
  - static musl binaries for both, with checksums;
  - cosign keyless signatures;
  - an SPDX SBOM (`syft`);
  - SLSA provenance (`slsa-github-generator`);
  - a GitHub release with the CHANGELOG section.
- **Validate**: a pre-release tag (`v0.1.0-rc.1`) on a fork or the private repo. `cosign verify` and the provenance verification pass, the image runs on both architectures, and the binary runs on a clean Linux box. Recorded here.

#### Task 15: Community and security files
- **Action**:
  - `SECURITY.md` with GitHub private vulnerability reporting, enabled in the repo settings by you.
  - `CONTRIBUTING.md` with the DCO, the workflow from CLAUDE.md, and how to run the checks.
  - `CODE_OF_CONDUCT.md`: the Contributor Covenant 2.1 text, copied from its official source, never written from memory.
  - `GOVERNANCE.md` and `MAINTAINERS.md`.
  - The AI-assistance policy.
  - A DCO check in CI.
- **Validate**: every link resolves; the DCO check fails on an unsigned commit in a test PR.

#### Task 15b: First contributions (added by the maintainer, 2026-11-16)
- **Action**:
  - GitHub issue forms in `.github/ISSUE_TEMPLATE/`: bug report, feature request, new OpenAI-compatible provider (pricing page, quirks, the live check and its cost), and a `config.yml` that sends security reports to private reporting.
  - `docs/first-contribution.md`, "Your first contribution": setup, the checks (linked, not copied), a plain map of the code, how work is done here (tests first, DCO, the AI-assistance policy), and one worked example (adding an OpenAI-compatible provider with a live check). CLAUDE.md is too dense for a newcomer.
  - 15 to 20 good-first issues drafted in `.claude/plans/ai-gateway-m4b-good-first-issues.md`, new OpenAI-compatible providers with a live check first, then small, safe follow-ups. Created on GitHub, with their labels, before launch, after the maintainer approves the list.
- **Validate**: every path, command and link in the guide and the drafts exists; each issue is small, safe (nothing in admission, settlement, the ledger, keys, auth or the parsers) and has testable acceptance criteria; `tests/vocabulary.rs` passes.

#### Task 16: README rewrite and docs
- **Action**:
  - The logo header is already in place (`assets/brand/`); keep it above the H1 when rewriting the opening.
  - The README opens with the new headline (the PRD's Hypothesis, reworded 2026-11-16: dollar caps that hold under concurrency, recorded cost that matches the invoice), claimed only as far as tests show it (Honest claims), and a short demo recording: a VHS tape (`scripts/demo.tape`) recorded against `scripts/stub-upstream.py`, so it costs nothing and anyone can re-record it.
  - It says plainly, up front, that Garmr is built with Claude Code, beside the test coverage and the review process (tests first, independent Rust and security reviews, every finding checked), linking `docs/ai-assistance.md`. Some developers distrust AI-built projects: owning it beats having it "discovered" in the launch thread (the maintainer, 2026-11-16).
  - Then a 60-second quickstart (three commands). Then integration snippets (OpenAI and Anthropic SDKs in Python and TypeScript, Vercel AI SDK, LangChain, OpenAI Agents SDK, Claude Agent SDK, Claude Code, Cursor), the two modes, and links to the docs.
  - `docs/limitations.md` gets the caveats, moved out of the README's "Not there yet" and the PRD's deferred lists.
  - `docs/platforms.md` gets the gotchas from the PRD's Deployment section.
  - The other docs move to the frozen vocabulary.
- **Validate**:
  - each snippet is checked against its SDK's current docs on the day (base URL and key only);
  - the quickstart is run as written (Task 17);
  - no doc uses a deprecated name except in the alias table;
  - `scripts/check-diagrams.sh` passes.

#### Task 17: The fresh-clone check
- **Action**: `scripts/first-run.sh` follows the README quickstart exactly: clone, `docker build`/`docker run`, one request.
  - The request goes to `scripts/stub-upstream.py`, a stdlib-only fake Anthropic and OpenAI endpoint, through the provider base URL. No real API.
  - The script times the run and counts the commands. It fails over 5 minutes or 3 commands, excluding the image build in CI, where caching varies; the build time is reported separately.
- **Validate**: it runs in CI (Task 13) and locally on macOS under bash 3.2.

#### Task 18: A benchmark anyone can rerun
- **Action**: `scripts/bench/`: a fixed load (`oha` or a small Rust client) against the stub upstream, run in both modes and under both enforcement strategies. It reports p50 and p99 overhead against the PRD targets (soft cap under 5 ms p99, hard cap under 20 ms p99). The results are recorded in `docs/` with the hardware. It is not a CI gate yet: milestone 5 adds the gate.
- **Validate**: two runs on the same machine agree within the noise; the method is documented.

#### Task 19: Deferred housekeeping
- **Action**: Fold in the small items from "To check later":
  - the `scripts/smoke-test.sh` bash 3.2 fix (the nested `$( … )` JSON body);
  - move `LogThrottle` out of `auth`;
  - `AppState::new` takes `Upstream` by value;
  - fix the CLAUDE.md `Outage::stats` wording;
  - investigate the two intermittent loose `settle_pg` tests, checking the clock hypothesis. A fix if found, else a recorded finding.
- **Validate**: the full validation; the smoke test runs under `/bin/bash` 3.2 (manual).

#### Task 20: Review and checkpoint
- **Action**: Run `/rust-review` and `security-reviewer` in parallel. The security review focuses on:
  - the generated dev key's exposure;
  - memory admission against Postgres's;
  - single-port token separation;
  - `/v1/models` leaking providers;
  - the cost header's trust boundary;
  - aliases accepting conflicting input;
  - the CI and release workflows' permissions and pinning.

  Fix CRITICAL and HIGH, and record deferrals in "Review follow-ups". Then the full validation, the smoke test, and `scripts/live-openai-compatible.sh` with `PROVIDER=openrouter` (free).
- **Validate**: as listed.

#### Task 21: Scan, then publish
- **Noted 2026-11-16:** enable private vulnerability reporting when the repo goes public (SECURITY.md and `.github/ISSUE_TEMPLATE/config.yml` rely on it).
- **Noted 2026-11-16:** right after the repo goes public, upload the social preview (Settings → General → Social preview → Edit → `assets/brand/garmr-social-preview.png`). GitHub offers it only on public repositories, or private ones that already had an image, so it can't be set before launch.
- **Noted 2026-11-16:** the Google Cloud project ID of the Vertex probe was removed from the PRD, and later the same day from the whole history (Progress, "History rewrite"). The interviewee's name was already removed from history (rewritten 2026-11-16). Commit authorship is clean.
- **Action**:
  - Curate `.claude/` as Decision 8 says: the README, the wording pass, the `.gitignore` entries.
  - Scan the tree and the full history.
  - If the scan finds a real secret or personal data, rewrite the history once, with a verified backup, before the first public push. Otherwise, no rewrite.
  - Then you make the repo public and enable private vulnerability reporting, followed by the deferred GitHub-side items (Decision 7).
- **Validate**: `ecc:opensource-sanitizer` and `gitleaks detect --log-opts=--all` pass, or every warning is reviewed and recorded here.

## Validation

```bash
docker compose up -d --wait postgres
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check
cargo +1.98 check --all-targets                       # MSRV
scripts/check-diagrams.sh
scripts/first-run.sh                                  # fresh clone to first request, stub upstream
ANTHROPIC_API_KEY=... scripts/smoke-test.sh           # durable mode unchanged (run by the maintainer)
PROVIDER=openrouter OPENROUTER_API_KEY=... scripts/live-openai-compatible.sh   # free (run by the maintainer)
```

## Risks

| Risk | Likelihood | Mitigation |
|---|---|---|
| Making Postgres optional changes durable behaviour | Medium | `StoreConfig` is a closed enum chosen once at startup. Durable wiring is unchanged and the full suite runs in durable mode. Ephemeral has its own tests. |
| Memory admission drifts from Postgres admission | Medium | One rule (`store::check`) and one counter type shared with the outage path. Tests run the same budget cases against both gates. |
| The dev key leaks through logs | Medium | It goes to stderr, outside the JSON stream, and only once. A test asserts it never appears in log output. `GARMR_DEV_KEY` lets operators pin it instead. |
| Buffering non-streamed JSON for the cost header adds latency or memory | Low | Bounded by `MAX_METERED_JSON_BYTES`, then the estimate. Streams are untouched. The bench (Task 18) measures it. |
| The reason-code object breaks a strict client | Low | Only additive fields. SDKs ignore unknown fields. OpenAI's `code` values are unchanged. |
| Aliases make config ambiguous | Medium | Old and new forms of one key in the same document are refused. Every alias warns. All are removed at 1.0. |
| Release supply chain (unpinned actions, broad tokens) | Medium | Actions pinned by SHA, least-privilege permissions, keyless signing, provenance, and Scorecard in CI. |
| 4b is large for one milestone | High | The three phases commit and push separately, each with the full validation. Phase 1 alone meets the 5-minute metric. |
| History rewrite loses work | Low | A verified backup first. Done once, before the first public push. |

## Acceptance

- [x] `docker run` with one provider key gives a working gateway: a first request within 5 minutes and 3 commands, checked by `scripts/first-run.sh` in CI
- [x] Ephemeral mode enforces the dev budget and says it is ephemeral (banner, metric, header). Durable mode is unchanged (suite and smoke test).
- [x] `/readyz`, `$PORT` and single-port mode work as the container contract says
- [x] `garmr init`, `check`, `version` and `GET /v1/models` work as specified
- [x] Every proxied response carries `x-garmr-cost-usd` (auth 401s and unknown routes carry none, by design), and every refusal a stable reason code, request ID and, for budgets, reset time, in both shapes
- [x] The frozen vocabulary is in config, the seed, the admin API and the docs, with the old names accepted and warned
- [x] CI is green on every PR. A signed multi-arch pre-release with an SBOM and provenance has been verified.
- [x] The community and security files are in place. `#![forbid(unsafe_code)]` is set. CHANGELOG and MSRV are done.
- [x] README, `docs/limitations.md` and `docs/platforms.md` are written. CLAUDE.md and the PRD are updated.
- [x] Coverage ≥ 80%; `cargo deny` passes; reviews are done; CRITICAL and HIGH fixed
- [x] The public-release decisions are made (Task 21: Decision 8 required no rewrite; the maintainer chose to remove the old project ID from history anyway, done 2026-11-16)

## Progress

### Task 1 (2026-11-15): done
Two parts:
- **1a:** `StoreConfig`, `ConfigLocation`, `PORT`, the optional file.
- **1b:** Anthropic optional, and providers taken from the environment with no file.

**Choices made while building:**
- `[database]` without `DATABASE_URL` is refused rather than run ephemeral, since it is most likely a forgotten URL.
- `PORT` alone binds `0.0.0.0`; with `server.listen_addr` it replaces only the port.
- `[upstream]` or an `anthropic` entry still needs the key. Without either, the key alone configures Anthropic.
- Only zero-config (no file) takes providers from the environment (`OPENAI_API_KEY` gives `openai`). A file says exactly which providers exist.
- Until Task 2, `main` refuses ephemeral mode with a clear message.

**Status:** 47 config tests in `config/mode_tests.rs`, one registry test, and one integration test (`/v1/messages` with no Anthropic provider is a 404, recorded). The full suite is green, clippy is clean, and all 28 diagrams render.

**Reviews:** `/rust-review` and `security-reviewer` found no CRITICAL. Fixed:
- **Security H-1 (latent, real once Task 2 lands).** A config file with no `[database]` and a missing `DATABASE_URL` would have gone ephemeral silently and lost spend. Now only no file at all is implicitly ephemeral; a file needs `GARMR_ALLOW_EPHEMERAL=1` (exactly `1`).
- **`PORT` alone no longer binds `0.0.0.0`.** It replaces only the port, so it never widens the bind (both reviews' MEDIUM). `GARMR_LISTEN_ADDR` replaces the address: the image will set it to `0.0.0.0:8080` (Task 3), and a platform's `PORT` then changes only the port.
- **`probe_default_file`.** Only "not found" means no default file; other failures are errors. Startup logs which file was loaded, or that there is none (both reviews' MEDIUM).
- **Empty provider keys count as unset**, while an empty `DATABASE_URL` stays an error.
- **Docs.** "Anthropic is always a provider" fixed in operations, architecture and usage-accounting. The Anthropic key alone still configures Anthropic with a file, documented and tested.
- **Smaller fixes:**
  - the per-request 404 log is now `debug`;
  - test gaps filled (key and URL `_FILE` forms, IPv6 with `PORT`, `unwrap_err` in place of `unreachable!`).

**Left as is (LOW):**
- `PORT=+8080` is accepted (`u16::from_str`); it's harmless.
- A non-UTF-8 `GARMR_CONFIG` counts as unset.
- The README and `garmr help` still say `DATABASE_URL` is required. That stays true until Task 2 wires ephemeral mode, which updates them. **Fixed:** `garmr help` in Task 2, the README in the Wave 1 merge's docs pass.

### Wave 1 (2026-11-15)
Eight branches built in parallel worktrees: Tasks 2, 6, 8, 11 with 12 (first part), 13 and 14, 15, 17a and 18a, and two Task 19 items. Each agent recorded the CLAUDE.md, README and plan changes it needed; they were applied after the merge.

### Task 2 (2026-11-15): done
- **Built:**
  - `store/spend.rs`: `SpendCounters`, the in-memory counters moved out of `Outage`, shared by the outage path and ephemeral mode.
  - `store/memory.rs`: `MemoryBudgetGate` (the same `gate::plan`, `check_for` and `check` rule as `PgBudgetGate`, against `SpendCounters`) and `MemorySink`, from `memory_store(cache, default_tool_uses)`.
  - `control/dev.rs`: `EphemeralSource::from_env`, `DevKey` (pinned or generated), `dev_snapshot`, `refuse_in_durable_mode`.
  - `Seed::snapshot` (`admin/seed/memory.rs`): a validated seed into a `ControlSnapshot`, no audit, versions without `effective_from` starting at load time.
  - `main.rs`: `run_durable` and `run_ephemeral` (no admin API, `Refresher` or writer); `config::read_optional_secret`; `garmr help` lists the ephemeral variables and no longer says `DATABASE_URL` is required.
- **Choices made while building:**
  - **The seed path is `GARMR_SEED_FILE`**, because ephemeral mode forbids `[database]`, where `seed_file` lives. It needs `GARMR_ALLOW_EPHEMERAL=1`, and `GARMR_DEV_KEY` or `GARMR_DEV_DAILY_USD` alongside it are refused.
  - **Durable mode refuses the ephemeral variables** (`GARMR_SEED_FILE`, `GARMR_DEV_KEY` or its `_FILE`, `GARMR_DEV_DAILY_USD`) at startup, so they are never silently ignored. Durable startup changes only when one of them is set.
  - **The settings are read in `control::dev`**, not added to `StoreConfig`: `StoreConfig::Ephemeral` keeps its unit shape, so Tasks 3 and 5, which match on it, merge cleanly.
  - **The sink is `MemorySink`, not log-only.** It logs through `LogUsageSink` and settles into the memory counters by `Pending::delta`; without that, strict holds would never be released. `MetricsSink` wraps it when `[metrics]` is set.
  - **A pinned key must have `garmr keygen`'s shape** (`sk-garmr-` and 64 hex digits); a hand-chosen one is refused. The cap allows $0.
  - **The dev identity** uses fixed UUIDs and the slug `dev` for org, team, developer and key label.
  - **Task 3 still owns** the banner, `garmr_store_mode` and `x-garmr-store`. Task 2 logs only a `warn` line ("ephemeral mode: … lost on restart"), an `info` line saying where the dev key went, and `store = "ephemeral"` on the "gateway listening" line.
- **Test-first, mostly.** The dev settings, the seed in memory, the `cli` usage and the binary tests were each written first and seen failing. The memory gate was written alongside its unit tests, which were never seen failing; a parity test then confirmed its decisions equal `PgBudgetGate`'s.
- **Validation:** unit tests beside `memory.rs`, `dev.rs` and `seed/memory.rs`; `tests/ephemeral.rs` against a fake Anthropic and a fake OpenAI (the dev key works, a wrong key is refused in each route's shape, the cap refuses before any provider is called), then the real binary: a generated key goes once to stderr and never to the stdout log, a pinned key is never printed, a seed without the opt-in is refused with a pointer.
- **Found on the way:** `#[sqlx::test]` databases collide across worktrees running the same test at once, and the `overshoot` fleet test is load-sensitive (both in the PRD's "To check later").

### Task 6 (2026-11-15): done
- **Built:** `src/models.rs`, `GET /v1/models`, behind the new `auth::require_identity_by_client`; `ErrorShape::of_client` and the `ANTHROPIC_VERSION` header constant in `error.rs`; `Catalog::display_name`. The router gains an either-shaped layer.
- **Choices made while building:**
  - **Each shape lists what its route serves.** Anthropic's list holds the models `/v1/messages` serves (`anthropic`'s catalog); OpenAI's holds those `/v1/chat/completions` routes by name (OpenAI Chat providers). A combined list would show unusable models: `/v1/messages` always goes to Anthropic, and chat completions answers 404 for a Claude model.
  - **A forwarding provider shows only its listed models**, with no placeholder entry (the plan said one entry; the task text was followed, and the plan is corrected above).
  - **Pagination parameters are accepted and ignored**: one page, `has_more` false. `GET /v1/models/{id}` is not served and stays a 404.
  - `tests/not_found.rs` checked that `GET /v1/models?limit=1000` was a 404; it now checks `GET /v1/models/claude-fable-5-1` as the unserved path.
- **Validation:** `tests/models.rs` (each shape by header, sorted and stable, 401 in the matching shape, no unconfigured provider's models, a forwarding provider's listed models only, nothing recorded or held), unit tests in `models.rs`; the shapes follow the two APIs' documented list responses.

### Task 8 (2026-11-15): done
- **Built:** `error/reason.rs`, `ReasonCode` (18 codes); the `garmr` object and `x-garmr-reason` in both shapes; `resets_at` from `Period::next_start` of the request's start; the request ID from a task-local (`request_id::current()` and `scope()`).
- **Choices made while building:**
  - **`AdmitError` gained one method**, `into_gateway_error(started_at)`, and nothing else, so Task 2's construction sites needed no edits. For `Exhausted` it sets `resets_at`; every other variant converts as `From` does. `From<AdmitError>` stays; an exhausted budget converted that way has no `resets_at`. The proxy's refusal path calls the method.
  - **`GatewayError::BudgetExhausted` is now a struct variant**, `{ message, resets_at }` (it was a tuple variant). Only `error.rs`, `openai/error.rs` and `budget/mod.rs` built or matched it.
  - **A new variant, `ProviderNotPriced`**, so `AdmitError::NoPriceBook` gets its own reason. It renders exactly as `ModelNotPriced` does (status, message, both shapes' types and codes, retry headers); only the reason differs.
  - **One `budget_exhausted` reason**, not one per scope: the message already says whose budget it is, `x-garmr-budget-exhausted` names a team or developer budget, and a per-scope code would have frozen `developer` just before Task 9 renames it to `member`.
  - **Not covered:** hosted providers' passed-through error bodies (OpenAI, Anthropic) carry no `garmr` object and no `x-garmr-reason`, and `docs/clients.md` says the absence means the error came from the provider. Axum's own responses (a 405 from method routing) aren't `GatewayError`s and carry none either.
  - **Not strictly test-first:** the unit tests and the implementation were written together, and the integration tests run only once the implementation compiled. There was no separate RED run.
- **Validation:** `tests/reason_codes.rs`: one test per reason per shape (34 generated), router-level budget refusals in both shapes with `resets_at` for each period, an unknown route, an invalid key in OpenAI's shape, static text, and the replaced upstream error; unit tests for each period's reset. The reason-code table is in `docs/clients.md`. The Acceptance item's reason-code half is met for every error Garmr writes; its cost-header half waits for Task 7.

### Task 11 (2026-11-15): done
- **Built:** `docs/adr/0005-extensions-config.md` (Proposed), listed in `docs/adr/README.md`. Config refuses any `extensions` key with a pointer to milestone 5 and the ADR (`EXTENSIONS_PLANNED`); 2 config tests.
- **Left as is:** `src/config.rs` was already 899 lines, over the 800-line soft ceiling, and is now about 910. Splitting it was outside this task.

### Task 12, first part (2026-11-15): done
- **Built:** `#![forbid(unsafe_code)]` in `lib.rs` and `main.rs`; `rust-version = "1.98"`.
- **The MSRV is 1.98, not 1.97** as the plan first said: stable is now 1.100.0 (2026-11-09), not 1.99.1, so latest minus two is 1.98. The task text above is corrected. `cargo +1.98 check --all-targets` passes.
- No test for `forbid(unsafe_code)`: the compiler enforces it.
- **Done 2026-11-16:** `CHANGELOG.md`, Keep a Changelog, one `## [0.1.0] - Unreleased` section summing up milestones 1 to 4b (Added by area, Deprecated, notes for earlier builds, Security; the three earlier entries condensed into it). The release workflow's extraction was checked against it for `0.1.0` and `0.1.0-rc.2`.

### Tasks 13 and 14 (2026-11-15): written, not yet run on GitHub
- **Built:** `.github/workflows/ci.yml`, `scorecard.yml`, `release.yml` and `.github/dependabot.yml`. CI runs fmt, clippy, test, llvm-cov, deny, the MSRV check (the version read from `Cargo.toml`) and `check-diagrams.sh`; the `first-run` job is commented out until Task 17.
- **Choices made while building:**
  - **Images build natively per architecture** (`ubuntu-24.04` and `ubuntu-24.04-arm`), pushed by digest and joined with `buildx imagetools create`: Docker's documented multi-runner pattern, the same Dockerfile, and no slow LTO build under emulation (amd64 under QEMU took 468 s locally). `setup-qemu-action` is not used. The musl binaries are also built natively on the arm runner, not cross-compiled.
  - **The GitHub release uses the preinstalled `gh release create`**, not a third-party action.
  - **`slsa-github-generator` is called by exact tag `@v2.1.0`**, its SHA in a comment: the generator refuses SHA refs. This is the one exception to SHA pinning, documented in the file and suppressed for zizmor.
  - **`files-provenance` grants `contents: write`.** `upload-assets` is false, but the generic generator's release-upload job declares it, and a reusable workflow fails at start-up if the caller grants less.
  - **The release compiler is pinned by the Dockerfile's `FROM` line** (1.99.1 today), not the floating stable channel, for both the binaries and the image.
  - **Two SPDX SBOMs:** the image's, attested with cosign and attached to the release, and the source tree's, attached, signed and covered by `SHA256SUMS` and the provenance. The image SBOM is made from the manifest list, so syft scans the runner's platform (amd64); both arches come from the same `Cargo.lock`.
  - **CI installs the toolchain with plain `rustup toolchain install stable`** plus `rust-toolchain.toml`'s components, not a third-party toolchain action.
  - **Dependabot also covers docker-compose** (`compose.yaml`'s Postgres), with a note to bump `ci.yml`'s service image in the same PR, and a 7-day cooldown on every ecosystem. Scorecard also has `workflow_dispatch` (experimental per its README).
- **Validation:** actionlint 1.7.12, zizmor 1.32.0 (no findings), PyYAML and check-jsonschema; a local buildx build for linux/amd64 and linux/arm64 succeeded; a static aarch64 musl build succeeded in `rust:1.99.1-slim-trixie` with musl-gcc.
- **Done 2026-11-16:** a PR going green (#22, then #4, #2 and #3; `main` green). Scorecard skips itself while the repo is private, so its results are reviewed after launch. **Done 2026-11-16: the `v0.1.0-rc.1` pre-release** (https://github.com/garmrhound/garmr/releases/tag/v0.1.0-rc.1, tag on `bf0466b`). The first run stopped at the tag check (a `git fetch` with no credentials on a private repository; fixed in #24), after #23 let the SLSA generators run while the repository is private (`private-repository: true`; the maintainer accepted the repository's name in Sigstore's public log). The second run passed every job. Verified: `SHA256SUMS`; `cosign verify-blob` for both binaries, the source SBOM and `SHA256SUMS`; `slsa-verifier verify-artifact` for both binaries; `cosign verify` and `cosign verify-attestation --type spdxjson` for the image; `slsa-verifier verify-image`; the image runs on arm64 and amd64; both static binaries run (after `chmod +x`). Was still to do: the `v0.1.0-rc.1` pre-release with `cosign verify` and `slsa-verifier` (Task 14's Validate).

### Task 15 (2026-11-15): done (`9b62fb8`), GitHub-side check pending
- **Built:** `SECURITY.md`, `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `GOVERNANCE.md`, `MAINTAINERS.md`, `docs/ai-assistance.md`, and `.github/workflows/dco.yml` (job "Sign-off on every commit" in workflow "DCO").
- **Choices made while building:**
  - **The DCO check is a script**, `scripts/check-dco.sh` with its test `scripts/check-dco-test.sh`: testable locally, runnable before a push, and the workflow runs both. It uses GitHub's own `actions/checkout`, pinned by SHA, and no third-party action. In CI the base branch's copy of the script runs.
  - **CONTRIBUTING asks outside contributors** to record deferred findings in the pull request description; only the maintainer edits the plan's Review follow-ups.
  - **`CODE_OF_CONDUCT.md`'s contact slot** holds a marked placeholder plus an interim route through GitHub's "Report a vulnerability": GitHub has no separate private channel for conduct reports.
- [x] **Run 2026-11-16:** "the DCO check fails on an unsigned commit in a test PR": draft PR #21 with one unsigned empty commit failed "Sign-off on every commit"; the PR was closed and its branch deleted. (Before that: The repository is private and nothing was pushed; equivalent local tests pass, including against real unsigned history.)
- **For the maintainer, before going public** (also in the PRD): enable private vulnerability reporting in Settings > Security; fill in the `CODE_OF_CONDUCT.md` contact placeholder (done 2026-11-16: houndgarmr@gmail.com, the interim GitHub route removed so the text is the Covenant's again; `MAINTAINERS.md` says "Independent", decided 2026-11-15).
- **For Task 16:** `SECURITY.md` and `CONTRIBUTING.md` point at the README's "Not there yet". If those caveats move to `docs/limitations.md`, update both links.

### Tasks 17a and 18a (2026-11-15): stub upstream and benchmark
- **Built:** `scripts/stub-upstream.py` (stdlib-only fake Anthropic and OpenAI, fixed usage), `tests/stub_upstream` (5 tests: the real binary, durable and seeded, against the stub; skipped with a message without `python3`), and `scripts/bench/run.sh` with `scripts/bench/load.py`. `docs/benchmarks.md` holds the method and one set of results.
- **Choices made while building:**
  - **One small Python client** (`load.py`) everywhere, not `oha` when installed: `oha` isn't installed here, so that path couldn't be tested, and one client keeps machines comparable. Its cost cancels out, since the direct baseline uses the same client.
  - **Default concurrency 4.** With one key under strict, concurrency mostly measures queueing on the same counter rows, and at 8 threads on the busy machine some reservations exceeded the 250 ms `reserve_timeout`. `BENCH_CONCURRENCY` changes it.
  - **Non-streamed requests from a single key only**; both limits are under "What it does not measure".
  - **The bench needs `psql`** to create and drop its throwaway databases.
- **The numbers were taken under heavy machine load** (other builds and test suites running alongside, load averages about 14 to 38 on 10 cores), and the doc doesn't present them as a clean baseline. Loose meets its 5 ms p99 target. Strict meets 20 ms p99 at 1 thread, not at 4 threads on one key (p99 22 to 42 ms, mostly row-lock queueing). Runs A and B agree on p50 and loose p99, not on strict p99.
- **Done 2026-11-16:** `scripts/first-run.sh` (Task 17, `7f3a63e`) and the ephemeral bench mode (`f3548d7`: one `start_gateway` for both modes, `BENCH_MODES` defaults to both). The measured rerun on an idle machine is in the milestone's last step.

### Tasks 16 to 21, the last pull request (2026-11-16, #29)
- **Done in one pull request**, as the maintainer asked: the CHANGELOG (12), the README rewrite with `docs/limitations.md`, `docs/platforms.md` and the demo (16), `scripts/first-run.sh` and its CI job (17), the ephemeral bench (18), the rest of 19, and the scan and curation (21). Built as four parallel worktrees, then merged by hand; CI ran the full suite once.
- **Task 20, the review:** the Rust review found no CRITICAL or HIGH and confirmed the Task 19 refactor changes no behaviour. Its MEDIUM (the first-run script only warned when its quickstart copy differed from the README's; now it fails) and two LOWs (a relative path argument; a doc comment naming the metrics listener) are fixed. The security review found no CRITICAL, HIGH or MEDIUM: the seven focus points hold against the code (the dev key never reaches stdout, logs, argv or the demo GIF, whose frames show only `$KEY`; memory admission uses Postgres's `plan`, `check_for` and `Check`; single-port separation; `/v1/models` shows only listed names and slugs; no `x-garmr-*` header passes the upstream allowlists; both spellings of one alias are refused; every action pinned). Its LOW (`dco.yml`'s workflow-level permissions were `contents: read`, not `{}`, and its checkout lacked the version comment) is fixed. Two notes for the docs: `/v1/models`'s `owned_by` shows each provider's slug to every key, and `src/control/dev.rs` and `docs/operations.md` could point at the README's note that container runtimes keep stderr with stdout.
- **Task 20, the live checks (Vertex, real API, well under a cent):** `scripts/smoke-test.sh` under `/bin/bash` 3.2 passed (Claude through the compose stack, usage recorded, no keys in the log); `PROVIDER=vertex scripts/live-openai-compatible.sh` passed (ledger, metrics, refusals, error bodies, a revoked key). OpenRouter's key was revoked, so Vertex stood in.
- **Task 18, the measured run:** one run of both modes on a moderately loaded machine, in `docs/benchmarks.md`. Ephemeral adds about 0.05 ms; durable strict Chat missed its 20 ms p99 target by 1.5 ms. Two runs on a quiet machine, and the CI gate, are milestone 5's.
- **Task 21, the scan:** gitleaks over the full history found four hits, all false positives (a test fixture, the smoke test's bad key, a README placeholder). No personal data; every commit uses a noreply address. The old Google Cloud project ID was in the PRD of 41 commits (from the 2026-11-15 Vertex evidence to the 2026-11-16 market research): not a secret, so Decision 8 needed no rewrite, but the maintainer chose to remove it (Progress, "History rewrite"). Curated: `.claude/README.md`, the `.gitignore` entries, "the maintainer" in the plans.
- **Process:** CLAUDE.md gained "Working fast" (tests per task, the full suite per milestone, one pull request, agents only for parallel work, the shared target directory, the worktree pitfalls).

### History rewrite (2026-11-16)
- **Why:** the maintainer chose to remove the old Google Cloud project ID of the 2026-11-15 Vertex probe from history before going public. It is not a secret, so Decision 8 didn't require it.
- **What:** `git filter-repo --replace-text` replaced the ID with `PROJECT_ID` in every past version of the PRD. It was in the PRD of 41 commits (from the 2026-11-15 Vertex evidence to the 2026-11-16 market research) and in no commit message. All 203 commits are kept, and `main`'s tree before the follow-up commit is byte-identical (`e5a288e`). Every commit from the Vertex evidence onward has a new hash; filter-repo updated the hashes quoted in commit messages, and `fa79442` updated the 57 quoted in the plans, the PRD and `docs/benchmarks.md`. No commit, blob or tag holds the ID afterwards.
- **How:** a verified mirror clone and bundle of the old history were made first and are kept off the repository. The rewrite ran in a fresh clone. `main` was force-pushed with a lease on the old head. The `v0.1.0-rc.1` release and tag were deleted and the rewritten tag pushed at `bf0466b` (the same merge as before, under its new hash), which re-ran the release workflow: everything rebuilt and re-signed.
- **Verified again:** `SHA256SUMS`; `cosign verify-blob` on both binaries, `SHA256SUMS` and the source SBOM; `slsa-verifier verify-artifact` on both binaries, built at `bf0466b`; `cosign verify` on the image (`sha256:334be21d…`) and its SPDX SBOM attestation; `slsa-verifier verify-image`, built at `bf0466b`. Both binaries report commit `bf0466bfe833` on arm64 and amd64; the image runs on both and still says `commit unknown` (the follow-up below).
- **Identity:** every commit still uses the GitHub no-reply address. A fresh clone takes the global git identity, so set `user.name` and `user.email` there before committing (the first attempt at `fa79442` did, and was redone before the push).
- **Still reachable, outside our control:** GitHub keeps `refs/pull/21/head` to `refs/pull/29/head` on the old commits, and 36 commits reachable from them hold the ID. A push can't remove them. Before going public, ask GitHub Support to remove them (its sensitive-data process dereferences pull request refs and purges cached views), or recreate the repository. **Ticket raised 2026-11-16** through Support's virtual agent (Repositories, "Clear cached views"): the 13 affected pull requests (#1 to #4, #21 to #29), the first changed commit, no forks, no LFS, and "remove the commit references" chosen over deleting the pull requests, so their conversations stay (no title, description or comment quotes the ID: checked). GitHub's docs warn it may decline non-credential data. **Done when** `gh api repos/garmrhound/garmr/commits/6eb18aa20eb35b8a14b6431cbb1c322905330716` answers 404; if Support declines, recreate the repository from the rewritten history before going public. The interviewee's name, removed earlier the same day, is in none of them. Sigstore's public log keeps the first rc.1 run's entries (the repository and the old commits, not the ID), and GHCR keeps that run's image untagged (the same code, no ID). Hashes quoted outside this repository, such as the marketing handoffs, name the old commits.

### Task 19, two items (2026-11-15)
- **`scripts/smoke-test.sh` under bash 3.2: fixed** (`c77bddd`). The org body is in a variable; only that line was affected, checked under `/bin/bash` 3.2.57. A manual smoke-test run under `/bin/bash` is still to do.
- **The loose `settle_pg` flakes: cause found** (`04a7466`). The two tests (`loose_spend_accumulates_and_then_refuses`, `loose_settlements_queued_together_write_their_reserves_and_counts`) started their policy and budget at Postgres's `clock_timestamp()` but admitted at the host's clock. A database clock about 20 to 60 ms ahead leaves the policy not yet in force (`Strict`), which reproduces the recorded failure exactly. They now start an hour ago by the host's clock (`already_in_force()`). The same latent dependency in `tests/settle_pg/unpriced.rs` (`org_budget` and the block policy, which fail under a lead of 100 ms or more) is fixed too.
  - **How sure:** measured over 10 minutes, the Docker Desktop VM clock wandered 0.7 to 12 ms behind the host and never ahead, so the lead was inferred, not observed. Repeated runs did not reproduce the flake on the old code. The cause is confirmed by elimination plus a simulation.
  - **The RED step was a temporary simulated clock lead** in the fixture's `effective_from`, not a committed regression test: the database clock can't be shifted from a test, and the fix takes it out of these tests, so a committed test would have nothing to check.
  - **Other suites** write `effective_from: None` and admit at the host's clock too (`tests/budget_pg`, `tests/outage_pg`, `tests/overshoot/tenants.rs`, `tests/admin`, `tests/control/snapshot.rs`). Check them if they flake.
- **Task 19 housekeeping done** (`c59ad54`): `LogThrottle` lives in `logging.rs`, `AppState::new` takes `Upstream` by value, and CLAUDE.md's `Outage::stats` wording is corrected.

### Wave 1 merge (2026-11-15)
- All eight branches merged into `m4b/wave-1` with no conflicts. A follow-up commit (`7bcb091`) closed the cross-branch review findings: the DCO job skips Dependabot's pull requests, a release refuses a tag whose commit isn't on `main`, the bench passes the database password in `PGPASSWORD`, and a doc comment split by the merge is restored.
- **On a quiet machine:** fmt, clippy, `cargo test` (1251 passed, 0 failed, 5 ignored, 30 binaries), coverage 96.95% of lines, `cargo deny` and all 28 diagrams passed.
- **A manual end-to-end run** of the binary in ephemeral mode against `scripts/stub-upstream.py` passed: a request served, the budget headers, `/v1/models` in both shapes, a $0 cap refused with `budget_exhausted` and `resets_at` at the next UTC midnight, and the dev key never on stdout or stderr.
- The documentation the eight agents asked for (CLAUDE.md, the README, the PRD, `docs/README.md`, `docs/clients.md`, this plan) was applied after the merge.

### Wave 2 step 1 (2026-11-16)
Five branches built in parallel worktrees: Tasks 3, 4, 5, 7 and 10. Task 9 (the renames) touches the same handlers, config keys and metrics, so it runs alone next. As in Wave 1, each agent returned its CLAUDE.md and plan changes as text; they were applied after the merge.

### Task 3 (2026-11-16): done (`9780862`, `cddb9d8`, `c71764f`)
- **Built:** `src/banner.rs` (`Banner`, `KeySource`), `src/readiness.rs` (`Readiness`, `readyz`) and `src/store_mode.rs` (`StoreMode`, `STORE_MODE_HEADER`, `mark_ephemeral`); `AppState::with_readiness` and `with_store_mode`; `/readyz` in `build_app`; `garmr_store_mode{mode}` through `Gauges.store_mode` and `MetricsState::with_store_mode`. In `main`: readiness marked ready, then the banner, just before serving; draining on the shutdown signal. The Dockerfile sets `GARMR_LISTEN_ADDR=0.0.0.0:8080` in place of `GARMR_CONFIG`; compose now sets `GARMR_CONFIG` for its mount.
- **Choices made while building:**
  - **The banner goes to stderr**, like the dev key notice, in both modes; stdout stays pure JSON, and the "gateway listening" log line stays. It shows the address each listener really bound (port 0 resolved).
  - **Readiness only moves forward** (starting, ready, draining), and `AppState` defaults to ready, so tests and `AppState::new` are unchanged.
  - **A Postgres outage doesn't make a gateway unready.** It serves its last snapshot and follows `on_store_unavailable`; pulling every instance out at once would refuse more than the policy does.
  - **The store header is outermost** and layered only in ephemeral mode, so every gateway response carries it (auth errors, refusals, 404s, the probes); durable sends none. Upstream can't set it: the response allowlist drops it, and the layer replaces it.
  - **`garmr_store_mode`** is one series with value 1, emitted only when `main` set it.
- **Breaking for image users:** a mounted `/etc/garmr/gateway.toml` now needs `-e GARMR_CONFIG=/etc/garmr/gateway.toml`; without it Garmr ignores the mount (ephemeral without `DATABASE_URL`, durable with defaults with one). The README and the Dockerfile say so; it needs a CHANGELOG line (Task 12). The image's `GARMR_LISTEN_ADDR` also overrides a mounted config's `server.listen_addr` (documented).
- **Test-first, partly:** the integration tests were written before the code but not run separately to see them fail (they couldn't compile). The banner's unit tests were written with it.
- **Validation:** `tests/readyz.rs` (503 before ready and while draining, 200 otherwise; the header on every kind of response in ephemeral mode, absent in durable), `tests/metrics.rs` (the store-mode series per mode), the ephemeral binary (ready, header, banner on stderr with no key, nothing on stdout, the metrics port really bound rather than the configured `:0`), the durable stub binary (ready, no header, durable banner); unit tests in `banner.rs`, `readiness.rs`, `store_mode.rs` and the metrics render test.
- **Reviews:** two MEDIUM and two LOW. Fixed: the banner's admin and metrics addresses are the bound ones (`bound_addr`, with a regression test); the banner prints after `mark_ready`, just before serving; `docs/operations.md` and the README now say a probe sees a refused connection rather than `503 starting`, and `503 draining` only on connections already open (with a preStop sleep suggested). The code halves of the two MEDIUMs are deferred (see Review follow-ups).
- [x] **Run 2026-11-16:** `docker run -e ANTHROPIC_API_KEY garmr` with no other flags starts ephemeral; `/readyz` answers `200 ready` with `x-garmr-store: ephemeral`, the banner goes to stderr, the dev key appears once; `garmr version` says `commit unknown` (a maintainer task, recorded).

### Task 4 (2026-11-16): done (`0aa8747`, `0425900`)
- **Built:** `server.single_port` in `config` (`Config::single_port`, `served_at`; `config/single_port_tests.rs`); `src/single_port.rs` (`mount`); `main`'s `own_listener` and `place`; `tests/single_port.rs`. Docs: README config and route tables, "Single-port mode" in `docs/operations.md` and its startup diagram, `docs/architecture.md`, the OpenAPI description and `config/gateway.example.toml`.
- **Choices made while building:**
  - **Each router is mounted whole:** everything under `/admin/` to the admin router, exactly `/metrics` to the metrics router, the rest to the gateway's. Each keeps its own login, limits, error shape and request ID, so no credential opens another's routes. An unknown `/admin/…` path gets the admin API's own 404; without `[admin]` (always so in ephemeral mode) the `/admin` paths stay the gateway's 404. Paths are matched as sent. axum 0.8 refuses `route_service` with a `Router`, so each goes through `into_service`.
  - **Their `listen_addr` is the gateway's** in single-port mode, so the code that reads it needs no change; the metrics rule beyond loopback (a token or `allow_unauthenticated`) therefore applies to the gateway's address, `0.0.0.0:8080` in the image.
  - **Any `[admin]` or `[metrics]` `listen_addr` is refused** with single-port on, even one equal to the gateway's. `[server]` no longer requires `listen_addr`.
  - **Startup warns** when the admin API, or metrics without a token, sit on a gateway beyond loopback; the admin warning says to block `/admin/` at the proxy.
  - **`x-garmr-store` (Task 3) is the gateway router's**, so in single-port ephemeral mode it is on gateway responses only. Moot today: ephemeral mode has no admin API, and `/metrics` is memory-only either way.
- **Validation:** 9 config unit tests (both refusals, the addresses, the token rule, off by default); `tests/single_port.rs`, 13 tests: a gateway key never opens `/admin/v1` or `/metrics`, and no admin or metrics credential opens `/v1/*` or `/garmr/v1/budget`; off by default the gateway serves no `/admin` or `/metrics`; the real binary, ephemeral and durable, with metrics and the admin API on the gateway's port and a separate metrics address refused.
- **Reviews:** one MEDIUM (single-port admin login reachable from the gateway's network, unrate-limited admin-key lookups). Fixed: the warning and a `docs/operations.md` bullet. The lookup limit is deferred to milestone 5b. Rejected: that a flood could starve the gateway's pools; admin lookups use the admin API's own pool (`PgStore::admin_pool`, 4 connections, 2 s acquire, 5 s statements) behind at most 8 concurrent admin requests.
- `src/config.rs` grew by about 45 lines, further over the 800-line soft ceiling.

### Task 5 (2026-11-16): done (`439f73a`)
- **Built:** `src/cli/init.rs` with `src/cli/starter.toml`, `src/cli/check.rs` with `check_tests.rs`, `src/cli/version.rs`; `build.rs` records the commit; `parse_args` gains `serve`, `init [--path P]`, `check [--config P]` and `version` (plus `--version` and `-V`); `main.rs` gains three dispatch arms.
- **Choices made while building:**
  - **`init` writes `garmr.toml` by default** and prints the next steps (`garmr check --config garmr.toml`, `GARMR_CONFIG=garmr.toml garmr`). The default location stays `config/gateway.toml`, to keep `ConfigLocation` out of this wave.
  - **The starter is valid as written** once `ANTHROPIC_API_KEY` and either `DATABASE_URL` or `GARMR_ALLOW_EPHEMERAL=1` are set: one `anthropic` `[[providers]]` entry, OpenAI and Ollama commented out, `[database]`, `[admin]` and `[metrics]` commented out, and none of the keys Task 9 renames.
  - **`init` creates the file exclusively** (`create_new`): an existing file or link is never touched, and a half-written file is removed.
  - **`check` follows `serve`'s steps up to the store** (config, every named secret, providers, `refuse_in_durable_mode` or `EphemeralSource::from_env`, any seed file), with no Postgres or provider call; without `--config` it reads the file `serve` would.
  - **The routing table lists names only**, as `GET /v1/models` does, plus `(any unlisted model)` for a forwarding provider. Provider rows show the header the key goes in, never its variable or base URL. The warnings are `serve`'s, restated briefly rather than shared, to keep `main.rs` out of this task.
  - **The commit** is `GARMR_GIT_COMMIT` at build time, else `git rev-parse HEAD` (hex, 12 characters), else `unknown`.
- **Test-first:** only `parse_args` was seen failing first; the init, check and version tests and `tests/init_check.rs` were written with the code.
- **Validation:** `parse_args` tests per command and error; `init` refuses to overwrite (unit, symlink, and through the binary with exit 1) and its output passes `check` through the binary; the commented entries parse once uncommented; `check`'s two-provider routing table and forwarding row, no secret value or base URL in output or errors, exit 1 on an invalid config or a missing key, the ephemeral dev and seed paths, durable refusing the ephemeral variables; `version`'s crate version, commit, MSRV and both catalog versions.
- **Reviews:** four LOW, none fixed (see Review follow-ups).

### Task 7 (2026-11-16): done (`a4f7ee3`)
- **Headers.** `x-garmr-cost-usd` (decimal dollars, six places, never negative) and `x-garmr-cost-basis` (`settled`, `estimate`, `unpriced`) are on every response from `/v1/messages` and `/v1/chat/completions` past authentication, set after the upstream allowlist, replacing anything upstream sent. Auth 401s, unknown routes, `/v1/models` and `/garmr/v1/budget` carry none.
- **Non-streamed 2xx JSON.** `MeteredBody::read_whole` reads the body whole (up to `MAX_METERED_JSON_BYTES`) before the headers leave; the meter parses that one buffer and the record is written. The header is `budget_spend` of that record, the function the ledger and memory sinks apply, so it equals the settle entry (Postgres test). The body is then sent once, whole, with content-length, and the meter keeps no copy of its own.
- **Everything else:** streams, bodies past the cap and failed reads carry the admission estimate (`estimate`); errors Garmr writes carry what their record settles at (refusals and bad bodies `0`, a request delivered with no answer its fallback settlement, the estimate); upstream error statuses `0`; forwarded unpriced models `0` with `unpriced`.
- **Choices made while building:** a final figure has basis `settled` (the plan named only `estimate`), so a refusal is `0.000000` `settled`. **Behaviour change:** a JSON answer the client drops unread is now recorded `complete`, not `client_gone`, because it was read whole first; a client that leaves while Garmr is still reading is `client_gone` as before.
- **Validation:** `tests/cost_header.rs` (9: settled, sent whole once with content-length, stream estimate with first bytes, over the cap, refusal, bad request, upstream error, delivered with no answer, upstream-sent header dropped); two unpriced tests in `tests/chat_unlisted.rs`; `tests/settle_pg` (the header equals the ledger's `amount_micros`); unit tests in `budget::headers` and `metering`.
- **Docs:** `docs/clients.md#what-a-request-cost`, `docs/usage-accounting.md#cost-in-headers`, request-flow diagrams 1, 2 and 5, the architecture row and the README.
- **Acceptance:** the cost-header half of the Acceptance item is met for the two proxy routes; with Task 8, both halves are met.
- **Reviews:** three LOW, none fixed (see Review follow-ups). Left for the bench (Task 18): the latency the buffering adds to non-streamed answers.

### Task 10 (2026-11-16): done (`c8021b6`)
- **Built:** `admin/lookup.rs` (`EntityRef` and the resolvers): every admin path takes an id or a name (an org, team or developer slug, a key's label, an admin key's name). `AdminError::Ambiguous`, answered 409 `ambiguous`. `admin_api/money.rs`: `BudgetView` and `PriceOverrideView` add `*_usd` beside each `*_micros`; `PeriodSpend.spent_usd` likewise; the catalog shows `rates_usd_per_mtok` (and `long_context_usd_per_mtok` on chat tiers). The OpenAPI spec has one path parameter per resource, `{id}` kept in the templates so the route-table test is unchanged.
- **Choices made while building:**
  - **Only the hyphenated form is an id** (36 characters, any case); 32 hex digits is a valid slug, so `Uuid::parse_str` alone wasn't used.
  - **Key labels and admin key names can't look like a UUID**, refused at creation in the admin service (`keys_label_not_uuid`, `admin_keys_name_not_uuid`), which covers the seed through `import_key`. No migration.
  - **"Where unique" means at lookup:** a name several rows share is 409 `ambiguous` ("use its id"), not a guess.
  - **Memberships stay id-only**, and ids in request bodies are unchanged (Task 9's rename touches those).
  - **An id isn't looked up,** so a UUID path behaves as before, and `org_policy` by id still needs no database.
  - **The usd fields are in API views, not model rows**, so audit documents keep micros only. The format is `Micros`' `Display`, which parses back exactly.
- **Validation:** `tests/admin_api/slugs.rs` (9, seen failing first: each resource by name and UUID, writes under an org slug, 404 for an unknown or invalid name, 409 for a shared team slug while the id works, UUID-shaped names refused, a 32-hex slug stays a slug, `limit_usd` exactly micros ÷ 10⁶ and null for tokens-only, override, spend and catalog usd); an `import_key` test in `tests/admin/keys.rs`; a chat-catalog usd assertion in `tests/admin_api/providers.rs`; unit tests in `lookup.rs` and `money.rs`.
- **Reviews:** three LOW, none fixed (see Review follow-ups).

### Wave 2 step 1 merge (2026-11-16)
- Merged into `main` as `533b178..6915a77` (Tasks 10, 7, 5, 4, then 3). One conflict, in `main.rs`, resolved: Task 3's readiness and banner now combine with Task 4's `place()`, and in single-port mode the banner shows the admin API and metrics at the gateway's bound address (`served_addr`).
- **Found in the full run:** a TempFile label race between `config/providers_tests` and `config/mode_tests` (both used `openai-key` in one process, so one could delete the other's file); fixed in `c5fb370`. It was the "flaky" `a_providers_key_can_come_from_the_file_its_variable_names` Task 7 saw.
- **After the merge:** full `cargo test` 1368 passed, 0 failed; `cargo llvm-cov` 96.82% of lines (regions 95.29%, functions 96.65%); `cargo deny` ok; all 28 diagrams render.

### Task 9 (2026-11-16): done, merged into `main` (`6a64eba`, `d9c03da`, `58374af`, `fbdc55b`, `f472e9e`, `c02db62`, `4b98be8`, `55590f2`)
The maintainer accepted all nine decisions on 2026-11-16 ("accept all nine"). Built in four stages, each left fmt, clippy and its tests green, then a review pass.
- **Decisions as accepted:**
  1. "Both forms in one document" is refused per rename, across the whole document (config, seed, one admin request body); different renames are independent, so a half-migrated file loads.
  2. The audit log keeps schema vocabulary in storage; `GET /admin/v1/audit` translates on read (`views::public_audit_entry`).
  3. Constraint names in admin 409/422 text stay (`developers_slug_unique`, `developers_email_format`, `developers_org_fk`, `memberships_developer_fk`); `docs/deprecations.md` lists them as the one known exception.
  4. `team_default_member` (alias `team_default_developer`); `membership`, `membership_id`, `[[memberships]]` and `/memberships/{id}` stay; the PRD glossary now defines member and membership.
  5. Deprecated spellings are filtered out of TOML "expected one of ..." tails in `toml_error::redact`.
  6. "Developer" is renamed where it names Garmr's entity; it stays where it means people.
  7. ADR 0006's four names are in `docs/glossary.md`, each marked reserved, not configurable before milestone 8. ADR 0006 is not edited.
  8. The metrics refusal reasons clients also see take their reason codes' names (`exhausted` to `budget_exhausted`, `unpriceable` to `cost_not_estimable`, `no_price_book` to `provider_not_priced`), pinned to `ReasonCode::as_str` by a unit test; the six operator-only reasons keep theirs.
  9. Admin alias routes answer with `Deprecation: @1794787200` (RFC 9745) and a `Link` to the successor path, on any status the handler returns, never on the token layer's 401 and never on canonical routes. No `Sunset` (1.0 has no date).
- **Built:**
  - Stage 1a: `src/alias.rs` (`Rename`, one constant per renamed name, `DEPRECATED_SPELLINGS`, `Deprecation`, `Spellings`), the config's `[metrics] per_member` and the `[upstream]` deprecation (`Config::deprecations`), `UnpricedModelInput` and `admin::scope`.
  - Stage 1b: the seed's `[[members]]`, `member`, the scopes and the policy names, each with its alias and one notice per load; `Seed::deprecations()`; `garmr check` lists the notices under warnings.
  - Stage 2: `/orgs/{id}/members` and `/members/{id}` with the old paths as alias routes (`admin_api/deprecated.rs`); response views (`admin_api/views.rs`); request-body aliases through one `Spellings` per request; OpenAPI and `docs/admin-api.md`.
  - Stage 3: `member` in the budget header values, `/garmr/v1/budget`, error text, the usage log field and the metrics label; help text, crate docs and the three scripts.
  - Stage 4: `docs/deprecations.md`, `docs/glossary.md`, the doc edits and CLAUDE.md, and `tests/vocabulary.rs`, which fails the README, every `docs/*.md` page and the shipped configs on an old spelling.
- **Found on the way:** in single-port mode the admin router sits under the mount's `/admin/{*rest}` route, so a request carried that capture beside its own `{id}` and the bare `Path` extractor failed every admin route that takes an id with a 500 (`Id` now reads the parameter named `id`; regression test in `tests/single_port.rs`).
- **Validation:** `tests/aliases/` (config, seed, admin API, gateway: each old name alone, each pair refused, one notice per load or call, output scans that skip only deprecation notices, the real binary's start-up log, `garmr help`), `tests/vocabulary.rs`, unit tests for `alias`, `toml_error`, `policy`, `scope`, `views` and `deprecated`. After the review fixes: full `cargo test` 1580 passed, 0 failed, 5 ignored (36 binaries); fmt and clippy clean; `git diff main -- migrations tests/schema` is empty.
- **Review (rust, security and completeness reviewers, each finding checked by a skeptic):** no CRITICAL or HIGH finding survived (the one HIGH, the missing `garmr help` and start-up warning tests, was downgraded to LOW). The fix pass added the missing tests for `garmr help` and the start-up "no anthropic provider" warning (checked red by reverting each string), moved `warn_deprecated` into `alias.rs` (`src/main.rs` 803 to 792 lines) and split `cli::check::store_and_keys` into `durable_store` and `ephemeral_store` behind a `StoreSummary`.
- **LOW review findings, fixed after the review (`fix: address Task 9 low review findings`):**
  1. An old admin body key sent as JSON `null` (`developer_id`, `on_unknown_model`) counts as written: with the new key it is the both-spellings 400, alone it is noticed and then handled as a missing value (`NewMembership`, `NewPolicyBody`; no other body reads an old key, the budget scope is a value).
  2. The alias `Link` header is sent only when every byte of the request's path is an RFC 3986 path character (`deprecated::is_rfc3986_path`); otherwise the response keeps `Deprecation` and goes without `Link` (a raw `"`, `\`, `|`, non-ASCII or a bad `%` reached the header before).
  3. `docs/deprecations.md` (and the `deprecated.rs` module doc, CLAUDE.md) no longer say an unauthenticated alias call "logs nothing": it logs no deprecation warning, and the login's own rate-limited rejection line is unchanged. The Task 9 entry above never made the claim.
  4. Comments that still presented `on_unknown_model` (and `[upstream]`) as the setting now say `on_unpriced_model` (and the deprecated `[upstream]`).
  5. Parity tests for `MembershipView`, `BudgetView` and `PolicyView` (a column added to a row can't go missing from the API).
  6. `alias::Rename` gained `old_toml`, so a test checks `DEPRECATED_SPELLINGS` against the renames both ways; the unreachable `both` texts (`UPSTREAM_TABLE`, the two paths) say why they exist.
- **Live checks and the full gate (orchestrator, 2026-11-16, after both fix passes):**
  - `PROVIDER=vertex scripts/live-openai-compatible.sh`: PASS in 49 s (gpt-oss through Garmr; the admin flow on `/orgs/{id}/members`, `member_id` and scope `member`; `/garmr/v1/budget` `scope == "member"`, admin spend, ledger, metrics, refusals, a revoked key; no keys or tokens in the log).
  - `scripts/smoke-test.sh` (Vertex default, Gemini 2.5 Flash through the compose stack): PASS, `member/daily` in the budget header, 104 micro-USD spent.
  - `cargo llvm-cov`: 97.21% of lines (96.82% before Task 9), no failures; `cargo deny check` ok; DCO ok; MSRV check (`cargo +1.98 check --all-targets --locked`): ok (1.98).
  - Process note: a stage agent chasing a flaky log-capture test started CPU-burning load loops and its shell timed out before killing them (40 leaked loops, load average 127). They were killed, and later agent briefs forbid load generators. The flake was a real capture race, fixed by one process-wide capture in `tests/aliases/main.rs`.

### Hardening branch (2026-11-16): done, merged into `main` (`3e03e3b`, `1d6af59`, `7cd0153`, `fb7cf58`, `84605e0`, `142c058`)
From the senior dependency review (`.claude/plans/ai-gateway-m4b-hardening.plan.md`). Five test-first stages, then rust, security and completeness reviews with each CRITICAL or HIGH finding checked by a skeptic, then one fix pass.
- **H1:** an oversized line inside an SSE event the parser ignores no longer reports `Frame::Skipped`, so a Claude stream with a large `content_block_start` (a web-fetch result) settles at its real usage, not the estimate (an integration test through `/v1/messages`). An oversized line before the `event:` line names its event is still reported, by design.
- **H3/H4:** tokio's `sync` feature is named in `Cargo.toml` (lock unchanged); `deny.toml` bans `openssl`, `openssl-sys`, `native-tls` and `ring` (a test config showed the ban bites); the release workflow's stale `ring` comment fixed.
- **H5 (breaking):** a remote `DATABASE_URL` without `sslmode=verify-full` is refused at load and by `garmr check`, with static text; `[database] allow_insecure_tls = true` opts out (config only, no environment variable: the maintainer's rule that environment-only configuration is for ephemeral mode). An unreadable `DATABASE_URL` is refused too. `verify-ca` does not count: sqlx 0.9 seeds the trust store with the public web roots and checks no hostname under it, so an on-path attacker with any public certificate passes (the security review's finding, confirmed by a skeptic against the vendored source; the maintainer chose to keep the stricter rule: "Let's keep it"). sqlx's own log line that could echo a URL parameter's value is pinned off. About 25 edge cases (host spellings, `host=`/`hostaddr=`, IPv4-mapped loopback, host lists, `PGSSLMODE`) are tested. The compose config and the smoke test's Vertex config opt out.
- **H7 (breaking):** `GET /admin/v1/audit` names who made a change `changed_by` (storage keeps `admin_audit.actor`); the Rust type is `AdminCaller`, leaving "actor" to milestone 6a's actor type.
- **H2:** the README's "Not there yet", SECURITY.md and `docs/operations.md` say there is no header-read timeout, no total body deadline and no connection cap yet, and that the listeners accept cleartext HTTP/2: run behind a proxy that enforces them.
- **Validation:** full suite 1653 passed, 0 failed; `cargo llvm-cov` 97.20% of lines; `cargo deny` (with the bans), the MSRV check and DCO pass; `scripts/smoke-test.sh` (Vertex) passed on the rebased branch, with the compose opt-out logging its one warning.
- **History:** the branch was rebased onto `main` after the 2026-11-16 history rewrite (it had been cut before it), then merged.
- **Deferred (from the fix pass):** `src/config.rs` is 914 lines (the existing split follow-up); one unit-test row depends on `PGSSLMODE` being unset (documented); `DATABASE_URL` is still parsed twice at startup; unknown URL parameters are not refused (the log pin covers the leak); an sqlx upgrade should re-read its TLS and URL parsing, which only these tests pin.

### Task 15b (2026-11-16): done, merged into `main` (`e34d8f9`, `5442141`, `aa985b3`, `ed4e997`, merge `4272cd7`)
- **Built:** GitHub issue forms (`.github/ISSUE_TEMPLATE/`: bug report, feature request, new provider, question; blank issues off; security reports to `security/advisories/new`), `docs/first-contribution.md` (setup with fork and push, a plain map of the code, how work is done here, and a worked example of adding an OpenAI-compatible provider with a built-in catalog and its live check), a "new here?" pointer in CONTRIBUTING.md (plus: a new provider is the one case where a contributor runs a live check), and an index row in `docs/README.md`.
- **Good-first issues:** 18 drafted, reviewed, revised on Opus against `main` after the hardening merge, checked again: 16 kept. Created on GitHub as #5 to #20 with the maintainer's approval (labels `provider`, `cli`, `tests`, `metrics`, `build` created; providers also `help wanted`). The record is `.claude/plans/ai-gateway-m4b-good-first-issues.md`, with the maintainer pre-check for the provider facts (DeepSeek's base URL and models, Groq's pricing link), three maintainer tasks moved out of the list, and the providers left out with reasons.
- **Process note:** the drafting agent (`ecc:planner`) had read-only tools and returned the file as text; it was recovered from the run's record. Give a writing task to an agent with write tools.
- **Open for Task 21:** private vulnerability reporting can't be enabled while the repo is private (the API answers 404): turn it on at publication, since SECURITY.md and the issue forms send reporters there.

### CI green (2026-11-16): done, merged into `main` (PR #22: `b726af0`, `3ed2d00`, `4193f29`, `69710eb`, merge `1f5343c`)
- **Why:** `ci.yml` had never passed (23 runs). Clippy and Scorecard were fixed in `b726af0`. The `test` and `coverage` jobs failed in `tests/overshoot` on GitHub's private-repo runners (2 vCPUs, 7 GB): each `#[sqlx::test]` runs the whole gateway on one current-thread runtime of a debug build, libtest ran two such scenarios at once, and Postgres shared the same 2 CPUs, so production timeouts fired (2 s connection wait, 250 ms reservation, the writer's 2 s acquire, the 1 s probe).
- **Tests:** the overshoot scenarios run one at a time (`harness::one_at_a_time`, a tokio mutex every test takes first). The sender retries a `503` with `x-should-retry: true` as SDKs do (`Client::LikeAnSdk`, 5 tries, after `retry-after`); the checks are on final answers, every busy answer must be retryable, and the capacity sweep still takes first answers (`Client::Once`). `harness::assert_settled` replaces the reserve-equals-settle count: every admitted request settles exactly once, and a hold with no settle must belong to an attempt answered `503` (its request ID from `error.garmr.request_id`). The fleet reads `garmr_store_down_total` and `garmr_settlements_lost_total` from the gateway's metrics: no settlement may be lost; with no outage nothing may be flagged; with one, only `during_outage` may be. `FLUSH_WITHIN` is 300 s (it returns once written; at 30 s the replay of a false outage's buffer was cut short on CI). The burst test asserts every request admitted once retried, not 95% on the first try. No `#[ignore]`.
- **Product fix (RED first, `tests/outage_pg/commit.rs`, with a relay that holds back only Postgres's answer to `COMMIT`):** a reservation's commit now gets at least 2 s for its answer (`COMMIT_WAIT`, or `reserve_timeout_ms` if longer) instead of 250 ms: a commit answered late is admitted rather than left as a hold with no settle while the client, told to retry, holds again. A commit still unanswered keeps its hold in the in-memory counters (before, memory dropped it while Postgres kept it: an undercount whenever memory judged later). The README's "Not there yet" names the remaining gap.
- **Also:** `TempFile` (config tests) numbers each file, so two tests picking one name can't delete each other's file (the first CI run's one-off failure, already fixed by `c5fb370`).
- **Validation:** in a `rust:1.100-slim-trixie` container and the CI Postgres image, both pinned to 2 CPUs (test container `--cpus 0.5`, Postgres `--cpus 0.5`): the unchanged code failed (loose fleet, 9,996 entries flagged after a false outage); the changed `overshoot` passed 6 of 6 (3 on the final code), and 3 of 3 at `--cpus 0.35` (1 on the final code; 13 to 70 busy answers retried; strict fleets went through a declared outage with their accounting intact); `outage_pg` passed 3 of 3. Locally: the full suite (1,656 passed), clippy, fmt, the MSRV check, `cargo llvm-cov` 96.79% of lines, no change under `migrations/` or `tests/schema/`.
- **Review fixes (2026-11-16):** two reviews of `main..ci/green` found no CRITICAL or HIGH issue; the MEDIUM and LOW findings are fixed, tests first.
  - **A commit with no answer is looked up, not guessed** (`gate.rs`). The reserve statement returns its transaction's ID (`RETURNING pg_current_xact_id()::text`). When the `COMMIT` gets no answer (past `COMMIT_WAIT`, or a connection error), the stuck connection is closed and `pg_xact_status` is asked on another pooled connection, again while the transaction is in progress, all within 1 s (`RESOLVE_WAIT`). Committed: admitted, so no hold is stranded and the retry doesn't hold twice. Rolled back: memory undone, and the failure stands. Unknown: memory keeps the hold, and a lost connection becomes `Failure::DownHolding`. Under `allow` that is admitted from memory once (`Outage::admit_counted` judges it without its own hold); under `block` it is refused while memory keeps it. A database error answering the `COMMIT` means it rolled back. The stale "replayed from the outage buffer" comment on the timeout arm is gone.
  - **A settlement is no longer lost while the store is up** (`writer.rs`, pre-existing). Writes that kept timing out while probes passed used to be logged as lost. Now they go to the buffer unflagged (`Outage::retry_later`) and are replayed.
  - **Tests.** In `tests/outage_pg/commit.rs`, the relay can hold back a `COMMIT`'s answer, lose it, or never deliver the `COMMIT` (`AtCommit`), then stall every answer (`then_stall`). Three new tests failed before the fix. Three guards pass either way. Mutants (the resolver always unknown or always committed, `admit` for `admit_counted`) each fail at least one test. `a_settlement_that_keeps_timing_out_while_the_store_answers_is_written_later` failed before the fix, as the settlement was lost. The overshoot burst asserts at most 10% busy the first time (`Run::busy_first_time`) and no store-down. The unloaded runs use `Client::Once` and assert no store-down. The fleet asserts at most one store-down (`MAX_STORE_DOWNS`).
  - **Validation** (the same container setup as above: cpuset 0,1 and `--cpus 0.5` for the tests and for the CI Postgres image). `overshoot` passed 3 of 3: the loose fleet was marked down once per run, the strict fleet never with 8 to 17 busy answers retried, and the burst had 0 busy the first time. `outage_pg` passed 22 of 22.
- **Second review round (2026-11-16):** a Rust review and a security review of the review fixes found no CRITICAL issue. Two HIGH findings (the same missing test) were rated MEDIUM on verification: a gap in the tests, not a defect. Fixed, tests first:
  - **The commit lookup has a pool of its own** (`PgStore::lookup_pool`, 2 connections, connected lazily). On the gateway's pool it queued behind every admission waiting there (sqlx serves in turn), so under the load that slows commits it timed out as unknown. RED: `a_commit_is_asked_about_without_queueing_behind_admissions_waiting_for_the_pool`.
  - **Postgres ends a reservation left idle in its transaction.** The reservation's `BEGIN` sets `idle_in_transaction_session_timeout` (`idle_limit`: the commit wait, the 1 s lookup, then 1 s; 4 s by default). Before, a `COMMIT` lost on a connection that never closes held the org's counter locks until TCP keepalive noticed. RED: `a_reservation_whose_commit_never_arrives_lets_go_of_its_counters` (relay `AtCommit::BlackHoled`).
  - **Tests for untested branches.** Each passes on the code and fails against a mutant. The replay of a hold whose commit outcome was unknown, when it had committed (adds nothing; mutant: commit on conflict) and when it hadn't (writes it once; mutant: never write), both comparing Postgres with memory after the settle. A lookup that finds the transaction in progress and asks again until it commits (`AtCommit::SentLate`; mutant: in progress is unknown). A commit timeout that resolves rolled back and is undone in memory (`AtCommit::Swallowed`; mutant: no undo). Unit tests for the token half of `admit_counted` and `SpentBy::without`, and for `rolled_back`'s SQLSTATE classification.
  - **Docs:** the lookup pool in the connection counts, the idle limit, and the `Up → Recovering` edge with its multi-instance caveat (`docs/operations.md`, README).

### Pending-items sweep (2026-11-16)
- **Merged:** PR #22 (CI green, above); #4 (the logo, `assets/brand/`); Dependabot #2 (distroless) and #3 (the rust build image); #1's `toml` 1.2.1 and `uuid` 1.29.2 applied by hand in `210bc14` (Dependabot ignored rebase and recreate), #1 closed. The failed-calls doc fixes and the Cloud SQL benchmark (`373bed2`).
- **Manual checks run:** the Task 3 Docker check, the Task 15 DCO check (PR #21), the smoke test under macOS `/bin/bash` 3.2.57, and the Vertex smoke test on `main` after the base-image bumps (passes).
- **Cloud SQL (Postgres 16.15, Sydney, through the Auth Proxy with IAM login), on PR #22's code:**
  - **No Postgres 16 incompatibility:** 294 tests passed across schema, admin, admin_api, settle_pg, budget_pg, control, store, outage_pg and stub_upstream; the `pg_xact_status` lookup, the settlement retry, LISTEN/NOTIFY and H5's loopback proxy URL (no TLS opt-out) all work. The IAM user has `CREATEDB` (via `cloudsqlsuperuser`); `max_connections` is 400.
  - **8 failures, all environmental:** `store::connect_reports_a_wrong_password_without_echoing_it` can't fail through the proxy (it logs in with IAM and ignores the password); `budget_pg::fifty_concurrent_reservations_across_two_teams_do_not_deadlock` and six `outage_pg` tests have timeouts sized for a local database (a 5-connection test pool, the relay's 300 ms acquire) and time out over a 15 ms round trip and a 250 ms connection setup; alone, the outage ones pass.
  - **The benchmark (`docs/benchmarks.md`):** at a 15 ms round trip, one thread: loose adds 37 ms p50 / 132 ms p99 (2 round trips per request), strict 123 ms / 223 ms (6 round trips). The PRD's targets (5 ms, 20 ms) assume Postgres in the same zone, about 1 ms away. Garmr's own work is small; the cost is round trips times distance.
- **Groq probe (issue #19):** findings in the issue and in `.claude/plans/ai-gateway-m4b-good-first-issues.md`; Groq works today as a config-priced provider.
- **The maintainer's side:** the Code of Conduct contact is filled in (`a1e7ff0`); the interview URL is in the PRD; the OpenRouter and both OpenAI keys are revoked; the `garmrhound` account's primary email moved to the project address (the old one to be removed later); the avatar uploaded. Waiting for launch: the social preview and private vulnerability reporting (Task 21).

## Review follow-ups

- **sqlx stays at 0.9.0 until the TLS rule reads `hostaddr` itself** (the Reviewer, 2026-11-29, on Dependabot's #4; HIGH, security). From 0.9.1, sqlx connects to `hostaddr` when it is set, but `PgConnectOptions::get_host()` still returns the host name, and `src/config/database_tls.rs` judges only `get_host()`. So `postgres://…@localhost/garmr?hostaddr=10.0.0.5`, or `PGHOSTADDR` with a localhost URL, would be judged local and would connect to a remote server without verified TLS, with no refusal and no warning. At 0.9.1 three unit tests fail: `config::database_tls::tests::the_host_is_the_one_connecting_would_use`, `config::database_tests::a_remote_server_without_verified_tls_is_refused_with_static_text` and `config::database_tests::the_opt_out_lets_a_remote_server_without_verified_tls_start`. `.github/dependabot.yml` ignores sqlx `>=0.9.1` until then. This must be done before Garmr takes any sqlx from 0.9.1 on, in the pull request that carries the bump. Judge the address connecting uses: `hostaddr` from the URL, or `PGHOSTADDR` when set, and local only if it is loopback. 0.9.1 has no public getter, so read it from `to_url_lossy()` or parse it. Test the parameter, the variable and the reverse case (`db.internal` with `hostaddr=127.0.0.1`), correct the module comment and `docs/operations.md` line 243, get a security review, and then remove the ignore.
- **`scripts/first-run.sh` doesn't run the README's exact `docker run`** (the Task 20 Rust review, LOW): it mounts a config to reach the stub, so the file-less path (no config, the default provider, the image's listen address) isn't exercised. Cheap fix: first start the README's `docker run` verbatim, wait for `/readyz`, read the dev key and check `GET /v1/models` (no provider call) answers 200 with `x-garmr-store: ephemeral`.
- **Make the tests fast: the first task after 4b** (the maintainer, 2026-11-16: a full run is about 6 minutes in CI and longer locally). **Step A, done 2026-11-16 (`ci/nextest`):** `cargo-nextest` (`cargo nextest run` locally, `cargo llvm-cov nextest` in CI), the separate `test` job dropped (coverage runs every test), and docs-only pull requests skipping the Rust jobs (`changes` job; the `ci` summary counts a skipped job as passed). The crate has no doctests (`cargo test --doc` runs 0), so nextest loses nothing. `.config/nextest.toml` runs the `overshoot` scenarios alone (`threads-required = "num-cpus"`): `harness::one_at_a_time` is an in-process mutex, which nextest's process per test defeats, and run beside the rest of the suite one fleet test took 23 s instead of 10 s. A local full run, 1,712 tests, all binaries built: `cargo test` 80 s, `cargo nextest run` 66 s (50 s with the overshoot scenarios allowed to overlap everything, which is not safe on a 2-CPU runner). In CI (the 2-vCPU runner, pull request #32): the `coverage` job took 6 min 29 s, an instrumented build of 2 min 35 s plus the 1,712 tests in 3 min 12 s (the `overshoot` scenarios alone about 52 s of that), 96.96% of lines; the earlier runs' `test` and `coverage` jobs took 5 min 26 s and 5 min 38 s (7 min 48 s and 7 min 45 s on the other). A second run of the same code on a slower runner took 9 min 30 s (build 4 min 9 s, tests 4 min 36 s, the `overshoot` scenarios alone 89 s of it): the runners vary by about 50%, more than this change moves. So the wall time of a code pull request is unchanged, about 7 to 10 minutes, because `coverage` was already the long pole; what went is the `test` job's runner minutes. Letting the `overshoot` scenarios overlap the rest would take 50 to 90 s off the test phase, and is not safe on 2 vCPUs. A docs-only pull request took 1 min 12 s (the diagrams job; the Rust jobs skipped, `ci` green), against about 6 minutes. nextest alone doesn't shorten CI on 2 vCPUs: the gains left are in step B (the waits, the per-test database) and in splitting coverage's build and test across runners. **Also for step B:** nine tests start the real binary after `.env_clear()` (`tests/init_check.rs`, `ephemeral.rs`, `single_port.rs`, `stub_upstream/harness.rs`, `aliases/config.rs`, `aliases/seed.rs`), which drops `LLVM_PROFILE_FILE`: under coverage the instrumented child writes `default_*.profraw` into the repository root (ignored by git) and its coverage is never counted. Pass `LLVM_PROFILE_FILE` back through when it is set.

**Step B, done 2026-11-16 (`perf/tests-step-b`, which merges `perf/tests-waits` and `perf/tests-profraw-ci`; `perf/tests-template-db` measured and stopped).** No test removed, skipped or ignored: 1,716 ran before and 1,722 after (`cargo nextest list`), each old test under its old name (the binary's name is now its module), and the same 5 capacity sweeps ignored. The six new ones: three unit tests pinning production's timing, one for the 1 ms floor on test timings, and two that fail on a test file nothing compiles (`tests/it/layout.rs`). Production timing and defaults unchanged.

  - **The waits** (`perf/tests-waits`). The gate's commit waits (2 s, the 1 s lookup, the 1 s idle margin) and the writer's waits (2 s write timeout, a probe every 1 s) are two structs in `src/store/timing.rs`, `GateTiming` and `WriterTiming`, whose defaults are today's values, pinned by unit tests. `PgBudgetGate::new`, `ledger` and `Refresher::spawn` keep production timing; `PgBudgetGate::with_timing`, `ledger_with_timing` and `Refresher::spawn_with_timing` take shorter ones, used only by tests: the outage tests use half the commit wait and idle margin with production's 1 s lookup, a 100 ms probe and a 500 ms write timeout (`commit.rs` derives its fault delays from them and checks their order at compile time), the control tests retry after 100 ms with a 4 s missed-notice timer instead of 6 s, the metering tests a 400 ms read timeout (`common::gateway_with_timeouts`), and the unreachable-server connect gives up after 250 ms. The probe's own 1 s limit is deliberately not settable (shorter, a slow probe under load would mark the store down and break the "not an outage" checks), so the busy-counter test keeps its 1.5 s sleep. The writer's `BEGIN` is built from a `Duration` (`2000` ms, the same setting), and a replayed hold now uses that one-round-trip `BEGIN` instead of `BEGIN` plus `set_config` (`set_timeouts` removed). Measured with `cargo nextest run --test outage_pg --test control --test metering --test store` on the shared 10-core Mac (load 7 to 23): 17.1, 14.1 and 20.1 s before, with 1 to 10 of the 55 tests failing in every run (the relay pool's 300 ms acquire under load: "Database tests tuned for a local Postgres", below; not fixed), and 6.3 to 7.4 s in six runs after, 55 of 55 each time; summed test time 105 to 164 s before, 59 to 68 s after. Single tests: the store's unreachable-server connect 5.0 s to 0.27 s, the stream that outlasts the read timeout 2.0 s to 0.43 s, the stalled stream 1.0 s to 0.22 s, the missed notice 7.3 s to 3.7 s, the settlement that keeps timing out 7.7 s to 3.1 s. Mutations (each reverted) showed the tests still catch a commit wait equal to the reservation timeout, the lookup on the main pool, a stuck settlement dropped, a total deadline instead of a read timeout and a missing reload retry; the commit-answered-after-the-wait test alone missed its mutation (the lookup rescues it), so a new unit test catches it.
  - **One integration test binary.** The 35 integration test targets (24 files and 11 directories, with `tests/common`) are modules of one, `tests/it` (`tests/it/main.rs`); a test's name keeps its path under the module (`settle_pg::…` where the binary was `settle_pg`), and `cargo test --test it settle_pg::` replaces `--test settle_pg`. Code that each binary compiled for itself through `#[path]` is shared (`control::fixtures`, `admin_api::fixtures`, `common::relay`, `common::coverage`), and the per-binary `#[allow(dead_code)]` went: every helper is used. The `overshoot` scenarios stay a binary of their own, `tests/overshoot`: each must run alone, which a separate binary gives `cargo test` (binaries run one after another), and in one binary their pools, children of sqlx's per-process master pool of 20 connections, would share it with every other database test; CI's `overshoot` job still builds only that binary, and `binary(overshoot)` stays the filter. Under `cargo test` the integration tests are now one process: the "no such route" log line is throttled to one a second process-wide, so `not_found`'s test sends its logged request again in a later second, at most 5 times, until its line is captured; `aliases` stays the only global tracing subscriber; nothing sets an environment variable. Measured with all dependencies built, `touch src/lib.rs && time cargo nextest run --no-run`, six runs each, before and after interleaved in one worktree (load 15 to 23): 9.4 to 10.0 s before (28 s user, 35 to 39 s system: 35 test crates compiled and linked), 4.1 to 4.2 s after (7.6 s user, 5.2 to 5.7 s system). The crate's whole test build from scratch, dependencies built (`cargo clean -p garmr` first), two runs each: 27.0 and 27.4 s before (159 s user, 22 s system), 25.0 and 25.4 s after (73 s user, 4.9 s system); on 10 cores the library is the critical path, and the CPU time, which a 2-vCPU runner pays, falls by 57%. The cost: touching one test file rebuilds the whole integration crate, 1.1 s before (one small binary), 2.5 s after. The test executables: 35 integration binaries of 1,092 MB before, 2 of 142 MB after (`it` 91 MB, `overshoot` 51 MB).
  - **A migrated template database per `#[sqlx::test]`, measured and dropped** (`perf/tests-template-db`, no commits): migrations cost about 0.11 s of each database test's 0.53 s under nextest (10 threads), about 13–15% of the database tests' summed time (10% at 2 threads), below the 20% bar. The rest is `CREATE DATABASE` (a copy of template1) and `DROP DATABASE` (which forces a checkpoint every time), which a template doesn't change. sqlx 0.9's `#[sqlx::test]` always creates from template1, so a template would also need a test macro of our own. Measured: one at a time in psql, create plus the 4 migrations 85.7 ms, a create from a migrated template 18.6 ms, an empty create 14.6 ms; `schema`, `admin_api` and `settle_pg` (168 tests) on a throwaway Postgres whose template1 was already migrated, the upper bound of any template scheme: summed time 114.2 s at best clean and 98.7 s migrated at 10 threads (13.6%), 64.3 s and 57.6 s at 2 threads in a 2-CPU container (10.4%).
  - **Coverage and CI** (`perf/tests-profraw-ci`). The nine tests that start the real binary after `.env_clear()` pass `LLVM_PROFILE_FILE` back through when it is set (`tests/it/common/coverage.rs`), so the children's coverage counts and they leave no `default_*.profraw` behind: 11 in the repository root and 17 in temp directories before, none after, and those suites' line coverage 54.03% before, 67.71% after (the same 141 tests). The overshoot scenarios run in CI's new `overshoot` job, uninstrumented, beside coverage, with their own Postgres and cache; coverage runs `-E 'not binary(overshoot)'`, and `ci` needs the new job. Locally, `cargo llvm-cov nextest -E 'not binary(overshoot)'` ran 1,698 tests in 80 s at 97.02% of lines (step A's 96.96% in CI still counted the scenarios and missed the children). Coverage's build and test were not split across runners: the split itself works (one nextest archive, two partitions of 849 tests each, the build directory moved away), but cargo-llvm-cov 0.9.1's report from a nextest archive leaves out every test binary under Cargo's new build-dir layout, which it finds only beside a `fingerprint` directory that archives don't carry: 85.82% against 97.02% for the same tests, still over the 80% gate, so nothing would flag it. Even working, the extra jobs and transfers (a 277 MB archive on macOS, about 120 MB of compressed profiles a partition) would cost about what they save.
  - **The whole suite, locally** (the shared 10-core Mac with other agents running, load 5 to 11; `origin/main` run once the same afternoon): `cargo nextest run` 67.6 s before (step A: 66 s), 60.4 and 62.7 s after, of which the overshoot scenarios, alone at the end, take about 27 s; `cargo test` 74.8 s before (step A: 80 s), 54.8 and 56.7 s after (the integration binary 26 to 28 s, the overshoot binary 27 to 28 s). Summed test time under nextest: the integration tests 298 s before, 271 and 287 s after; the four suites the waits changed, 88 s before, 58 and 61 s after.
  - **CI** (pull request #37's two runs, the 2-vCPU runner; step A's two runs on pull request #32 in brackets): the whole run 5 min 54 s and 5 min 51 s [6 min 50 s, 9 min 49 s]. `coverage` 4 min 55 s and 3 min 34 s [6 min 29 s, 9 min 30 s]: the instrumented build 1 min 15 s and 58 s [2 min 35 s, 4 min 9 s], then 1,701 tests in 2 min 55 s and 1 min 39 s [1,712 with the overshoot scenarios, 3 min 12 s and 4 min 36 s], 97.04% of lines both times [96.96%]. The new `overshoot` job 3 min 14 s and 3 min 23 s with no cache yet (a job's cache is saved only on `main`): a cold build of 1 min 48 s and 1 min 47 s, then the 18 scenarios in 39 s and 51 s. The long pole is now `First run`, the Docker build this change doesn't touch: 5 min 36 s and 5 min 35 s [4 min 22 s, 5 min 44 s]. The other jobs are unchanged: clippy 51 s and 44 s [47 s, 47 s], MSRV 54 s and 1 min 4 s [50 s, 61 s], deny 23 s and 33 s [27 s, 22 s], rustfmt 19 s and 18 s [22 s, 18 s], the diagrams 57 s and 1 min 8 s [74 s, 73 s].
  - **Reviews** (Rust and security, beside CI): no CRITICAL or HIGH. Fixed on #37 after its CI runs: the outage tests keep production's 1 s lookup, with `SENT_LATE` half a second from each end of its window (it had 200 ms and 300 ms, and the lookup pool's connection had 500 ms); the missed-notice timer is 4 s and the metering read timeout 400 ms, for wider margins on a loaded runner; `tests/it/layout.rs` fails on a test file no module declares and on a new binary beside `tests/it`; the `*_with_timing` constructors are `#[doc(hidden)]` and raise any wait under 1 ms (a zero spun the listener's reconnect, panicked the reload timer, or let Postgres end a session the gateway still waited on); `finish`'s grace is the write limit plus 500 ms rather than a fixed 3 s (3 s in production either way). Not changed: local `cargo test` now runs the tight-timeout database tests (the 300 ms relay acquire, the 250 ms reservation) beside every other module in one process; CI and `cargo nextest run` start a process per test, so only `cargo test` is affected.

**Still open after step B:** CI sharding (blocked: cargo-llvm-cov 0.9.1's report from a nextest archive leaves out every test binary under Cargo's new build-dir layout, 85.8% vs 97.0%; revisit when cargo-llvm-cov reads archives without `fingerprint` directories, and read the binary path from `NEXTEST_BIN_EXE_garmr`, since `env!("CARGO_BIN_EXE_garmr")` is fixed at build time); the per-test database's `CREATE DATABASE` and `DROP DATABASE` (about 0.4 s of each database test); and public repositories get 4-core runners, about twice as fast.

The 20 slowest tests, the input for step B (`cargo nextest run`, overshoot alone, an otherwise idle 10-core Mac; times are single runs, the overshoot and `outage_pg` ones move with the machine's load):

  1. 10.2 s `overshoot fleet::a_strict_fleet_is_admitted_settled_and_accounted_for`: a load scenario (an agent fleet through the real gateway, gate and writer, in a debug build); real work, not a wait.
  2. 7.4 s `outage_pg a_settlement_that_keeps_timing_out_while_the_store_answers_is_written_later`: a lock held until the settlement's writes time out, then a 1.5 s sleep and the writer's retry.
  3. 6.7 s `control refresh::a_missed_notice_is_caught_by_the_timer`: a real 6 s reload timer.
  4. 5.0 s `store connect_reports_an_unreachable_server_without_echoing_the_password`: sqlx retries the refused connection until `PoolSettings::default()`'s 5 s acquire timeout; a test-sized timeout makes it instant.
  5. 4.7 s `overshoot fleet::a_loose_fleet_is_admitted_settled_and_accounted_for`: as 1.
  6. 4.6 s `outage_pg commit::a_reservation_whose_commit_never_arrives_lets_go_of_its_counters`: the real 2 s commit wait, the 1 s lookup, then Postgres's idle-in-transaction timeout.
  7. 4.3 s `outage_pg commit::a_commit_is_asked_about_without_queueing_behind_admissions_waiting_for_the_pool`: the 2 s commit wait plus a caller that holds a connection 1.5 s.
  8. 3.8 s `outage_pg commit::a_hold_whose_commit_outcome_stays_unknown_still_counts_in_memory`: the 2 s commit wait and the 1 s lookup.
  9. 3.8 s `control refresh::keys_keep_working_while_the_database_is_down`: a 2.5 s sleep and the listener's reconnect backoff.
 10. 3.3 s `outage_pg commit::a_commit_still_in_progress_when_asked_about_is_asked_again_until_it_commits`: the 2 s commit wait and a late answer.
 11. 2.9 s `outage_pg commit::a_hold_whose_commit_never_reached_postgres_is_written_once_by_its_replay`: the 2 s commit wait, then the replay.
 12. 2.9 s `outage_pg commit::a_commit_that_times_out_and_rolls_back_is_undone_in_memory`: a 3 s `AFTER_THE_WAIT` delay past the commit wait.
 13. 2.8 s `outage_pg commit::a_commit_answered_after_the_wait_is_found_committed_and_admitted`: as 12.
 14. 2.8 s `control refresh::a_failed_reload_is_retried_without_waiting_for_the_timer`: 1 s timers, a 1 s and a 0.5 s sleep, the reconnect backoff.
 15. 2.5 s `outage_pg a_busy_counter_refuses_that_request_but_is_not_an_outage`: a locked counter, then a 1.5 s sleep.
 16. 2.2 s `overshoot fleet::strict_admission_latency_one_request_at_a_time`: 500 sequential requests; real work.
 17. 2.0 s `metering stream_may_outlast_read_timeout_while_upstream_keeps_sending`: a stream paced by 250 ms pauses (about 1.8 s of the test is the stream).
 18. 2.0 s `outage_pg a_full_buffer_refuses_until_it_drains`: waits for the 1 s probe to see Postgres back (not checked).
 19. 2.0 s `outage_pg commit::a_hold_that_committed_with_its_answer_lost_is_not_held_twice_by_its_replay`: the commit wait (not checked).
 20. 2.0 s `outage_pg a_request_admitted_before_the_outage_settles_after_it`: the 1 s probe (not checked).

By binary, the summed test time (tests run in parallel, so it is not wall time) is `outage_pg` 57 s (28 tests), `schema` 49 s (80, no single slow test: the per-test database), `admin_api` 39 s (67), `admin` 31 s (58), `overshoot` 31 s (18, alone), `budget_pg` 26 s (31), `aliases` 24 s (71), `settle_pg` 21 s (21), `control` 20 s (12); the 1,039 unit tests in the library take 17 s together. The 1-2 s waits in `outage_pg` and `control` are step B's first target, the per-test database (`schema`, `admin_api`, `admin`) its second.
- **The image says `commit unknown`** (found by `v0.1.0-rc.1`): the binaries report their commit, the image doesn't, because `release.yml` passes `GARMR_GIT_COMMIT` to the binary builds but not as a build argument to the image (the Dockerfile and the image job). The maintainer task "show the build commit in the image" now has its cause.
- **Downloaded release binaries need `chmod +x`** (GitHub downloads don't keep the execute bit): say so in the release notes template and the README's install section (Task 16).
- **Cut two database round trips per request** (the Cloud SQL benchmark, 2026-11-16): sqlx pings each pooled connection before handing it out (the pool's default `test_before_acquire`), and the hard cap creates missing counters in a separate statement. Removing both takes strict from 6 round trips to 4 and loose from 2 to 1. It matters most when Postgres is not in the gateway's zone. Before 1.0 (the maintainer's decision, 2026-11-16: 1.0 is far off).
- **Say in the docs that Postgres belongs in the gateway's zone**: the overhead targets assume about 1 ms; at 15 ms the hard cap adds about 120 ms (`docs/benchmarks.md`). `docs/operations.md`'s deployment topology should say so in one line.
- **Database tests tuned for a local Postgres:** six `outage_pg` tests (the relay pool's 300 ms acquire), `budget_pg`'s fifty-reservation test (a 5-connection pool), and `store`'s wrong-password test (impossible through an IAM proxy) fail against a remote database. Fine for CI; size them from the measured round trip, or mark the password test local-only, if remote runs become routine.
- **The outage buffer replays one write at a time** (`writer.rs`, one transaction each): about 140 a second on CI's runners, against about 800 batched. The default 50,000-entry buffer would take minutes, and `main`'s 2 s shutdown flush loses most of it. Replay in batches with `batch::write_batch`.
- [x] **A settlement can be dropped while Postgres is up** (`writer.rs`): busy failures followed by a passing probe logged the settlement as lost. Fixed on `ci/green` in the review round: it goes to the buffer unflagged (`Outage::retry_later`) and is replayed; only a full buffer loses it.
- **One slow acquire and one failed probe mark the store down.** Under load the writer's pool (2 connections, 2 s acquire) times out, the 1 s probe on a fresh connection fails too, and every request under `allow` is then judged from memory, flagged `during_outage`. Consider a longer probe limit or two failed probes. On CI-like 2-CPU runs the loose fleet is marked down once per run, near its start: the writer's lazily connected pool times out on its first connection under load ("pool timed out while waiting for an open connection"), then the probe's own fresh connection misses its 1 s too (a debug build, starved of CPU; Postgres itself is idle). Connecting the writer's pool at startup and giving the probe longer, or two tries, are the candidates. The fleet now fails if it happens more than once (`MAX_STORE_DOWNS`), and the unloaded and burst runs if it happens at all.
- [x] **A commit that fails with a connection error has an unknown outcome too** (`gate.rs`). Fixed on `ci/green` in the review round, with the timeout case: both are resolved by asking Postgres (see "Review fixes" above).
- **A hold whose commit outcome nobody could confirm stays counted in memory** until restart or the period's end (memory is seeded only at startup), whether or not Postgres kept it: an over-count, and only when the `pg_xact_status` lookup fails too. Consider re-seeding the in-memory counters from `spend_counters` when health returns to `Up`, or a later lookup.
- [x] **`security-reviewer` hasn't been run on the `ci/green` changes to `src/store/gate.rs` and `writer.rs`** (accounting code; CLAUDE.md's workflow step 3). Run in the second review round (2026-11-16): its findings are fixed or deferred below.
- **A settlement kept for retry turns judging to memory** (deferred MEDIUM, security review; `outage.rs` `push`). `Outage::retry_later` buffers it, which makes the store `Recovering`, so admission judges by this instance's memory with no outage until the retry is written, however long that takes. With several instances that leaves out the others' spend even under `block` (now stated in `docs/operations.md` and the README). Fix: keep health `Up` for a retried settlement and have the writer retry it while up, or judge `Recovering` by the larger of the locked Postgres counters and memory. Deferred because neither is small: the writer's replay is driven by `Recovering`, so the first changes the outage state machine the overshoot suite depends on, and the second changes how every recovery judges.
- **`src/store/gate.rs` is 874 lines,** over the 800-line soft ceiling (842 before the second review round; its new unit tests went to `gate_tests.rs`). Split the commit lookup (`resolve`, `commit_outcome`, `settled_status`, `rolled_back`, `Outcome`, `commit_wait`, `idle_limit`) into a module of its own.
- **Commit-outcome arms still without a test of their own** (deferred part of a MEDIUM, `gate.rs`): the lookup's query-error arm, its query-timeout arm (the black-holed test reaches it but can't tell it from an immediate unknown), and `Recovering` judging combined with `DownHolding`. Each needs a relay mode that lets the lookup connect and then fails or stalls only its query.
- **CI green is checked only in a 2-CPU container so far.** Check the first GitHub run after `ci/green` is pushed; the overshoot binary now takes about 60 to 90 s there.
- **The Dockerfile's `# syntax=docker/dockerfile:1` frontend is unpinned.** Consider pinning it by digest (Task 20).
- **arm64 runners while the repo is private.** If `ubuntu-24.04-arm` runners aren't available to the private repo, switch `release.yml`'s arm64 matrix entries to QEMU or a cross build until it is public.
- **Scorecard's SARIF upload needs code scanning,** which a private repo gets only with GitHub Advanced Security. `scorecard.yml`'s job skips itself while the repo is private (`if: ${{ !github.event.repository.private }}`) and runs once it is public; check its first run then.
- **Other suites with the same clock pattern** (`tests/budget_pg`, `tests/outage_pg`, `tests/overshoot/tenants.rs`, `tests/admin`, `tests/control/snapshot.rs`) write `effective_from: None` and admit at the host's clock. Give them an explicit start in the past if they flake.
- **Rerun the benchmark on an idle machine** (ideally Postgres outside Docker Desktop), replace the loaded results in `docs/benchmarks.md`, and decide whether the strict target is per single key or under concurrent load on one member or team.
- [x] **Task 3: the Docker manual check** (run 2026-11-16; see Task 3's Progress entry; the compose stack ran in every smoke test). `docker build -t garmr . && docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr`, then `/readyz` and the `x-garmr-store` header. Recheck `docker compose up --build` too, now that compose sets `GARMR_CONFIG` and the image doesn't.
- **Task 3: `503 starting` is unreachable in the real binary** (deferred MEDIUM, `src/main.rs`). `Readiness::starting()` is made after the snapshot and the listeners, and the port opens only once ready, so a probe gets a refused connection. Answering `starting` means binding and serving `/healthz` and `/readyz` before the snapshot and `Outage::load`, then swapping in the full router: a startup restructuring, not a review fix. A refused connection already reads as not ready; documented in `docs/operations.md`.
- [x] **Shutdown takes up to 12 s while the docs recommend 10 s: decided 2026-11-30 (Product), bound the flush so 10 s is true** (from the docs check, issue #21 item 2). Done 2026-11-30 in #30 and #32 (a write already under way at the deadline is cut and logged). Today `SHUTDOWN_DRAIN_TIMEOUT` (7 s, `src/main.rs`) is followed by `Writer::finish`, which waits `SETTLE_FLUSH_TIMEOUT` (2 s) plus `WRITE_GRACE` (3 s, `src/store/writer.rs`), so 12 s in the worst case. The fix: one deadline of 9 s from the signal covers drain, flush and grace together; the drain gets at most 6 s, so the flush always keeps at least 3 s, and anything still unwritten at the deadline is logged and counted as lost, as it would be under SIGKILL anyway. Reason: 10 s is Docker's default and compose's `stop_grace_period`, and most operators never change it; recommending 15 s would leave everyone on the default losing records in the worst case, which is worse than a bounded flush that says what it dropped. Acceptance: a test with paused time and a stalled writer shows the process exits within 9.5 s of the signal, and a test with a healthy writer shows no settlement lost. The docs say 15 s (#27) until that code merges, then return to 10 s in the same pull request. Engineering may object on safety; small, stream B, after step B.
- **Task 3: the drain window is zero** (deferred MEDIUM, `src/main.rs` `serve_until_stopped`). `mark_draining()` is followed at once by `stop.send(true)`, so only connections already open see `503 draining`. A configurable grace period would need a config field and slow every shutdown, tests' included; a preStop sleep gives the same effect and is documented.
- **Task 3: the image breaks mounted-config users** who don't set `GARMR_CONFIG`. Add the CHANGELOG line (Task 12). Done 2026-11-16 in the 0.1.0 CHANGELOG.
- **Task 3 (LOW): flaky binary startups.** `Gateway::ready`'s 20 s wait in `tests/ephemeral.rs` (and the same wait in `tests/single_port.rs`) timed out under load or on a freshly linked binary, then passed on rerun. Raise the wait if CI hits it.
- **Task 3: `garmr help`** (`src/cli.rs`) doesn't mention `/readyz` or the banner.
- **Task 4: single-port admin-key lookups before any rate limit** (deferred MEDIUM, `src/admin_api/auth.rs`). An admin-key-shaped token costs one indexed lookup on the admin pool; a flood can fill the 8 admin request slots (503 busy) but not the gateway's connections. A per-client limit or pre-database cache waits for milestone 5b; until then block `/admin/` at the proxy when the gateway is internet-facing (documented, and warned at startup).
- **Task 4: `src/config.rs`** is further over the 800-line soft ceiling (982 lines; 1018 after Task 9). Split it (Task 19 or 20): `FileMetrics` and `validate_metrics` into `config/metrics.rs` (a child module reaches the parent's private `served_at`, `overlaps` and secret helpers), and `Config::parse_from` (57 lines on `main`, 75 now) into the store, listener and budget steps.
- **Task 5: images report `commit unknown`.** `.dockerignore` keeps `.git` out of the build context; pass `GARMR_GIT_COMMIT` (`--build-arg`, `${GITHUB_SHA}`) in the Dockerfile's builder stage and `release.yml` (Task 14). `build.rs` already reads and checks it. **Done 2026-11-16** (the v0.1.0 launch plan, item 4a, with the `chmod +x` note in the release notes, 4b): the Dockerfile's `ARG GARMR_GIT_COMMIT` and the image job's `build-args`, held by `tests/release_build.rs`; proven on the v0.1.0 tag's image.
- **Task 5: `init` writes `garmr.toml`, `serve` reads `config/gateway.toml`.** Users need `GARMR_CONFIG=garmr.toml`, as `init`'s next steps say. Decide in Task 16 (the quickstart) whether `ConfigLocation` should also find `./garmr.toml`.
- **Task 5: `check`'s warnings restate `main.rs`'s `log_providers` and `log_prices`.** Move them into one shared function now that Tasks 3 and 4 are merged. No unit test covers `check`'s "default_model cheaper than a listed model" warning (it reuses `Provider::default_undercuts_listed`, which is tested).
- **Task 5 (LOW): two `print_stdout`s** (`src/main.rs` and `src/cli.rs`); `main` should use `cli::print_stdout`.
- **Task 5 (LOW): `price_source` and `provider_row` repeat one match** (`src/cli/check.rs`), and their `none` texts already differ.
- **Task 5 (LOW): `store_and_keys` is long and nested** (`src/cli/check.rs`, about 55 lines). In durable mode it only runs `Seed::load`, not `Seed::snapshot` against the catalogs, so a seed the catalogs reject (an override naming an unknown provider) may pass `check` and fail in `serve`. Split it into durable and ephemeral parts, and check what `serve`'s durable seed apply validates.
- **Task 5 (LOW): `build.rs` can report a stale commit.** It watches `HEAD`, `packed-refs` and the branch's loose ref if it exists; after `git gc` packs refs, a later commit writes a loose ref that wasn't watched. Also watch `logs/HEAD`, or document it.
- **Task 7: basis `settled` includes the uncertain-usage fallback** (LOW, `src/proxy/mod.rs`). A 2xx JSON with missing or unreadable usage settles at the estimate but is reported `settled`, as is the no-answer `fail()` path. This matches the ledger; either document that `settled` means "what the ledger counts", or report `estimate` when settlement fell back, with a test for a malformed JSON 200.
- **Task 7 (LOW): `cost_if` clones the whole `Draft`** (`src/record.rs`) for the upstream-error case, whose result is always the fixed zero settlement; return `Cost::NOTHING` there without the clone, keeping one test tied to `budget_spend`.
- **Task 7 (LOW): `src/metering.rs` is 768 lines**; move `ReadBody`, `read_whole` and `concat` into `metering/read.rs` before the next change crosses 800.
- **Task 7: not measured.** The time to first byte the JSON buffering adds to non-streamed answers (Task 18's bench), and memory: up to 8 MiB per in-flight non-streamed answer, twice that briefly while chunks are joined. The cost headers are also absent from auth 401s, unknown routes, `/v1/models` and `/garmr/v1/budget`; extend them if the Acceptance item's "every response" means those.
- **Task 10 (LOW): name lookups are global** (`src/admin/lookup.rs`). Key labels are unique only per membership, team and developer slugs per org, and the key lookup counts revoked keys, so a common label such as `laptop` is usually 409 `ambiguous` and a revoked key can make a live label ambiguous. Document it in `docs/admin-api.md`; optionally prefer unrevoked keys.
- **Task 10 (LOW): the not-a-UUID rule is the service's, not the schema's** (`src/admin/keys.rs`, `admin_keys.rs`). Rows written earlier or by hand can be UUID-shaped and are then reachable by id only. Optionally an append-only migration with a named CHECK and a schema test.
- **Task 10 (LOW): `org_policy` by name needs Postgres** (`src/admin_api/reads.rs`); by id it doesn't. A name resolving to an archived org gets its 404 only from `rules()`. Note both in the handler and `docs/admin-api.md`.
- **Task 10 (LOW): unindexed name lookups.** Teams, developers and keys have no index on the slug or label alone (theirs lead with `org_id` or `membership_id`), so name lookups scan. Fine at admin volumes.
- **Task 9 (deferred MEDIUM): `src/config.rs` and `Config::parse_from`** grew past the ceiling and past 50 lines (see the Task 4 item above, which now names the split). Not done in the review-fix pass: it moves private items across modules in the file with the most tests, and the file stays over 800 lines either way until the real split.
- **Task 9 (LOW): the notice's log fields are written twice.** `alias::warn_deprecated` (config and seed, at load) and `admin_api::deprecated::log_names` (per call, with the request ID) both log `deprecated` and `replacement`. A third caller should share one function.
- **Task 9: the CHANGELOG (Task 12) must list the renames,** the metrics changes (the `developer` label is now `member`; three refusal reasons renamed; old series go stale, so dashboards and alerts must change) and the usage log field. `docs/deprecations.md` is the source. Done 2026-11-16 in the 0.1.0 CHANGELOG.
- **Task 9: at Garmr 1.0, remove the aliases.** `docs/deprecations.md` is the list, and `tests/vocabulary.rs` checks it against `alias::DEPRECATED_SPELLINGS` and `admin_api::deprecated_routes()`, so removing one without the other fails the test.
- **Task 9 (LOW): the four constraint names** (`developers_slug_unique` and the others) still appear in admin 409/422 text (Decision 3). Map them to public names if a second name for each rule becomes worth it.
- **Task 9 (LOW): `docs/admin-api.openapi.yaml` is not scanned by `tests/vocabulary.rs`** (its spec test covers routes and the deprecated flags). Add it, with the deprecated operations exempt.
- **Task 9 (LOW): nothing scans every gateway response for an old name.** `tests/aliases/gateway.rs` checks the known surfaces (headers, `/garmr/v1/budget`, both refusal shapes, the usage log, metrics); a new output surface needs adding there.
- **Task 9 (LOW): the README's Roadmap and the PRD's milestone titles still say "per developer and team"** (history, exempted by the vocabulary guard). Reword in the README rewrite (Task 16).
- **Failed calls (decided 2026-11-16, PRD Pricing): done 2026-11-16 (branch `docs/failed-calls`).** `docs/usage-accounting.md` gains a "Failed calls" section and no longer says Anthropic doesn't bill failed requests; the `src/metering.rs` comment and CLAUDE.md's rule match. Provider error statuses stay at $0, flagged `upstream_error`, until milestone 13's reconciliation shows a provider bills them. Two doc fixes follow: `docs/usage-accounting.md` (about lines 25, 129 and 184) stops saying Anthropic doesn't bill failed requests (it isn't documented), with the comment in `src/metering.rs` (about line 57) to match; and CLAUDE.md's "never report zero" rule names provider error statuses as its documented, flagged exception beside forwarded unpriced models.
- **The public audit (decided 2026-11-16, PRD Open Questions):** Task 18's benchmark gains a cache-heavy cost-accuracy scenario and an overshoot-against-the-cap scenario, against the stub upstream, with Garmr's own numbers only; side-by-side runs against other gateways come after milestone 5.
- **The public audit, part one: done 2026-11-16 (handoff 05, branch `m4b/audit`).** `scripts/audit/run.sh` (`scripts/audit/audit.py`, the stub's `--scenario` and `--truth`, `scripts/audit/scenarios.toml`), results in `docs/audit.md`. Accuracy exact on all 12,000 certain steady requests per run; the ledger held. **Gap found, to fix next in a separate change:** an Anthropic stream whose `message_delta` has no `usage` settles `completed` at `message_start`'s counts, unflagged (`src/provider/anthropic/sse.rs` sets `saw_delta` on any `message_delta`), charged 0.45 to 0.54 of its true cost in the audit. It breaks the hard cap too: strict enforces the counter, which reads about half of real spend, so the `no-final-usage` Messages burst really cost 0.87 to 1.12 times the $1.00 cap across seven runs (over 1.05 in two), and the audit marks the hard cap, and repeatability in true spend, not met. The hard cap held everywhere else (at most 0.92x as counted, 0.89x true). After review (2026-11-16), the audit judges a strict burst on true spend as well as the counter, and a burst with any request counted below its true cost is not met. **Fixed 2026-11-16 (branch `fix/anthropic-delta-usage`, `68fbaad`):** a completed stream whose last `message_delta` reports no `output_tokens` (no `usage`, a `null` one, or the count missing or `null`) is `usage_uncertain` and settles at the larger of its estimate and its counts; `the_gateway_flags_a_messages_stream_whose_delta_has_no_usage_and_charges_at_least_its_true_cost` in `tests/stub_upstream/scenarios.rs` is no longer ignored, `docs/usage-accounting.md` states the rule, and the CHANGELOG lists it under Fixed. **Audit rerun, done 2026-11-16** (two full runs at `622e0d8`, the second with `AUDIT_PREVIOUS` set to the first; `docs/audit.md` regenerated): every criterion met in both. Hard cap: at most 0.924x and 0.938x as counted (the `no-final-usage` Messages burst, now counted at its estimate), 0.890x and 0.887x true (`over-estimate` Chat), no request counted below its true cost; that Messages burst now really costs 0.18x the cap (9 of 200 admitted in both runs). Steady `cache-heavy`, `reasoning` and `over-estimate` exact for every request, none flagged. `no-final-usage` steady: every request flagged and charged at least its true cost on both formats (Messages 5.126x in total, 5.05 to 5.19 per request, from the dearest-rate estimate; Chat 3.559x). Ledger held. The two runs agree: accuracy identical, no overshoot either time, no strict burst's spend moving by more than one request.
- **From the dependency review (2026-11-16):** the hardening branch (`.claude/plans/ai-gateway-m4b-hardening.plan.md`, H1 to H7) is next. Its "Before 1.0" list goes here: Garmr's own accept loop (header-read timeout, HTTP/2 decided explicitly), a total request-body deadline (408), a gateway in-flight cap held to the end of the body, a catch-panic layer, the metrics histogram's `+Inf`/`_count` race, fuzz or property tests for the SSE framer, both facts parsers and `ChatRewrite::apply`, the CLI's `--opt=value` and `<cmd> --help`, one bearer-token parser, the two trust stores documented, `cargo auditable` builds, and a build-vs-buy ADR. Its "when triggered" items (lexopt, prometheus-client, milestone 8's event-stream decoder and auth crates, the milestone 5 crate split, milestone 17's proxy-or-aggregator choice) stay in that plan.
- **The shutdown bound: built 2026-11-30 (branch `shutdown-9s-deadline`).** One deadline, 9 s from the signal (`src/shutdown.rs`): the drain takes at most 6 s, and `LedgerWriter::finish` returns within what is left. At shutdown the writer retries nothing, probes only while a probe's limit still fits before the deadline (after that the store counts as down, so what failed is buffered and logged), starts no write in the last 0.5 s and cuts any still running 0.25 s before the deadline, so nothing it holds is dropped unlogged with an aborted task. The docs are back to 10 s.
- **From the shutdown bound's review, done 2026-11-30 (branch `shutdown-followups`, after #30 merged).** (1) `Writer::limited` worked out its cut-off when a write started, so a write already under way when `finish` was called never saw the deadline and was aborted with the task, its settlement lost unlogged (reproduced: a write blocked 150 ms on the counter lock, then `finish(200 ms)` returned with `garmr_settlements_lost_total 0`). It now races the write against the shutdown (`LedgerWriter::finish` sets the instant, then wakes a `Notify` that `limited` registered before reading it), and `outage_pg::a_write_already_under_way_sees_a_shutdown_shorter_than_its_limit` holds it; a unit test also keeps `write_limit + CUT_MARGIN` within the flush a full drain leaves, so a write started then still gets its whole limit. (2) `outage_pg`'s lock-at-shutdown test sleeps before `finish`, so its write really starts first. (3) `docs/operations.md`'s shutdown diagram and scale-in line now say streams still open after the drain keep running, and one still open when the flush ends is logged as lost, as the README says. (4) A CHANGELOG line; the suspicion probe that shutdown skips no longer logs "a probe on a fresh connection failed"; this plan no longer says the writer skips probes.
- **From the follow-ups' review (LOW, deferred): a probe already under way when `finish` is called isn't cut** (`Writer::probe` doesn't go through `limited`; up to `PROBE_LIMIT`, 1 s). With a `within` under about 1 s the task could be aborted while it still holds the settlement that failed. Not reachable in production, where the flush always gets at least 3 s; race the probe against `stopping` too if `finish` is ever given less.
- **From the shutdown bound's review (MEDIUM, deferred): connections cut by the drain timeout aren't aborted** (`src/main.rs` `serve_until_stopped`). axum 0.8 runs each connection in its own spawned task, and dropping the serve future at the drain timeout doesn't end them. A stream still open at 6 s keeps running through the flush and is dropped only when the runtime shuts down, after `finish`. Its record then finds the queue closed and is logged as lost, not settled, so the README's "still get a usage record and a settlement" holds only for streams that end before the flush finishes. The fix is Garmr's own accept loop (already on the "Before 1.0" list): track the connection tasks and abort them at `drain_ends`, before `finish`.
