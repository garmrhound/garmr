# Plan: Milestone 4b: First run and developer experience

**Source PRD**: `.claude/prds/ai-gateway.prd.md`
**Selected Milestone**: 4b. First run and developer experience
**Complexity**: Large. Postgres becomes optional, which touches config, startup and every store-backed trait. A new CLI surface and two new response surfaces (`/v1/models`, the cost header). The user-facing vocabulary is renamed with aliases, and the release and community engineering starts from nothing (there is no `.github/` yet).
**Status**: IN PROGRESS. Confirmed by the user on 2026-11-15, with Decision 8 as recommended. Task 1 next.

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
7. **Deferred out of 4b** (recorded in the PRD). The OpenSSF Best Practices badge, labelled good-first issues and GitHub Discussions are things you do on GitHub after the repo is public. The callout schema crate goes to milestone 5, which defines `garmr-callout/v1`.
8. **Public-release decisions** (decided 2026-11-15):
   - **Git history is not rewritten**, unless the pre-publication scan finds a real secret or personal data. Checked on 2026-11-15:
     - all 65 commits use the GitHub no-reply address;
     - no real key pattern (`sk-or-v1`, `sk-proj`, `sk-ant-api`) appears anywhere in `git log -p`.
     - A rewrite would break the commit references the PRD uses and lose an honest history.
   - **`.claude/` stays tracked** as public design history (the PRD and the milestone plans), lightly curated:
     - a short `.claude/README.md` says these are working documents and the plans are historical, with the ADRs and `docs/` as the reference;
     - a pass edits wording meant only for the maintainer, never deleting history;
     - `.gitignore` covers `.claude/settings.local.json` and any local session or memory files.

## Design

### Store modes

| | Ephemeral (`DATABASE_URL` unset) | Durable (`DATABASE_URL` set) |
|---|---|---|
| `KeyStore` | `ControlCache` over a `ControlSnapshot` built in memory: the dev key, or a seed (needs `GARMR_ALLOW_EPHEMERAL=1`) | as today |
| `BudgetGate` | `MemoryBudgetGate`: the same `store::check` rule over in-memory counters (the ones `Outage` keeps today, extracted) | `PgBudgetGate` |
| `UsageSink` | logs plus metrics (`MetricsSink` over a log-only sink) | ledger, logs plus metrics |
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
  - Add a log-only `UsageSink`.
  - A seed file loads into a memory snapshot only with `GARMR_ALLOW_EPHEMERAL=1`.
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
- **Action**: Gateway-key auth. Lists the models the caller can route: configured models and catalog models per provider. A forwarding provider shows as one entry with a note in the docs. The shape depends on the request:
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
  - The MSRV policy is latest stable minus two. Today that means `rust-version = "1.97"` (stable 1.99.1), from the 1.94 now in `Cargo.toml`.
  - Add `CHANGELOG.md` (Keep a Changelog). It starts at 0.1.0 and sums up milestones 1 to 4b.
- **Validate**: `cargo +1.97 check --all-targets` passes; the full validation passes.

#### Task 13: CI on every PR
- **Action**:
  - `ci.yml`: fmt, clippy `-D warnings`, tests against a Postgres service container, `cargo llvm-cov --fail-under-lines 80`, `cargo deny check`, an MSRV check, `scripts/check-diagrams.sh`, and the first-run check from Task 17.
  - `scorecard.yml`: the OpenSSF Scorecard.
  - `dependabot.yml`: Cargo, GitHub Actions and Docker.
  - Actions pinned by commit SHA, with least-privilege `permissions:`.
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

#### Task 16: README rewrite and docs
- **Action**:
  - The README opens with a 60-second quickstart (three commands). Then integration snippets (OpenAI and Anthropic SDKs in Python and TypeScript, Vercel AI SDK, LangChain, OpenAI Agents SDK, Claude Agent SDK, Claude Code, Cursor), the two modes, and links to the docs.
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
cargo +1.97 check --all-targets                       # MSRV
scripts/check-diagrams.sh
scripts/first-run.sh                                  # fresh clone to first request, stub upstream
ANTHROPIC_API_KEY=... scripts/smoke-test.sh           # durable mode unchanged (run by the user)
PROVIDER=openrouter OPENROUTER_API_KEY=... scripts/live-openai-compatible.sh   # free (run by the user)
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

- [ ] `docker run` with one provider key gives a working gateway: a first request within 5 minutes and 3 commands, checked by `scripts/first-run.sh` in CI
- [ ] Ephemeral mode enforces the dev budget and says it is ephemeral (banner, metric, header). Durable mode is unchanged (suite and smoke test).
- [ ] `/readyz`, `$PORT` and single-port mode work as the container contract says
- [ ] `garmr init`, `check`, `version` and `GET /v1/models` work as specified
- [ ] Every response carries `x-garmr-cost-usd`, and every refusal a stable reason code, request ID and, for budgets, reset time, in both shapes
- [ ] The frozen vocabulary is in config, the seed, the admin API and the docs, with the old names accepted and warned
- [ ] CI is green on every PR. A signed multi-arch pre-release with an SBOM and provenance has been verified.
- [ ] The community and security files are in place. `#![forbid(unsafe_code)]` is set. CHANGELOG and MSRV are done.
- [ ] README, `docs/limitations.md` and `docs/platforms.md` are written. CLAUDE.md and the PRD are updated.
- [ ] Coverage ≥ 80%; `cargo deny` passes; reviews are done; CRITICAL and HIGH fixed
- [ ] The public-release decisions are made (Task 21)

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
- The README and `garmr help` still say `DATABASE_URL` is required. That stays true until Task 2 wires ephemeral mode, which updates them.

## Review follow-ups

None yet.
