# Plan: Milestone 1 — Anthropic passthrough

**Source PRD**: `.claude/prds/ai-gateway.prd.md`
**Selected Milestone**: 1. Anthropic passthrough
**Complexity**: Medium (small in features, but it is the first Rust code and sets every pattern)

## Summary
A developer calls Claude through the gateway using a gateway-issued key, with or without streaming. The gateway works out which developer, team and organisation the key belongs to. It then replaces the key with the real Anthropic key and forwards the request. After each request it logs a structured usage record: who, which model, and how many tokens of each kind. Budgets, costs and the OpenAI-compatible format come in later milestones. This milestone builds the pieces they plug into.

## Scope of this milestone
**In**
- `POST /v1/messages`: Anthropic's native Messages API, streaming and non-streaming.
- Gateway keys, defined in a config file, each linked to a developer, team and organisation.
- One usage log line per request.
- `GET /healthz`.
- Project tooling: fmt, clippy, tests, coverage, and a dependency/CVE audit.

**Out (later milestones)**
- Budgets and cost: M2.
- Response headers showing remaining budget: M3.
- Running several containers with shared budgets: M4. (A single container image is in scope here, as Task 10.)
- The OpenAI-compatible `/v1/chat/completions` endpoint. Proposed as a **new milestone between M3 and M4**. Translating streaming responses between the two formats is a sizeable job of its own.
- Other Anthropic endpoints, such as `/v1/models` and `/v1/messages/count_tokens`: they return 404 for now.

## Key decisions
| Decision | Choice | Why |
|---|---|---|
| Crate layout | One binary crate with a library inside (`src/lib.rs` + `src/main.rs`) | KISS. Split into a workspace only when the pricing API or other services need shared code. |
| Async runtime / HTTP server | `tokio` + `axum` | The standard Rust stack. Small, fast, and well documented for learning. |
| Upstream HTTP client | `reqwest` (rustls, streaming) | Simple API. It streams the response body, which SSE passthrough needs. |
| Serialization | `serde`, `serde_json` | Standard. |
| Config | A TOML file plus environment variables for secrets | Config-as-files per the PRD. The Anthropic key comes only from the environment. |
| Errors | `thiserror` enum mapped to Anthropic's error JSON shape | SDK clients keep working, because errors look like Anthropic errors. |
| Logging | `tracing` + `tracing-subscriber` with JSON output | Structured usage logs; container log collectors ingest JSON. |
| Key storage | Keys stored only as SHA-256 hashes, indexed in a hash map | A leaked config file doesn't leak usable keys; lookup is O(1). |
| Key lookup | A `KeyStore` trait with a config-file implementation | M2 and M4 swap in the cache-plus-API store without touching the proxy. |
| Auth headers accepted | `Authorization: Bearer <key>` **and** `x-api-key: <key>` | The PRD says the Authorization header, but Anthropic's SDKs send `x-api-key`. Accepting both lets existing clients just change the base URL. |
| Tests | `cargo test`, `tokio::test`, `wiremock` as a fake Anthropic API | Integration tests never call the real API. |
| Supply chain | `cargo-deny` (advisories, licenses, sources) | This answers the LiteLLM "CVE tax" from day one. |

Crate versions are pinned when added with `cargo add`. This plan doesn't guess them.

## Patterns to Mirror
| Category | Source | Pattern |
|---|---|---|
| Naming | — | **None. This is a greenfield repo.** Use standard Rust conventions: `snake_case` modules and functions, `PascalCase` types. One module per responsibility. |
| Errors | — | None yet. Set here: a single `GatewayError` enum (`thiserror`) implementing axum's `IntoResponse`. It returns `{"type":"error","error":{"type":"…","message":"…"}}`. No `unwrap()` outside tests. |
| Logging | — | None yet. Set here: `tracing` spans per request with a `request_id`. Usage is logged as one event with target `usage`. |
| Data access | — | None yet. Set here: storage behind traits (`KeyStore`), with concrete implementations injected through axum `State`. |
| Tests | — | None yet. Set here: unit tests in `#[cfg(test)] mod tests` beside the code. Integration tests in `tests/` start the real router against a `wiremock` fake Anthropic API. Tests follow the AAA pattern (arrange, act, assert). |

