# Changelog

All notable changes to Garmr are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/).

<!-- To cut a release: replace "Unreleased" with the date in the release's heading, then add an empty "## [Unreleased]" above it. The release workflow publishes the section whose heading starts "## [<version>]" (a pre-release such as 0.1.0-rc.2 falls back to "## [0.1.0]"). -->

## [Unreleased]

### Added

- The hold reaper. A strict hold whose settlement never arrives (the gateway crashed, or the settlement was lost and logged) is settled in the ledger at its estimate once it is 72 hours old, flagged `hold_expired`, so every strict hold it reads ends with exactly one settle. Counters don't move. Every instance runs it once a minute on a connection of its own, while its store is up; the first builds the BRIN index on `ledger_entries.at` it reads through, concurrently, at runtime. Holds already more than 10 days old at the upgrade stay open. See `docs/operations.md`, "Expired holds".
- The hold reaper on `/metrics`: `garmr_holds_expired_total`, `garmr_reaper_pass_failures_total{reason}` (`index`, `timeout`, `read`) and the gauge `garmr_reaper_behind_seconds`, so a reaper that stops making progress shows as a growing gauge, not only as a warning a minute. Each failure stage logs its own warning, and a failed read checks the index again, so one dropped after it was built is rebuilt.
- A new table, `budget_claims` (migration 0006), for the hard cap's coming admission from memory (milestone 5a, ADR 0007): a gateway's claim on one budget, written under the counter's lock so that counted spend plus every live claim never passes the cap. Each heartbeat now carries its own liveness window (`gateway_heartbeats.live_for_ms`), so every gateway judges another's claims the same way, and a heartbeat that had lapsed voids its gateway's claims when it comes back. A hard-cap admission through Postgres counts every live claim on its budgets beside the counted spend (`counters + every live claim + estimate <= cap`), read in its own transaction after the counter locks, and deletes dead gateways' claims there; a live claim with no room in a measure the budget now caps gets a retryable 503 (`store_error`) until it is renewed. No gateway writes claims yet, so admission behaves as before.
- `[database] two_zone_strict` (default `false`): the hard cap (`strict`) also admits from memory, within a claim on each budget's headroom that the gateway's resync keeps in `budget_claims`, and asks Postgres per request near a cap, during the first two resync intervals, and whenever the resync fails or falls behind. Such a request's `reserve` is written with its settlement, flagged `far_zone`. Turn it on only once every gateway on the database runs this version: an older gateway counts no claims. It needs `spend_resync_interval_ms` of at least 1000. `garmr check` names it and warns while it is on. On `/metrics`: `garmr_far_zone_open`, `garmr_far_zone_claims`, `garmr_far_zone_unsettled_requests`, `garmr_far_zone_admissions_total` and `garmr_budget_claim_failures_total`. The resync's connection checks are bounded: a connection whose network path died without a reset is given up after about one resync interval and replaced within the resync's own bound, instead of holding the resync's one connection until the operating system gives up on it.

