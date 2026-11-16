# Milestone 4b hardening (from the dependency review, 2026-11-16)

*Status: done, merged into `main` on 2026-11-16 (results in the 4b plan's Progress). Approved by the maintainer on 2026-11-16, the database TLS refusal (H5) included; H5 counts only `verify-full` as verified (a review finding the maintainer confirmed).*

Source: a senior review of Garmr's dependency and build-vs-buy decisions (three lenses: architecture, the hand-written code, supply chain; plus a fact-check against crates.io, docs.rs and upstream sources). Its report is the appendix below. The maintainer approved this branch ("yes"), the database TLS refusal included. Branch `m4b/hardening` from `main` **after Task 9 is merged**, so every text uses Task 9's vocabulary (member, `on_unpriced_model`, `[[providers]]`; `tests/vocabulary.rs` enforces it). Run the full checks in CLAUDE.md's Commands before committing.

Facts checked by the orchestrator before writing this:
- `src/provider/sse.rs:114-117`: `finish_line` calls `skip_event()` for an oversized line even while `ignoring_event` is set, so `dispatch_event` emits `Frame::Skipped` for an event the parser asked to ignore. Anthropic's `RELEVANT_EVENTS` are only `message_start`, `message_delta`, `message_stop` and `error` (`anthropic/sse.rs:15-20`), so a `content_block_start` (or any other ignored event) over 64 KiB marks usage uncertain and the request settles at its estimate instead of its real usage.
- `curl --http2-prior-knowledge http://127.0.0.1:<port>/healthz` against the gateway listener answers over HTTP/2 (200). `curl --http2` (an Upgrade) stays on HTTP/1.1. So every listener accepts cleartext HTTP/2 with hyper's defaults: reqwest's `http2` feature turns on hyper-util's server-side HTTP/2, and `axum::serve` has no HTTP/1-only switch.
- `cargo deny --offline check bans` passes with `openssl`, `openssl-sys`, `native-tls` and `ring` denied: `ring` is in Cargo.lock but not in the resolved graph.
- `store::is_cleartext_remote` (`src/store/mod.rs:285-302`): local = a socket, a path host, `localhost` or a loopback IP; verified = `sslmode=verify-ca` or `verify-full`. `main.rs:707-711` only warns when it's true.
- `compose.yaml:38` uses `postgres://…@postgres:5432/garmr` (not loopback, no TLS), and `scripts/smoke-test.sh` mounts its own config over `/etc/garmr/gateway.toml` in Vertex mode. Both would be refused by H5 unless they opt out.
- Garmr's own code uses `tokio::sync` in 6 places, but `Cargo.toml` doesn't enable tokio's `sync` feature (it comes from axum and sqlx by feature unification). Other tokio uses: `main`, `select!`, `try_join!` (macros), `spawn`, `task`, `task_local!` (rt), `signal`, `time`, `test`.

## H1. SSE: an ignored event is never reported as skipped (bug, billing)

- `src/provider/sse.rs`: an oversized line inside an event the framer is ignoring is dropped silently (no `skip_event()`); `dispatch_event` then emits nothing for it. An oversized line in a relevant or unnamed event still yields `Frame::Skipped` exactly as today.
- Order matters: if the oversized line comes before the `event:` line names the event as irrelevant, keep today's behaviour (it was already being skipped, and the name arrives too late to know). Document that in a comment.
- Tests first (RED on main):
  - framer unit: `event: content_block_start` + a 200 KiB `data:` line + blank line, then a relevant event: no `Skipped`, the relevant event's `Data` arrives; the same 200 KiB line in an unnamed or relevant event still gives one `Skipped`; the line split across many chunks too.
  - `anthropic/sse.rs`: a stream `message_start` → 200 KiB `content_block_start` → `message_delta` → `message_stop` gives certain usage with the right counts (today: uncertain).
  - one integration test through the real router (wiremock SSE) on `/v1/messages`: the settled record is not `usage_uncertain` and its cost equals the priced usage, not the estimate.
- OpenAI Chat's parser keeps every event (`relevant: None`), so it isn't affected; say so in the commit body.

## H2. Say what isn't protected (docs)

- README "Not there yet": one bullet: no header-read timeout, no total deadline on reading a request body, no cap on connections or requests in flight (beyond the large-body, budget-read and admin limits already listed), and every listener also accepts cleartext HTTP/2 (prior knowledge) with hyper's default settings. Run Garmr behind a reverse proxy or load balancer that terminates TLS, enforces header and body timeouts, and limits connections. Fixed before 1.0 (an accept loop of Garmr's own; see the plan's follow-ups).
- `SECURITY.md`: the same deployment expectation, in its deployment or scope section (read it first; keep its tone).
- `docs/operations.md`: one short paragraph where deployment behind a proxy is discussed (or the security/deployment section), linking the README bullet.

## H3. tokio features say what Garmr uses

- `Cargo.toml`: tokio features `["macros", "rt-multi-thread", "net", "signal", "sync", "time"]`. Nothing else changes. `cargo +1.98 check --all-targets --locked` must still pass (the lock file doesn't change for a feature already unified; confirm `git diff Cargo.lock` is empty).

## H4. One TLS backend, enforced

- `deny.toml` `[bans]`: `deny = [{ name = "openssl" }, { name = "openssl-sys" }, { name = "native-tls" }, { name = "ring" }]`, with a comment: Garmr has one TLS stack, rustls on aws-lc-rs (reqwest and sqlx); a crate that brings OpenSSL or ring in must be a deliberate change to this list.
- `.github/workflows/release.yml:144`: the comment says "the C parts (aws-lc, ring)"; ring isn't compiled: "the C parts (aws-lc)". Validate the workflow with `actionlint` and `zizmor` (CLAUDE.md).
- CLAUDE.md "Patterns to follow", Secrets or CI bullet: one sentence on the ban.

## H5. Refuse a remote database without verified TLS (behaviour change, approved)

- A `DATABASE_URL` that reaches a non-local server without `sslmode=verify-full` is **refused at load**, with a static message that never echoes the URL: "DATABASE_URL reaches a non-local server without verified TLS: use sslmode=verify-full, or set [database] allow_insecure_tls = true". (Amended after review: `verify-ca` was listed here too; see the last bullet of this section.) Same rule, same notion of local, as `store::is_cleartext_remote` today.
- New config key `[database] allow_insecure_tls` (bool, default false). With it, Garmr starts and keeps today's warning (once, at startup). It is refused when there is no `DATABASE_URL`, matching `[database]` alone being refused.
- Where: in config validation, so `garmr check` reports it as an error (exit 1), as it does for a cleartext provider URL. If calling `store::is_cleartext_remote` from `config` would add a `config → store` import, move the rule (it needs only `sqlx::postgres::PgConnectOptions`) to a small function next to `[database]` validation and have `main.rs` use it; don't add a new cycle.
- No environment-variable opt-out. Decided by the maintainer on 2026-11-16: "env variable will only be required for ephemeral one". Configuration from the environment alone is for ephemeral mode, which has no database, so this rule never applies there. A durable deployment configures `[database]` in a file. Today durable mode also starts from `DATABASE_URL` with no file; such a setup reaching a remote server without verified TLS must add a file with the opt-out. Say so in the docs and in the refusal's CHANGELOG entry.
- Opt-outs the repo itself needs:
  - `config/gateway.compose.toml` `[database]`: `allow_insecure_tls = true`, commented (the compose network is private and the bundled Postgres has no TLS; never copy this to production).
  - `scripts/smoke-test.sh`'s generated Vertex config (it replaces `gateway.compose.toml`): the same `[database]` line. Check every config the script writes. `bash -n` it; the orchestrator runs it live afterwards.
  - Check `scripts/bench/run.sh`, `scripts/live-openai-compatible.sh`, `tests/stub_upstream`, `tests/ephemeral.rs` and CI: they use `127.0.0.1` (loopback), so they need nothing; confirm.
- Tests first: config table tests (loopback, `localhost`, `::1`, a socket path, `verify-full` → fine; a remote host with no sslmode, `prefer`, `require`, `verify-ca`, `disable` → refused; each with `allow_insecure_tls = true` → fine; `allow_insecure_tls` with no database → refused); the message contains no part of the URL (use a URL with a recognisable password and host and assert neither appears); `garmr check` reports it (`src/cli/check_tests.rs`); `tests/example_config.rs` still parses the compose and example configs.
- Docs: README config table row for `database.allow_insecure_tls`; `docs/operations.md`'s database/TLS text; `config/gateway.example.toml` a commented `# allow_insecure_tls = false` line under `[database]` if that table appears there; `CHANGELOG.md` (create the Unreleased section if missing): "Breaking: a remote DATABASE_URL without sslmode=verify-full is now refused; set [database] allow_insecure_tls = true to keep the old behaviour".
- CLAUDE.md `config` row: `[database] allow_insecure_tls`; the `store` row: the rule moved or is shared.
- Amended after review (fix pass, 2026-11-16): only `verify-full` counts as verified. Under sqlx 0.9 with rustls, `verify-ca` validates the chain against the bundled public roots as well as `sslrootcert` and skips the hostname check, so any publicly trusted certificate passes it and the on-path attacker H5 exists to stop is not stopped; the plan had copied the old `store::is_cleartext_remote` rule without checking sqlx's semantics. A URL sqlx can't read is refused (static text, even with the opt-out) instead of passing the rule, the verdict is computed once at load (`DatabaseConfig::is_cleartext_remote` reads it back), `DatabaseConfig` and its validation moved to `config/database.rs`, and `logging::log_filter` pins sqlx's URL-parse warning off because it logs the value of every connect parameter it doesn't know.

## H7. The audit's `actor` field becomes `changed_by` (vocabulary, decided 2026-11-16)

- Why: the author keeps "actor" for the request's actor type (person, agent, agent_for_person, app_for_person; milestone 6a, PRD Identity) and RFC 8693's `act` chain. The admin caller recorded on each audit row is renamed in output to `changed_by`, beside the `created_by` the API already returns. Output only, like Task 9's renames: no input takes it, so no alias.
- `GET /admin/v1/audit`: the `actor` key becomes `changed_by` in every entry (through the audit view Task 9 added, `admin_api::views`); the values (`seed`, `bootstrap-admin`, `admin-key:<name>`) are unchanged. Storage keeps `admin_audit.actor` and the `garmr_actor` domain (migrations are never edited).
- Rust: rename `admin_api::Actor` (and `ADMIN_ACTOR`, `SEED_ACTOR`, the `actor` fields in `admin` and `admin::queries`) to an admin-caller name such as `AdminCaller`, so milestone 6a's actor type has the word to itself. Keep the change mechanical.
- Docs and spec: `docs/admin-api.openapi.yaml` (the audit entry's `required` list and property, and `created_by`'s description "The actor that issued it"), `docs/admin-api.md` (the audit paragraph and its `jq` example), `docs/deprecations.md` (renamed with no alias), `docs/glossary.md` if it lists the term, CLAUDE.md's `admin` and `admin_api` rows.
- Tests first: the audit response has `changed_by` and no `actor` key (extend Task 9's audit output scan); the OpenAPI spec test; `tests/admin/**` service tests stay untouched (storage is unchanged).

## H6. Cleartext HTTP/2: documented now, fixed with the accept loop

- Not changed in this branch: `axum::serve` can't turn HTTP/2 off, and the fix belongs with the header-read timeout (Garmr's own accept loop on hyper-util with a `TokioTimer`), a before-1.0 follow-up. H2 documents it.

## Review follow-ups to record in `.claude/plans/ai-gateway-m4b-first-run.plan.md` (orchestrator, at Task 9's wrap-up)

Before 1.0:
- Garmr's own accept loop (hyper-util `auto::Builder`, `TokioTimer`, `header_read_timeout`; HTTP/2 decided explicitly: off, or on with settings), replacing `axum::serve` (`main.rs`), keeping graceful shutdown and single-port mode.
- A total deadline on reading a request body (`proxy/mod.rs`, `chat.rs`), 408 with a new `ReasonCode`; not tower-http's `RequestBodyTimeoutLayer` (it times gaps between frames, so a slow drip beats it).
- A gateway in-flight cap: `try_acquire`, the permit held until the response body ends (as `large_body.rs` does), a retryable 503 when full. Not `ConcurrencyLimitLayer` (it queues, counts per route, and frees at headers).
- A catch-panic layer that renders `GatewayError` in the route's shape.
- Metrics histogram (`metrics/registry.rs:463-481`, `exposition.rs:90`): `+Inf` and `_count` from one pass over every bucket, the overflow bucket included.
- Fuzz or property tests: the SSE framer (same frames however the bytes are chunked), both facts parsers, `ChatRewrite::apply`.
- CLI (`cli.rs:121-123`): `--opt=value`, `<cmd> --help` exits 0, refuse option values starting with `-`; delete the duplicate `print_stdout` (`main.rs:73`).
- One bearer-token parser: `auth.rs:116-123` trims, the admin and metrics parsers don't.
- Document the two trust stores (providers: the OS store; Postgres: bundled webpki-roots).
- `cargo auditable build` for release binaries and a weekly advisory check, so the image SBOM lists the Rust crates.
- A build-vs-buy ADR replacing the "domain logic ours, plumbing a crate" rule of thumb (caps and timeouts needed Garmr's own code; say what decides crypto and parsers).
- `src/config.rs` is 1,017 lines after Task 9 stage 1a (982 before): move the alias plumbing or `validate_metrics` into `config/`.

When triggered:
- CLI → `lexopt` when a command first takes a positional argument plus more than one flag (milestone 5c `garmr callout test <url>`) or nested subcommands (milestone 11).
- Metrics → `prometheus-client` when exemplars, OTel metrics (milestone 9) or native histograms are needed.
- Milestone 8: Bedrock streams AWS event-stream (binary), not SSE: a decoder with the same size cap and `Skipped` signal; translated routes need a transforming body separate from `MeteredBody`; SigV4 via the `aws-sigv4` crate; GCP tokens via `jsonwebtoken` (aws-lc-rs backend) over the existing reqwest client; `upstream.rs`'s fixed auth header becomes a per-request hook.
- Milestone 5 crate split: `anyhow` stays in the binary crate; cargo-deny `wrappers` keep sqlx in garmr-store and reqwest out of garmr-kernel.
- Milestone 17: decide policy proxy (serde envelopes plus `SseFramer`) or aggregator (`rmcp` behind a feature flag) first; `jsonrpsee` is dropped from the options.

## Appendix: the review (2026-11-16)

Kept as written, with one finding dismissed: its "Task 9 `alias_route`" item assumed a URI rewrite after routing; Task 9 registers the old paths in the route table as their own routes, so it does not apply.

### Verdict

Keep every decision. None needs reversing. cargo-deny passes, and there is one TLS backend, aws-lc-rs: `ring` appears in Cargo.lock but is never compiled. The hand-written parts are small and tested, and no crate does what they do. Four problems remain:
- The SSE framer overcharges web-tool streams with events over 64 KiB.
- The server has no header-read or body timeouts, and the README doesn't say so. The assistant said it did.
- The planned tower layers can't fix the timeouts.
- D8's rule, as worded, would have chosen those layers.

### Decisions

| Decision | Verdict | Why | Action | When |
|---|---|---|---|---|
| D1 crates | Keep | One HTTP stack, one crypto provider | Add tokio `sync`, deny bans, refuse unverified DB TLS, build the SBOM from the binary | Now / 1.0 |
| D1 profile | Keep | Drop guards and `catch_unwind` sinks need unwind | Catch-panic layer, `unwrap_used` and `expect_used` lints | 1.0 |
| D2 CLI | Keep | 6 commands; clap would add about 10 crates | Fix the small usability flaws (a developer-experience product) | 1.0 |
| D3 metrics | Keep | You'd write the cardinality cap anyway | Fix the histogram race, add `promtool` | 1.0 |
| D4 SSE | Keep, fix bug | No SSE crate caps event size (fact-checked) | Never report an ignored event as `Skipped` | Now |
| D5 middleware | Keep own code; replace the hardening plan | No layer runs before headers are read | Own accept loop, body deadline, semaphore | README now, fix 1.0 |
| D6 money | Keep | Exact, checked i128 | None | — |
| D7 MCP | Defer; drop jsonrpsee | It is a transport framework, wrong for a man in the middle | Decide proxy or aggregator first | M17 |
| D8 rule | Reword | Caps and timeouts needed own code; the rule says nothing on crypto | Build-vs-buy ADR | 1.0 |

### Change now

1. **SSE overcharge, `src/provider/sse.rs:114-117`.** I checked this one in the code. An oversized line inside an event already marked ignored still calls `skip_event()`. `dispatch_event` (168-175) then emits `Skipped`, `anthropic/sse.rs:132` marks usage uncertain, and the request is charged its estimate. A web_fetch or web_search `content_block_start` over 64 KiB triggers this.
   - Fix: drop the line silently when `ignoring_event` is set.
   - Test: a 200 KiB `content_block_start`. The existing oversized tests (`anthropic/sse.rs:373, 389`) only use unnamed events.
   - Confirm the event sizes on one live web_fetch stream.
   - Reviewers split on timing. Now: it changes billed amounts, and the fix is three lines.
2. **`README.md:243-270`**: add "no header-read or body timeouts, no connection cap: run behind a proxy that enforces them". Say the same in SECURITY.md.
3. **`Cargo.toml:24`**: add `sync` to tokio. Garmr uses its Semaphore, mpsc, Notify and watch, and builds today only because axum and sqlx enable the feature.
4. **`deny.toml [bans]`**: deny `openssl-sys`, `openssl`, `native-tls` and `ring`. This guards the single-TLS-backend rule when M6 and M8 add auth crates. Also fix the stale "ring" comment at `release.yml:144`.
5. **Task 9 `alias_route`**: middleware added with `Router::layer` runs after routing, so a URI rewrite there won't change which route matches. Add the aliases to the route table instead (marked deprecated in the OpenAPI file), or wrap the whole Router. I didn't check this: the task isn't on main.

### Before 1.0

- Replace `axum::serve` (`main.rs:617-627`) with hyper-util's `auto::Builder`, a `TokioTimer` and `header_read_timeout`. Decide on HTTP/2 explicitly.
- Put a total deadline on reading the request body (`proxy/mod.rs:77`, `chat.rs:47`): 408 with a new ReasonCode. Not `RequestBodyTimeoutLayer`: it times the gap between frames, so a slow drip beats it.
- Add a gateway in-flight cap: `try_acquire`, with the permit kept until the response body ends (as `large_body.rs` does), and a retryable 503 when full.
- Add a catch-panic layer that renders `GatewayError`.
- Histogram (`metrics/registry.rs:463-481`, `exposition.rs:90`): compute `+Inf` and `_count` in one pass over every bucket, the overflow bucket included.
- Fuzz or property tests for the SSE framer (same frames however the stream is split into chunks), both facts parsers and `ChatRewrite::apply`.
- CLI (`cli.rs:121-123`): accept `--opt=value`, let `<cmd> --help` exit 0, and refuse option values that start with `-`. Delete the duplicate `print_stdout` (`main.rs:73`).
- Use one bearer-token parser: `auth.rs:116-123` trims the token, but the admin and metrics parsers don't.
- Document the two trust stores: providers use the OS store, Postgres uses the bundled webpki-roots.

### When triggered

- **CLI → lexopt**: when a command first takes a positional argument plus more than one flag (M5c, `garmr callout test <url>`), or nested subcommands (M11).
- **Metrics → prometheus-client**: when you need exemplars, OTel metrics (M9) or native histograms.
- **SSE, at M8**: Bedrock streams a binary event format, not SSE, so it needs a decoder with the same size cap and `Skipped` signal. Translated routes need a body type that transforms, separate from `MeteredBody`.
- **M8 provider auth**: sign with the `aws-sigv4` crate. Mint GCP tokens with `jsonwebtoken` (aws-lc-rs backend) over the existing reqwest client. `upstream.rs:36`'s fixed auth header becomes a per-request hook.
- **M5 crate split**: keep `anyhow` in the binary crate. Use cargo-deny `wrappers` to keep sqlx in garmr-store and reqwest out of garmr-kernel.
- **M17**: a policy proxy needs only small serde envelope structs plus `SseFramer`. An aggregating gateway uses rmcp, behind a feature flag.

### Corrections to what the assistant said

| Claim | Correction | Source |
|---|---|---|
| The missing timeouts and cap are listed in README "Not there yet" | Not listed. They appear only in the m1 and m2a plans. | README.md:243-270 |
| They will be added with tower-http timeout layers and `ConcurrencyLimitLayer` | `axum::serve` sets no timer, so hyper's 30 s header timeout never applies, and no layer runs that early. `ConcurrencyLimitLayer` queues instead of refusing, counts each route separately, and frees its slot when headers are sent, not when a stream ends. tower is only a dev-dependency today. | hyper 1.12 `time.rs:75-79`; axum 0.8.9 `serve/mod.rs:391-395` |
| The SSE framer makes "no copies" and "filters without copying" | Bytes are copied into `line` and `data`. What's true is that it doesn't allocate per event. Ignored events are still buffered. | sse.rs:102-112, 150-160 |
| rmcp has "SSE transports" and sessions | SSE is only how Streamable HTTP streams responses. The legacy HTTP+SSE transport is unsupported, and sessions exist only for protocol versions before 2026-07-28. | rust-sdk README |
| prometheus-client with no default features is "about 3 crates" | It has no default features to turn off. It has 4 direct dependencies, 3 of them new to Garmr. | crates.io |
| `anyhow` is used at the top level and in tests only | Also in `cli/check.rs:16,78,122` and `cli/init.rs:77`. | source |

### Missed

1. **Database TLS fails open.** `main.rs:707-711` only warns about an unverified remote `DATABASE_URL`, while an unencrypted provider URL is refused. An attacker on the network path can strip TLS and ask for the password. Refuse it, with an `allow_insecure_tls` opt-out.
2. **The image SBOM lists no Rust crates.** The binary is stripped and not built with cargo-auditable, so image scanners miss aws-lc CVEs, and updating the base image never patches it. Fix: `cargo auditable build` plus a weekly advisory check.
3. **Clients can probably speak cleartext HTTP/2 to all three listeners** (likely, not tested). reqwest's `http2` turns on hyper-util's `http2` and `server` features, which gives an HTTP/2 server with no settings. Check with `curl --http2-prior-knowledge`.
4. **There are no fuzz or property tests**, though D4 and D8 make Garmr the author of parsers that read untrusted input.
5. **None of the decisions plans for M8**, the biggest dependency change ahead: SigV4, Bedrock's stream format, GCP tokens and translation.