## Files to Change
| File | Action | Why |
|---|---|---|
| `Cargo.toml` | CREATE | Crate metadata and dependencies |
| `rust-toolchain.toml` | CREATE | Pin the stable channel so builds are reproducible |
| `.gitignore` | CREATE | `target/`, local config |
| `deny.toml` | CREATE | Advisory, license and source policy |
| `config/gateway.example.toml` | CREATE | Example config with hashed keys |
| `src/main.rs` | CREATE | Load config, initialise tracing, start the server |
| `src/lib.rs` | CREATE | `build_app(config) -> Router`, which tests use |
| `src/config.rs` | CREATE | Config types, loading and validation |
| `src/identity.rs` | CREATE | `Identity {org, team, developer, key_id}` and the `KeyStore` trait with its config-backed implementation |
| `src/auth.rs` | CREATE | Read the key from the request headers and resolve it to an `Identity` |
| `src/proxy.rs` | CREATE | Forward the request to Anthropic: swap the auth header, pass through version/beta headers, stream the body |
| `src/usage.rs` | CREATE | `Usage` type; extract usage from JSON and from SSE events; emit the log record |
| `src/error.rs` | CREATE | `GatewayError` and its conversion to an HTTP response |
| `tests/passthrough.rs` | CREATE | End-to-end tests against the fake Anthropic API |
| `README.md` | CREATE | What the project is, how to run it, config example |
| `Dockerfile`, `.dockerignore` | CREATE | Minimal non-root runtime image (Task 10) |
| `.claude/prds/ai-gateway.prd.md` | UPDATE | Mark M1 in-progress; add the OpenAI-compatible milestone |

## Tasks
Each task is test-first: write the failing test, make it pass, then clean up.

### Task 1: Scaffold the project and tooling
- **Action**: `cargo init --name garmr` (originally `aigateway`, renamed after Task 2); add `rust-toolchain.toml`, `.gitignore` and `deny.toml`; add the dependencies; create an empty `build_app()` and a `/healthz` route.
- **Mirror**: Standard Cargo layout.
- **Validate**: `cargo fmt --check && cargo clippy --all-targets -- -D warnings && cargo test && cargo deny check`. A test confirms `/healthz` returns 200.

### Task 2: Config loading
- **Action**: Read a TOML file holding the listen address, upstream base URL, timeouts, and keys (`key_sha256`, `developer`, `team`, `org`). Read `ANTHROPIC_API_KEY` from the environment. Fail at startup with a clear message on bad config, a missing key, or duplicate key hashes.
- **Mirror**: `GatewayError` / a dedicated `ConfigError`.
- **Validate**: Unit tests cover a valid config, a missing env var, a malformed hash, and duplicates.

### Task 3: Identity and `KeyStore`
- **Action**: The `KeyStore` trait has an async `resolve(&self, presented_key) -> Option<Identity>`. The config-backed implementation builds a `HashMap<[u8; 32], Identity>` keyed by SHA-256 hash at startup. Each request hashes the presented key once and does a single map lookup, which is O(1) whatever the number of keys. Looking up by hash leaks no usable timing information about the key itself, which is the same approach GitHub and Stripe use for API tokens, so no constant-time scan is needed.
- **Mirror**: Trait plus injected implementation, so M2/M4 can swap stores.
- **Validate**: Unit tests cover a known key, an unknown key, and an empty key.

### Task 4: Auth extraction
- **Action**: Accept `Authorization: Bearer` or `x-api-key`. If neither is present, return 401 `authentication_error`; an unknown key also returns 401. Put the resolved `Identity` into the request extensions.
- **Validate**: Unit tests cover both header styles, missing, malformed and unknown keys. The error body has Anthropic's shape.

