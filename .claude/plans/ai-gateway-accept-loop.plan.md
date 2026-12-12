# Plan: Garmr's own accept loop (milestone 7's listener part, pulled forward into stream A)

Decided: PRD, Order of work, ruling 1 (PR #76, 2026-12-12), and the 13 December catch-up (start now, beside #79, which merges first). Directive d20261211-2135 has the acceptance; d20261213-0820 adds the bench's second baseline. Target on `main`: Wednesday 23 December. Not a January gate item: if it is not on `main` by Wednesday 6 January, the Show HN goes ahead with the README's warning as written.

## Acceptance

- A hyper-util accept loop of Garmr's own for all three listeners (gateway, admin, metrics; single-port mode is the gateway's), replacing `axum::serve`.
- A header-read timeout. HTTP/1 only: cleartext HTTP/2 (prior knowledge) refused. A connection cap per listener. A whole-body deadline on the gateway's routes.
- Graceful shutdown unchanged: 9 s from the signal, the drain at most 6 s.
- `[server]` keys with safe defaults, refused when out of range.
- Tests (raw TCP clients): headers that never finish, a trickled body, the cap, h2c, shutdown.
- The README's "Not there yet", `SECURITY.md`, `docs/operations.md` and `tests/it/deployment_docs.rs` change in the same pull request.
- A sixteen-pair bench (`scripts/bench/pairs.sh`) against the 2026-12-08 bar, every cell reported against `main` and against 535c6fe. Any cell that misses goes to Product with the numbers before merge; durable/loose chat over 5% and 0.25 ms against 535c6fe a second time needs its cause found before 5c's first pull request.

## Parts (one pull request, `m05a-accept-loop`; each part a commit that builds and passes on its own)

1. **The loop** (`src/accept.rs`, `main.rs`). hyper's HTTP/1 server with a `TokioTimer`; `header_read_timeout` (10 s, which also closes a keep-alive connection idle that long); a per-listener semaphore taken before `accept` (512), so past the cap a connection waits in the backlog; `ConnectInfo<SocketAddr>` as before; graceful shutdown through `GracefulShutdown`, and at the drain limit the connections still open are aborted, so their records are written before the settlement flush (closes the 4b plan's MEDIUM follow-up from the shutdown bound's review). Constants for now.
2. **The body deadline and the keys.** A whole-body deadline on the gateway's routes (a 408 in the route's error shape, its own `ReasonCode`); `[server] header_read_timeout_ms`, `max_connections`, `body_deadline_ms` with the defaults above, refused out of range; the admin and metrics listeners use the same keys. `garmr check` and the banner showing them moves to part 3.
3. **The documents.** `garmr check` and the banner showing the limits; the `[server]` keys in the configuration reference and the example config; README "Not there yet", `SECURITY.md`, `docs/operations.md`, `docs/limitations.md`, `tests/it/deployment_docs.rs` (it now holds the pages to the new behaviour), the architecture diagrams that show `axum::serve`, CLAUDE.md's module map.
4. **The bench**, raw files committed, then the pull request.

## Progress

- **Part 1 done** (2026-12-13, Dan): `src/accept.rs` with 12 unit tests (an HTTP/1 request, the peer's address, headers that never finish, headers trickled a byte at a time, an idle keep-alive connection, h2c refused, the cap, shutdown with a request in hand, an idle connection at shutdown, the drain limit's abort, accept errors, the defaults); removing the header timeout or the cap fails four of them. `main.rs` serves all three listeners through it. Full suite green locally (Postgres 16, Rust 1.97 with `--ignore-rust-version`: this sandbox can't fetch 1.98).
- **Part 2 done** (2026-12-13, Dan): `src/body_deadline.rs` wraps every request body on the gateway's API routes as its headers arrive (outermost on the API, before authentication) and fails it at the deadline (60 s default), which the proxy's body reader turns into `GatewayError::RequestTimeout`: 408, the new reason code `request_timeout` (19 codes now; `docs/clients.md` lists it), `invalid_request_error` in both shapes and OpenAI's `code` `request_timeout`. The clock covers receiving the body only, never the upstream call. `[server] header_read_timeout_ms` (1 s to 5 min, default 10 s), `max_connections` (1 to 65,536, default 512, per listener) and `body_deadline_ms` (1 s to 1 h, default 60 s), refused out of range, reach all three listeners through `serve_until_stopped` and the gateway through `AppState::with_body_deadline`. Tests: 4 unit (in time, trickled past it, stalled, another body error), 3 integration (`tests/it/body_deadline.rs`: both shapes, and a body in time), 3 config; removing the layer fails both integration 408 tests.
- **Part 3 done** (2026-12-13, Dan): `accept::describe`, the one-line summary of the limits in force, printed as the banner's new `limits` line and `garmr check`'s (`CheckReport::limits`). The README's "Not there yet" bullet, `docs/limitations.md`, `SECURITY.md`'s out-of-scope item, `docs/operations.md` (deployment topology: the limits, the `[server]` keys, and a new caution to keep a proxy's idle timeout for its connections to Garmr below `header_read_timeout_ms`, since Garmr closes a keep-alive connection idle that long; the startup and shutdown diagrams, which named `axum::serve` and said the drain left connections running; the banner sample), `docs/architecture.md`'s boundary table, `docs/platforms.md`, CONTRIBUTING, the README's configuration table, the example config, the changelog and CLAUDE.md now say what the accept loop does and what is still left to a proxy: TLS, and limits per client. `tests/it/deployment_docs.rs` now holds the three pages to the code's defaults (read from `accept`'s constants), the three keys and the per-client expectation, and fails any of seven pages that still says a closed gap (five of its eight tests fail against the old pages). Tests: 1 unit each for `describe`, the banner line and `garmr check`'s limits.
- Part 4 (the bench) next, then the pull request.

## Review follow-ups

None yet.