- Pre-flight cost: `POST /garmr/v1/estimate/messages` and `POST /garmr/v1/estimate/chat/completions` take the body you would send to `/v1/messages` or `/v1/chat/completions` and answer, as JSON, what Garmr would estimate and hold for it and whether it would be admitted now (a refusal's reason, message and reset time included), with what the response's budget headers would show. They run the same read, routing and pricing as the real request and hold, send and record nothing; advisory, like the budget read, and stable within `v1`. Counted in `garmr_estimates_total{outcome}`. See `docs/clients.md`, "What a request would cost, before sending it".
- Decision lookup: `GET /admin/v1/requests/{id}` returns what each phase of one request decided (read, route, admit, send: the outcome, the provider and alias, the reason code, the provider's status), by the request ID in `x-garmr-request-id`; never request or response text. Records are stored best-effort in a new table, `request_decisions` (migration 0007), by a writer of their own that never shares the ledger's queue, connection or transaction (it gathers up to 50 ms of requests into one insert and commits without waiting for the WAL flush, and at a graceful shutdown writes what it has queued beside the ledger's flush, within the same deadline), and deleted after `[database] decision_retention_days`. Storing is off by default (`decision_retention_days = 0`, which stores no new records and deletes none: clear old ones with `TRUNCATE request_decisions`), because with it on durable mode's overhead p99 rose by up to about 1 ms on the 2-core bench; set it above 0 (7 is a good start) to turn it on, and `garmr check` and the startup banner say whether it is. A missing record is a 404 and doesn't mean the request never happened. New metrics: `garmr_decision_records_dropped_total{reason}` and `garmr_decision_records_expired_total`.
- Model aliases on `/v1/chat/completions`: an `[aliases]` table maps a name clients send to one to four targets, each `"<provider slug>:<model>"` that an `openai_chat` provider lists, for example `chat = ["ollama:llama3.1:latest", "openai:gpt-6-luna"]`. A request naming an alias goes to its first target with `model` set to the target's, and is held, priced, recorded and settled as a request for that model (the usage record names the target's provider and model). Alias names are matched exactly and may not reuse a listed name; a target its provider doesn't list (forwarding doesn't count) stops the gateway at start, and `garmr check` lists each alias with its targets in order. `GET /v1/models` lists aliases, owned by the first target's provider. The usage log line's new `alias` field and the route's decision record (outcome `aliased`) name the alias a request used. With several targets, admission holds once, at the dearest target's reservation (each priced by its own provider's book, refused if any can't be), so whichever target answers is covered; settlement prices the answer with the book of the provider that answered and releases the rest of the hold. When a target can't be reached, or answers `401`, `403`, `429` or a `5xx` before the first byte, the next is tried under the same hold with its own body rewrite, and the request is recorded, costed and settled as the answering target's; any other status or any byte of a body is the answer, and a target that times out after receiving the request is not retried (it may have generated). Each attempt has a `send` decision record (new outcome `fell_back`). When the last target can't be reached or answers `429` or a `5xx`, or a pinned alias's one provider does, the client gets a retryable `503` with a new reason code, `alias_unavailable`, at $0 (ADR 0006), with the provider's `retry-after` when it sent whole seconds from 1 to 3600; never another provider, and never the failing provider's own answer. A refused operator key (`401`, `403`) on the last target stays the `502` `upstream_unavailable`. A new metric, `garmr_alias_fallbacks_total{provider,reason}`, counts each attempt that fell back, by the provider that failed. Migration 0008 lets a ledger `settle` name another provider than its `reserve`, so a request that fell back settles under the provider that answered (a strict reserve written at admission names the first target's); every other field must still match.

### Changed

- `GET /garmr/v1/budget` is declared stable within `v1` (fields only added, never removed, renamed or redefined) and advisory (admission enforces). While the gateway's spend resync is fresh, and while the store is down or recovering, it answers from memory with no database read and no read limit, and `as_of` is when the last resync's read began rather than the time of the answer; otherwise it reads Postgres as before. In ephemeral mode it never takes a read slot.
- The soft cap (`loose`) admits from memory in durable mode: each gateway rereads every gateway's spend from Postgres about once a second (`database.spend_resync_interval_ms`, default 1000) and judges loose requests by that copy, with no Postgres round trip on their path. If the resync fails or falls three intervals behind, loose asks Postgres per request again, as before. With several gateways on one Postgres, each normally sees the others' spend one interval late, and up to three intervals late while resyncs fail. Each resync also writes the gateway's heartbeat to a new table, `gateway_heartbeats` (migration 0005). Its age is the gauge `garmr_spend_resync_age_seconds`; it never changes `/readyz`. The hard cap (`strict`) is unchanged. See `docs/operations.md`, "Running more than one instance".
- The gateway audit was rerun at a public commit with the fixed stub (`docs/audit.md`, raw results in `docs/audit/runs/2026-12-05-7ac19d9/`): every criterion met; the hard cap held at most 0.94 times the cap as counted and 0.91 times in true spend.
- Shutdown has one deadline, 9 s from SIGTERM: open requests drain for at most 6 s, and the settlement flush gets the rest, so Docker's default 10 s stop grace period is enough again (it was 12 s at worst). A write still running a quarter of a second before the deadline, including one already under way when the flush began, is cut short, and its settlement is logged with its replay fields and counted in `garmr_settlements_lost_total` rather than dropped unlogged. See `docs/operations.md`, "Graceful shutdown".
- The gateway audit's repeatability criterion now covers `strict` only: a `loose` burst's spend is shown for both runs side by side and not compared, since how much of a burst a soft cap lets through depends on how fast settlements land on the machine. `audit.py compare` prints them as `loose, reported`. Every `strict` criterion is unchanged. See `docs/audit.md`.
- `garmr init` now suggests a `garmr check` line that passes on the file it just wrote without a database (`GARMR_ALLOW_EPHEMERAL=1 garmr check --config garmr.toml`), and says the check reads `ANTHROPIC_API_KEY`. Before, the suggested line exited 1 until `DATABASE_URL` or `GARMR_ALLOW_EPHEMERAL=1` was set.

### Fixed

- A hard-cap reservation whose commit nobody could confirm was added on top of every resync of the in-memory counters until all its periods ended, up to a month, so admission from memory could refuse early by up to one estimate per such reservation. Each resync now asks Postgres whether the reservation's transaction ended, and stops adding it once Postgres reports it ended, normally within seconds. At most 1,024 such holds are kept; past that the oldest is dropped, logged, and could count under until the next resync reads it if its transaction has not ended. A reservation still in progress is never taken for ended. A change made during a resync is also no longer added again to counters of other periods on every read.
- `garmr version` named a stale commit when the binary was built from a checkout whose branch ref was packed (after `git gc` or `git pack-refs`): the next commit didn't rerun the build script. `build.rs` now also watches the directory the next commit writes the branch's ref into. `scripts/bench/pairs.sh` now stops at a side whose binary names a commit other than its checkout's, so a stale stamp can't be measured under the wrong name.
- `audit.py compare` (and the audit's repeatability check) missed a line that only the earlier of the two runs has, so a run with a burst missing passed. A line in either run alone is now a difference.
- The stub provider (`scripts/stub-upstream.py`) answered about 40 ms late on Linux: it wrote each answer's headers and body separately with Nagle's algorithm on, so the body waited for the client's delayed acknowledgement. It now sets `TCP_NODELAY`. The benchmark measured a tenth of its load because of it; `docs/benchmarks.md` has the rerun.
- On `/v1/chat/completions`, a body holding serde_json's private raw-value key (`$serde_json::private::RawValue`) as the first key of any object is refused with a 400 (`invalid_request`, "the request body holds a reserved JSON key") whenever Garmr rewrites the body: a stream to a provider whose `stream_usage` is `inject`, or any request to a provider priced in its config. serde_json 1.0.157 refuses that key inside a raw value, and the rewrite answered such a body with a 500 and an error-level log line. The hold is released as before; nothing is sent. A body Garmr forwards unchanged still goes through as sent.

### Security

- `serde_json` 1.0.157 (from 1.0.154), the minimum in `Cargo.toml` raised to match, for RUSTSEC-2026-0649 (a `RawValue` deserialised from a map skipped validation) and RUSTSEC-2026-0650 (a crafted key, serde_json's private raw-value key, let a `Value` parse pass the 128-level nesting limit and overflow the stack). Neither is reachable through the gateway as far as we can tell: request and response bodies are read by typed or streaming visitors that never build a `Value`, and the OpenAI Chat rewrite reads `RawValue`s only from text. New tests send 100,000 levels of nesting, and the reserved key chained through 12 links of 120 levels each, in each place a client controls to both request parsers and the rewrite.

## [0.1.0] - 2026-11-19

The first release. Garmr is a lean LLM gateway in Rust that puts dollar and token budgets on every member and team, admits each request against them before it is sent, and records what the request really cost in a Postgres ledger, settled exactly once. It covers milestones 1 to 4b.

### Added

**The gateway**

- `POST /v1/messages` (Anthropic Messages) and `POST /v1/chat/completions` (OpenAI Chat Completions), streaming or not, with an allowlist of headers in both directions. `GET /v1/models` in either format's shape. See [connecting clients](docs/clients.md).
- Providers as configuration (`[[providers]]`): Anthropic and OpenAI with built-in price catalogs, and self-hosted vLLM and Ollama priced in the config (a `$0` rate is allowed). One OpenAI-format provider may take models no provider lists (`unlisted_models = "forward"`); one nothing prices settles at $0, flagged `unpriced`.

**Budgets and accounting**

- Dollar and token budgets per member, team and organisation, by day, ISO week or month; a team can only tighten its organisation's rules.
- Hard cap (`strict`, the default: a request holds the most it could cost before it is sent) and soft cap (`loose`), with policies for an exhausted budget, an unpriced model (`on_unpriced_model`) and a budget store outage (`on_store_unavailable`).
- An append-only ledger: every request settles exactly once, from the usage the provider reports. Usage that may have been spent unseen is flagged `usage_uncertain` and charged at least its estimate, never less; a provider's error status settles at $0, flagged `upstream_error`, by decision ([failed calls](docs/usage-accounting.md#failed-calls)). Price overrides per organisation. See [usage accounting](docs/usage-accounting.md).
- Cost and remaining-budget headers on every proxied response (`x-garmr-cost-usd`, `x-garmr-cost-basis`, `x-garmr-budget-*`), `GET /garmr/v1/budget` for the caller's own budgets, and a stable reason code in the body and `x-garmr-reason` header of every error Garmr returns.

**Running it**

- Durable mode on Postgres (migrations at startup; during an outage, `allow` admits from memory and replays the ledger writes afterwards) and [ephemeral mode](README.md#without-a-database-ephemeral-mode) with no database (a dev key or a seed file, in memory).
- The admin API (`/admin/v1`, with an [OpenAPI spec](docs/admin-api.openapi.yaml)): organisations, teams, members, memberships, keys, budgets, policies, price overrides, spend and the audit log; admin keys; slugs or ids in paths; a seed file applied once. See the [admin API guide](docs/admin-api.md).
- Prometheus metrics on their own listener, `/healthz` and `/readyz`, a usage log line per request, and `server.single_port` for platforms that route one port.
- `garmr init` (a starter config), `garmr check` (validates the config, secrets and seed offline and prints the routing table), `garmr version` and `garmr keygen`.
- A container image (distroless, non-root, about 14 MB, linux/amd64 and linux/arm64), a Docker Compose stack, and static musl binaries for x86_64 and aarch64. Downloaded binaries need `chmod +x` (the release notes show it). `garmr version` in a release image names its commit.

**Tools and docs**

- [The gateway audit](docs/audit.md) (`scripts/audit/run.sh`): rerunnable against a stub provider, it measures hard-cap overshoot and recorded against true cost. [Benchmarks](docs/benchmarks.md) (`scripts/bench/run.sh`) measure the latency Garmr adds.
- Docs on the architecture, request flows, usage accounting, the data model and operations, a [glossary](docs/glossary.md), and a guide to [your first contribution](docs/first-contribution.md).

**The project**

- Apache-2.0, contributions under the DCO with no CLA, and [GOVERNANCE.md](GOVERNANCE.md)'s commitments: what stays open permanently (everything needed to enforce and audit spend, listed there), no telemetry, and the name. Single sign-on with roles and an admin UI are not planned in this project ([ADR 0008](docs/adr/0008-what-stays-open.md)).

### Deprecated

These old names are still read, with a warning, until Garmr 1.0. A file or request body that spells one name both ways is refused. See [deprecations](docs/deprecations.md).

- `GATEWAY_CONFIG`: use `GARMR_CONFIG`.
- `[upstream]`: use a `[[providers]]` entry with `slug = "anthropic"`.
- `[metrics] per_developer`: use `per_member`.
- In the seed file: `[[developers]]` and `developer = "…"`: use `[[members]]` and `member = "…"`.
- Budget scopes `developer` and `team_default_developer` (seed and admin API): use `member` and `team_default_member`.
- The policy `on_unknown_model` and its value `charge_reservation` (seed and admin API): use `on_unpriced_model` and `hold_estimate`.
- Admin API paths `/admin/v1/orgs/{id}/developers` and `/admin/v1/developers/{id}`: use `/members`. Their answers carry `Deprecation` and `Link` headers.
- The admin API body field `developer_id`: use `member_id`.

### Notes for anyone who ran an earlier build

- **Renamed output, with no alias.** The metrics label `developer` is now `member`; the refusal reasons `exhausted`, `unpriceable` and `no_price_book` are now `budget_exhausted`, `cost_not_estimable` and `provider_not_priced`; the usage log field `developer` is now `member`; budget headers and `/garmr/v1/budget` say `member/daily` where they said `developer/daily`; admin API answers and the audit log use the new names. Prometheus sees new series, so update dashboards and alerts. See [renamed with no alias](docs/deprecations.md#renamed-with-no-alias).
- **Breaking:** each `GET /admin/v1/audit` entry names who made the change as `changed_by`; the `actor` key is gone. The values are unchanged.
- **Breaking:** a remote `DATABASE_URL` without `sslmode=verify-full` is refused at startup and by `garmr check`. `verify-ca` is refused too: under Garmr's Postgres client it checks no hostname. To keep the old behaviour, set `[database] allow_insecure_tls = true` in the config file (there is no environment variable; a setup with no config file must add one, listing its `[[providers]]`). Loopback, `localhost`, a Unix socket and the Cloud SQL Auth Proxy need nothing. See [database TLS](docs/operations.md#database-tls).
- **Container:** the image sets no `GARMR_CONFIG`, so a mounted `/etc/garmr/gateway.toml` needs `-e GARMR_CONFIG=/etc/garmr/gateway.toml`, and the image's `GARMR_LISTEN_ADDR` overrides that file's `server.listen_addr`. See [container](README.md#container).
- **Accounting fixes** (none charges less than before):
  - A `/v1/messages` stream whose last `message_delta` reports no `output_tokens` is flagged `usage_uncertain` and charged at least its estimate. It used to settle unflagged at about half its cost, so a burst could pass a hard cap. The [audit](docs/audit.md) found it.
  - A `/v1/messages` stream with an event over 64 KiB that carries no usage (a large web-fetch block) now settles at its real usage, not its estimate.
  - A hard-cap reservation whose `COMMIT` gets no answer is looked up in Postgres: committed, the request goes ahead and settles; rolled back, its hold is released; unknown, the hold stays counted, since it may have committed.
  - A settlement whose writes kept timing out while Postgres answered is replayed instead of lost.

### Security

- Releases are signed with cosign (keyless) and carry SPDX SBOMs and SLSA provenance; `.github/workflows/release.yml` lists the verification commands.
- Gateway and admin keys are stored only as SHA-256 hashes. Provider keys come only from the environment or files. Logs and usage records never hold prompts, responses or keys.
- `cargo deny` gates every dependency and bans a second TLS stack (`openssl`, `native-tls`, `ring`); the crate forbids `unsafe` code.
- Read [what isn't protected yet](README.md#not-there-yet-know-these-before-deploying) before deploying: there is no header-read timeout, request-body deadline or connection cap yet, and every listener accepts cleartext HTTP/2.

[Unreleased]: https://github.com/garmrhound/garmr/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/garmrhound/garmr/releases/tag/v0.1.0