### Task 5: Non-streaming proxy
- **Action**: `POST /v1/messages` forwards the body unchanged. It removes the client's auth headers and sets `x-api-key` to the real Anthropic key. It passes through `anthropic-version` and `anthropic-beta` unchanged, and returns the upstream status, headers and body. If Anthropic can't be reached, it returns 502 `api_error`. On timeout it returns 504.
- **Validate**: Integration test with wiremock. The upstream receives the real key, never the gateway key. The response matches what upstream sent. Upstream 4xx/5xx errors are passed through unchanged.
- **Security acceptance criteria** (from the security review of Tasks 3–4):
  - Disable redirects (`reqwest::redirect::Policy::none()`). reqwest strips `Authorization` on cross-origin redirects but not `x-api-key`, so the real Anthropic key could follow a redirect to another host.
  - Build upstream headers from an **allowlist**: `content-type`, `accept`, `anthropic-version`, `anthropic-beta`. Never forward `Authorization`, `x-api-key`, `Proxy-Authorization`, `Cookie`, `Host`, `Forwarded`, `X-Forwarded-*` or hop-by-hop headers.
  - Set the real key with `set_sensitive(true)`.
  - Map upstream **401/403 to 502 `api_error`**. Otherwise clients think their gateway key is bad when the operator's Anthropic key is the problem.
  - Build the upstream URL by joining a fixed path onto `base_url`, never from client input. Warn at startup if `base_url` is plain `http` to a non-loopback host.

### Task 6: Usage extraction
- **Action**: Parse `usage` from the JSON response: `input_tokens`, `output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens`. For SSE, write an incremental parser. `message_start` carries the input and cache tokens, and `message_delta` carries the cumulative `output_tokens`. Events can be split across network chunks, so the parser must handle that.
- **Validate**: Unit tests use recorded SSE fixtures, including events split at awkward byte boundaries, a stream with no usage, and an `error` event mid-stream.

### Task 7: Streaming proxy
- **Action**: When `"stream": true`, pass SSE bytes to the client **as they arrive**, with no buffering. A copy of each chunk goes through the usage parser. When the stream ends or the client disconnects, record the usage seen so far.
- **Validate**: Integration test. The client receives the same bytes as upstream sent. The usage record is correct. If the client drops mid-stream, partial usage is still logged.

### Task 8: Usage log record
- **Action**: After each request, emit one `tracing` event (target `usage`) with these fields: `request_id`, `org`, `team`, `developer`, `key_id`, `model`, the four token counts, `status`, `latency_ms`, `stream`. The record never contains prompt content or keys.
- **Validate**: A test captures logs with a test subscriber and checks the fields are present and the forbidden fields are absent.

### Task 9: Key generation, README and example config
- **Action**:
  - Add a `garmr keygen` subcommand. It prints a new key, `sk-garmr-` followed by 32 CSPRNG bytes (256 bits), together with its SHA-256 hash to paste into the config.
  - Document that hand-made keys are unsupported. The SHA-256 storage is only safe because keys are high-entropy.
  - Explain how to run the gateway locally and point the Anthropic SDK or curl at it.
  - Document TLS termination. The gateway speaks plain HTTP, so it should bind to loopback or sit behind TLS.
- **Validate**: Follow the README by hand against the real Anthropic API once, as a manual smoke test.

### Task 10: Container image
- **Action**: A multi-stage `Dockerfile`: build the release binary, then copy it into a minimal runtime image that has CA certificates and runs as a non-root user. Config is mounted as a file; `ANTHROPIC_API_KEY` is passed as an environment variable. Add a `.dockerignore`.
- **Validate**:
  - `docker build` succeeds.
  - `docker run` serves `/healthz`.
  - One real streaming call to Anthropic works from inside the container, which proves TLS works.
  - `docker stop` exits cleanly within the drain timeout.
  - Image size is recorded as a baseline for the PRD metric.

## Validation
```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
# main.rs is startup/shutdown wiring only, covered by the Task 9 smoke test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check                       # requires: cargo install cargo-deny
```

## Risks
| Risk | Likelihood | Mitigation |
|---|---|---|
| SSE events split across chunks break usage parsing | High | Incremental parser with byte-boundary fixture tests (Task 6) |
| Client disconnect loses usage, so budgets later under-count | Medium | Log partial usage when the stream is dropped (Task 7). M2 must treat this as spend. |
| Gateway key leaks upstream, or the real key leaks to the client | Low | Explicit header-stripping tests (Task 5) |
| Buffering adds latency or breaks streaming | Medium | Stream bytes straight through; test that chunks arrive incrementally |
| Rust learning curve on async/streams (Task 7) | High | Do the non-streaming path first; Task 7 is the hardest task, so allow extra time |
| Anthropic API changes its usage fields | Low | Parse with optional fields; unknown fields are ignored |

## Review follow-ups (from /rust-review after Tasks 1–2)
Fixed:
- SIGTERM handling with an 8s bounded drain (HIGH).
- `GatewayError` carries only static text, with an `Internal` variant for anything else.
- API key trimmed; zero timeouts rejected, as is a connect timeout longer than the request timeout.
- Identity labels with surrounding whitespace rejected.
- `base_url` stored as `Url` and never echoed in errors.
- `ConfigError` exposes causes via `source()` instead of repeating them in messages; `anyhow` context in `main`.
- `rust-version` and release profile set.
- `Secret` loses `PartialEq`.

Deferred to the task where they belong:
- **Task 5**: set `DefaultBodyLimit` explicitly, since image requests exceed axum's 2 MB default. Mark the upstream key header `set_sensitive(true)`.
- **Task 7**: log usage of streams cut off by the shutdown drain or a client disconnect.
- **Task 8**: put `request_id` in error bodies, as Anthropic's errors carry it.
- **M1 close**: run `cargo machete` to catch unused dependencies.
- **Task 10 (container)**: TLS: confirm the reqwest 0.13 `rustls` default (aws-lc-rs plus the platform verifier) builds in the image and has CA certificates.
- **Later, platform-specific (not planned)**: `PORT` env override for the listen address (Cloud Run); map tracing `level` to Cloud Logging `severity`.

## Review follow-ups (from /rust-review + security review after Tasks 3–4)
Fixed:
- `KeyStore::resolve` returns `Result<Option<Arc<Identity>>, KeyStoreError>`, so a store outage gives 503 `AuthUnavailable`, not a misleading 401.
- `Identity` is shared as `Arc` so cached stores don't clone strings per request.
- Repeated `Authorization`/`x-api-key` headers are rejected (400).
- Keys must start with `sk-garmr-` and be at most 256 bytes, checked before hashing.
- Credential headers are marked sensitive after auth.
- Strict rules are documented and pinned by tests: a malformed header never falls back to the other one, and a tab separator is rejected.
- Trait and error docs added; test helpers simplified.

Deferred:
- **Task 8**: log 401s at `warn` with the peer IP (needs `ConnectInfo`), sampled or rate-limited.
- **Later (post-M1)**: per-IP throttling of 401s, which with 256-bit keys is about DoS and log noise rather than guessing. Key revocation and expiry come with the M2 store. Optional HMAC pepper for stored hashes. Redact key hashes from `Config`'s `Debug` output if config is ever logged.

## Review follow-ups (from /rust-review + security review after Task 5)
Both reviews approved, with no CRITICAL or HIGH findings. All six Task 5 security criteria were verified and tested.

Fixed:
- An oversized body (over 32 MB) gets an Anthropic-shaped 413 `request_too_large`, never reaches upstream, and is tested.
- `messages_url` has no silent fallback. A `base_url` with a query or fragment fails at startup.
- reqwest errors are logged `without_url()`, because the base URL may carry credentials.
- The client ignores `HTTP(S)_PROXY` (`no_proxy()`), so an env proxy never sees the key. `User-Agent` is set to `garmr/<version>`.
- `content-encoding` is returned with the body it describes.
- The 403 to 502 trade-off is documented in the code.
- New tests: 405 on `GET /v1/messages`, and an unknown gateway key never reaches upstream.
- Deviation from the plan: the response body is **streamed** through rather than buffered, so SSE already passes through, and Task 7 adds only the usage tap.

Deferred:
- **Task 7**: `request_timeout` is a total deadline that includes the body, so it would cut long SSE streams. Use a per-chunk idle (`read_timeout`) or per-request timeout for streams, and log mid-stream failures in the tap. Until Tasks 6–7 land, `stream: true` traffic passes through unmetered. That is acceptable before budgets exist (M2).
- **Task 7**: test incremental chunk delivery with a raw `TcpListener` upstream. wiremock can't do this.
- **Task 10 / M1 hardening**: a request-body read timeout, a header-read timeout, and a concurrency cap. Each request buffers up to 32 MB, so N slow callers mean N x 32 MB. Likely tower-http `RequestBodyTimeoutLayer` plus `ConcurrencyLimitLayer`.
- **M2 (budgets)**: an operator allowlist for `anthropic-beta`, since betas can change pricing. Decide whether upstream billing errors ("credit balance too low") should reach clients. Decide whether to keep returning the shared `anthropic-ratelimit-*` headers once per-key limits exist.

## Review follow-ups (from /rust-review + security review after Task 6)
Both reviews approved with no CRITICAL findings. The security review raised two HIGH under-counting risks, both fixed.

Fixed:
- All SSE line endings are accepted: `\n`, `\r\n` and bare `\r`, including a `\r\n` split across chunks. A leading BOM is stripped. (HIGH)
- Counts are read leniently, so one bad field (a string, or a float such as `5.0`) no longer drops the whole event. Bad values set `usage_uncertain`. (HIGH)
- Counts are monotonic: each field keeps its maximum, so a repeated `message_start` or a smaller delta can't erase tokens. Counts are never summed.
- The memory cap is lowered to 64 KiB per line or event. Oversized or unparsable events set `usage_uncertain`, so they are never silently billed at zero.
- Events named as irrelevant (`event: content_block_delta`, `ping`, …) are skipped without being copied or parsed. Line and data buffers are reused.
- `finish(self) -> StreamSummary { usage, outcome: Completed | Errored | Truncated, usage_uncertain }` is consuming, so it can't log twice, and it counts a final event that arrives with no trailing blank line.
- `Usage` derives `Serialize` for Task 8. `#[must_use]` and field docs added.
- Tests: every split point and one-byte chunks for LF, CRLF and CR; oversized events spanning chunks, and multi-line ones; multi-line data; cumulative deltas; counts never going down; a delta without a start; invalid counts.

Deferred:
- **Task 7**:
  - Choose the parser from the upstream `Content-Type` (`text/event-stream` versus JSON), never from the client's `stream` field or `Accept` header.
  - Cap the buffered non-stream body used for JSON usage (around 8 MiB, logging usage as `None` beyond that). Parse JSON usage only on 2xx responses.
  - Pin "no decompression" with a test, or force `Accept-Encoding: identity` upstream. A gzip body would make usage `None`.
  - On client disconnect, decide whether to keep draining upstream so final usage is seen, or cancel and accept a Truncated outcome.
- **Task 8**: log `outcome` and `usage_uncertain` with each record, and warn on uncertain usage.
- **M2 (budgets)**:
  - Fail closed when usage is `None` or uncertain on a 2xx response: reserve from `max_tokens` or an estimate.
  - Add `Usage::total()` with saturating arithmetic, and flag counts above the model's context size.
  - Bill truncated streams conservatively.
  - Cache TTL breakdown (`cache_creation.ephemeral_5m/1h_input_tokens`) and `server_tool_use` are not parsed yet. Pricing differs by TTL.

## Review follow-ups (from /rust-review + security review after Task 7)
Both reviews approved with no CRITICAL findings. Their HIGH items are design work for Task 8 and M2, recorded below.

Fixed:
- `UsageReport.body_end` (`Complete | UpstreamFailed | ClientGone`) separates upstream failures from client disconnects. Previously both were `Truncated`.
- Upstream body errors are logged with `Debug`, so the cause chain shows.
- `streamed` renamed to `stream`, matching the Task 8 record. Imports tidied.

Decisions:
- **Timeouts.** `upstream.request_timeout_secs` is renamed to `read_timeout_secs` and is now an idle timeout (reqwest `read_timeout`). It covers connect, time to first byte and every gap between chunks, so long streams that keep sending are never cut.
- **Client disconnect: cancel, don't drain.** Dropping the body cancels upstream, and the report is `ClientGone` with the usage seen so far. M2 bills a reservation (input estimate plus `max_tokens`) whenever usage is `None`, uncertain or truncated, instead of draining upstream for a client that has gone.

Deferred:
- **Task 8 (HIGH, design)**: exactly one record per request needs a **per-request guard** created by a middleware before auth or the upstream call. It holds `request_id`, the identity (once known), `start: Instant` and the client-facing status. `messages` moves the guard into `MeteredBody` once upstream headers arrive. Otherwise the guard's `Drop` emits the record. This covers auth 401s, body rejections, unreachable upstream, 401/403→502, and a client that disconnects before upstream headers. Keep both statuses (client-facing and upstream). Compute latency at report time. Take `model` from the request (marked as client-supplied) and from the response `message_start` where available. Sinks must never block or panic, because they run in `Drop`.
- **Task 8**: usage records must not vanish under `RUST_LOG=warn`. Write them at a level or through a layer that operator log filters don't drop, and flush on shutdown.
- **Task 10 hardening**:
  - A slow-reading client holds an upstream connection (the idle timeout only runs while polled). Add a client-side idle or write timeout, a total stream ceiling, `ConcurrencyLimitLayer`, and request-body and header-read timeouts.
  - Worst-case memory is about 48 MiB per request (32 MiB request plus up to 16 MiB JSON meter).
- **M2**: reserve-then-settle billing, charging the reservation for uncertain or truncated usage (fail closed). Confirm Anthropic doesn't bill 5xx or 529.

## Review follow-ups (from /rust-review + security review after Task 8)
Both reviews approved, with no CRITICAL findings. Both flagged the same uncertainty rule (HIGH and MEDIUM), which is fixed.

Built differently from the Task 7 suggestion:
- There is no middleware or shared `Mutex`. The handler owns a `UsageRecorder` guard (an `Option<Draft>` with a `Drop` impl) that writes exactly one record. `fail()` writes it on error. On success the guard moves into `MeteredBody`, which writes it when the body ends or is dropped. `Drop` writes it when the client leaves before any response, or on a panic.
- Unauthenticated requests get **no usage record**, because spend is attributed to identities. They get a throttled `warn` line with the peer IP instead.
- The request ID goes in an `x-garmr-request-id` header on every response, and in a tracing span. It is **not** added to JSON error bodies (a decision that replaces the Task 8 note after Tasks 1–2).

Fixed after review:
- Uncertainty is explicit: `fail(error, upstream_status, usage_uncertain)`. A send error counts as uncertain unless the connection was never made (`!is_connect()`). A reset after delivery was previously certain and is now uncertain; a connect timeout is no longer uncertain. Tested with a fake upstream that closes after reading the request.
- `BodyEnd` and `BodyReport` moved into `record.rs`, so `metering → record` is the only dependency direction.
- The request-ID middleware wraps the whole router, so 404 and 405 responses carry the ID too.
- The model label is restricted to model-ID characters (`[A-Za-z0-9._:@/-]`, at most 128). Anything else becomes `"invalid"`.
- Rejected-key warnings are throttled to one per second, with a count of the suppressed ones. The peer is logged as a plain IP string.
- Config labels with control characters are rejected.
- `logging::log_filter` warns on an invalid `RUST_LOG`. The forced `usage=info` directive is pinned by a test, and it is intentional that `usage=off` is overridden.
- The upstream-body-failed warning carries `request_id`. Calls to the fake upstream log `Debug` causes.
- Log tests now check every field, both levels (INFO and WARN) and unknown counts.
- New integration tests: SSE end to end, upstream 500, a response dropped unread, a connection lost after send, the invalid-model label, and 405 with a request ID.

Deferred:
- **Task 9/10 docs**: behind a load balancer the logged peer is the balancer's IP. `X-Forwarded-For` is deliberately not trusted. If it is added later, trust it only from configured proxy CIDRs.
- **Post-M1**: per-IP throttling of 401s.
- **M2**:
  - Price from the model in Anthropic's response (`message_start.message.model` or the JSON `model`), not the client's label, and fail closed when it is unknown.
  - A durable sink, since log-line records are lost on SIGKILL, an abort, or the drain deadline.
  - A sink must never panic in `Drop`; consider `catch_unwind`.
  - `requested_model` parses up to 32 MiB of JSON; bound it if that shows up in profiles.

## Review follow-ups (from /rust-review + security review after Task 9)
Both reviews approved with no CRITICAL or HIGH findings. Docs were checked claim by claim against the code.

Fixed:
- `main` writes stdout without panicking on a closed pipe, and reads arguments with `args_os`, so non-UTF-8 arguments give a usage error (exit 64).
- Smoke test:
  - refuses to run if the port is already in use, and checks the gateway is still alive while waiting for it;
  - honours `CARGO_TARGET_DIR`, uses `--noproxy '*'`, and unsets `RUST_LOG`;
  - says why it expects 2 records, not 3.
- README:
  - The Anthropic key "goes only to `base_url`", and `base_url` must be trusted.
  - `401/403` → 502.
  - keygen on a workstation, never in CI; the key read with `read -s`; send one auth header; model label sanitised; timeout rules documented.
  - New "Not there yet" section: no budgets (unlimited spend), no rate limiting, revocation needs a restart, records are not durable accounting.
- `CLAUDE.md`: precise dependency direction, plus a pointer to the known gaps.
- Example config: the `0.0.0.0` hint says "still behind TLS"; timeout rules noted.

Notes:
- The PRD names Apigee only as a competitor product. That is not identity information, and it has been there since the first commit.
- Deliberately not done: an assert_cmd-style binary test. The smoke test covers `main`.

Manual validation:
- Done: the binary, run with a fake Anthropic key against the real API, gave healthz ok, 401 for a bad key, a 502 mapped from Anthropic's 401 over TLS, a usage record, a clean SIGTERM shutdown and no keys in the log.
- **Done (operator), 2026-11-04**: `scripts/smoke-test.sh` passed against the real API (`claude-haiku-5-5`).
  - Non-streaming and streaming requests both returned 200, with 9 SSE events relayed.
  - A bad key got 401, and SIGTERM gave a clean exit.
  - Exactly 2 usage records were written, both correct: 12 input and 14 output tokens, `completed`/`complete`, not uncertain.
  - No keys appeared in the log.
  - An earlier run returned 502. The cause was Anthropic rejecting a bad operator key with 401 (confirmed with a direct `curl` to `/v1/models`). The gateway behaved as designed. The script now prints the gateway's WARN and ERROR lines on failure.
- **M2 input from the real response**: Anthropic's `usage` also carries `cache_creation.ephemeral_5m/1h_input_tokens`, `output_tokens_details.thinking_tokens`, `service_tier`, `inference_geo` and `speed`. Pricing must account for these. The parser ignores them today.

## Task 10 results (container image)
- The `Dockerfile` has two stages:
  - `rust:1.99.1-slim-trixie`, with cache mounts and `cargo build --release --locked`;
  - `gcr.io/distroless/cc-debian13:nonroot`.
- Both base images are pinned by multi-arch digest.
- `.dockerignore` allowlists only `Cargo.toml`, `Cargo.lock` and `src/`. That keeps configs, notes and `.git` out of the build context, and keeps `rust-toolchain.toml` out so rustup downloads nothing.
- Validated on 2026-11-04 (arm64, Docker 29.7.2):
  - The image is **14.3 MB**, the baseline for the PRD metric. The first build took 44 s.
  - The process runs as uid 65532 (`nonroot`). `/healthz` returned ok.
  - **TLS from the container works.** A call with a fake key reached Anthropic, which answered 401, so the reqwest `rustls` platform verifier verified the certificate using the distroless CA store. The gateway returned its designed 502 and wrote a usage record.
  - **`docker stop` with nothing in flight** exited with code 0 in 0.15 s.
  - **`docker stop` mid-stream:** with a slow fake upstream streaming for about 4 s, `docker stop` waited 2.97 s while the drain finished the stream. The client received all 8 events, the usage record was `completed`/`complete`, and the exit code was 0.
  - **Correction (found while fact-checking `docs/`):** plain `docker stop` on Docker Desktop 29.7.2 sent SIGKILL after about **3 s**, not 10 s. The test above passed only because its stream finished within 3 s. A 16 s stream with plain `docker stop` gave exit code 137 and no record. With `docker stop -t 15`, Garmr drained for 8 s, logged "drain timed out", still wrote the record (`truncated`/`client_gone`) and exited 0. The README, Dockerfile and docs now say to set `--stop-timeout 10` or more.
  - The plain-http startup warning fired for a non-local `base_url`, as designed.
- Not done here: a real-key streaming call *from the container*. The host smoke test already covered real-key streaming, and the fake-key call proved TLS from the container.

## Proposed Task 11: M1 hardening (not started)
The Task 5 and Task 7 reviews deferred these to "Task 10 / M1 hardening". They are runtime behaviour, not packaging, so they need their own plan, config and tests:
- A concurrency cap (`tower::limit::ConcurrencyLimitLayer` or a semaphore, configurable). The worst case is about 48 MiB per in-flight request.
- A request-body read timeout, so slow uploads can't hold up to 32 MiB each indefinitely.
- A header-read timeout for incoming connections. Check what `axum::serve` / hyper set by default.
- A client-side idle or write timeout, plus a total stream ceiling, so a client that never reads can't pin an upstream connection.
- From the container security review (no CRITICAL or HIGH findings; the hardened `docker run` flags were validated and documented):
  - `ANTHROPIC_API_KEY_FILE`, read from `/run/secrets/...`, so the key is not in the container environment (`docker inspect`). Small change in `config.rs`.
  - CI, which does not exist yet:
    - fmt, clippy, test, coverage and `cargo deny`;
    - a `docker buildx` build for `linux/amd64` as well (only arm64 has been tested);
    - an image scan (Trivy or Grype);
    - a check that `rust-toolchain.toml` matches the builder image tag.
  - Renovate or Dependabot for Cargo and the pinned Docker digests, plus a scheduled rebuild so base-image CVE fixes are picked up.

## Acceptance
- [x] All tasks complete (Tasks 1–10; hardening proposed as Task 11)
- [x] Validation passes, coverage at least 80% (98%)
- [x] A real Anthropic call works through the gateway by changing only the base URL and the key (smoke test, curl with SDK headers)
- [x] Every authenticated request produces exactly one usage log record with developer, team and org
- [x] The patterns set here (errors, traits, tests) are documented in README/CLAUDE.md for later milestones
