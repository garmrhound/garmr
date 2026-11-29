# Plan: Milestone 5a, the request kernel and admission from memory

*Status: approved by Product on 2026-11-30 (stream A of the fast plan, the critical path). Engineering may object on correctness or safety; anything else changes by a pull request to this file.*

Sources: the PRD's Architecture section and milestone 5 row; [ADR 0007](../../docs/adr/0007-admission-from-memory.md) (the CEO's decision of 2026-11-16, d20261116-2222-p); the portal decision product-20261127-portal (approved by the CEO on 2026-11-27, with G cut); the fast plan (d20261129-1850-ceo-prod part B, d20261129-1857-ceo-prod).

## Summary

5a turns today's proxy into the kernel the PRD describes (fixed phases, a typed context, the settlement guarantee, one completed event per request) and uses it to take Postgres off the request path where it is safe: loose from memory, and strict in two zones. It then adds the two self-serve reads the portal decision put here (pre-flight cost and the stable budget endpoint), aliases with ordered fallback, and the decision-record lookup.

Nothing a user sees today changes behaviour, except that requests get faster. The latency gate and every audit criterion that passes today must still pass.

## Two halves, and what the 6 December target means

The board's first target (6 December) is "5a merged". Product reads it as **5a's first half**: the slices that change admission (1 to 3 below), because those are what the Show HN gate (the audit rerun with several gateways near the cap) and every later stream depend on. **The second half** (slices 4 and 5) follows on the same kernel, due Friday 11 December. If the first half is merged by 6 December the target is met; if only slices 1 and 2 are, it is missed and the run reports say so.

Decided here: the four-crate split (`garmr-kernel`, `garmr-modules`, `garmr-store`, `garmr`) moves to **5c**, where the `garmr-extension` SDK first needs a public kernel crate. Splitting crates now, while four streams work in parallel, would turn every stream's pull request into a conflict over moved files; the module boundaries inside the one crate are enforced with the kernel's types and tests instead.

## Slices

Each slice is one pull request, tests first, with a time box and a kill rule. Rosa reviews them in order; none starts its review before the previous one is approved.

### Slice 1: the kernel phases (box 1.5 days)

- `authenticate → read → route → admit → send → observe stream → complete → record` as fixed phases, one code path for `/v1/messages` and `/v1/chat/completions` (today's `Exchange` becomes the kernel's driver).
- The typed request context: sections for identity, request facts, route, usage and outcome, each owned by one module, read-only views for the rest; a module that reads a section nobody provides fails at startup.
- The compiled plan per org or team, built once into an immutable value and swapped whole on reload, as `ControlSnapshot` is.
- One "request completed" event per request through a bounded outbox; the ledger, metrics and logs become its consumers. Money consumers apply it idempotently.
- Decision records written per phase to spans (the admin lookup comes in slice 5).
- **The settlement guarantee**, per backend: memory exactly once within a process; Postgres exactly once across crashes through an idempotent settle keyed on the request ID (a unique constraint), a TTL on every durable hold and a reaper that settles expired holds at their estimate. If a later policy's `admit` fails, earlier holds are released. Tests inject a failure at every await point of admit and settle (a test-only hook, not compiled into release builds) and check each hold ends settled or expired exactly once.
- **Acceptance:** the whole existing suite green with no test removed or weakened; the audit (`scripts/audit/run.sh`) meets every criterion it meets on `main`; `scripts/bench/run.sh` within 5% of `main` at p99 in both modes.
- **Kill rule:** if the box runs out with the existing suite not green, stop, report what is left, and keep slice 2 waiting; nothing is merged half-done.

### Slice 2: loose from memory (box 1 day)

- ADR 0007 point 2: loose admission reads the in-memory `SpendCounters`, moved by this gateway's settlements, plus a resync from Postgres about once a second (the interval is a config value with that default). No Postgres on the loose request path.
- The heartbeat table (gateway ID, last seen) and its migration, with named constraints and a schema test, written by the same task that resyncs.
- The resync's state is a metric (`garmr_spend_resync_age_seconds`); it never changes `/readyz` (a store outage still doesn't make a gateway unready).
- **Acceptance:** loose p99 on `scripts/bench/run.sh` measurably below `main`'s (the run's own numbers in the pull request); with two gateways on one Postgres, each sees the other's spend within two resync intervals (an integration test); every audit criterion that passes today still passes.
- **Kill rule:** no measurable p99 drop, or any audit criterion that passes today failing, means stop and report.

### Slice 3: two-zone strict (box 4 days, mostly the multi-gateway tests)

- ADR 0007 point 3. Far from the cap, strict admits from memory with the hold in memory; near the cap, today's Postgres path, unchanged.
- The threshold per budget: the gateway count (from the heartbeat table, rounded up, plus one) × the largest estimate admitted in the last resync window × requests in flight per gateway. Shown in `garmr check` (offline: the formula and the config inputs) and as a metric per zone decision (`garmr_admission_zone_total{zone}`).
- Fail safe, each with its own test: a failed resync or a missed heartbeat puts every budget near the cap; an unknown gateway count counts more gateways; a lowered budget moves its org near the cap through the existing NOTIFY reload before the next request is admitted.
- **Acceptance:** the audit's overshoot criteria (hard cap no more than 5% over the cap, only usage above the estimate overshooting) met with **three gateways** near the cap, the 200-request burst on a $1.00 cap split across them; strict p99 per request within the PRD target (under 50 ms); one org's hard-cap admissions per second, far from the cap, above today's ~320 at a 1 ms round trip, measured and written into `docs/benchmarks.md`.
- **Kill rule:** if overshoot misses the criterion at the end of the box, strict keeps today's path, the ceiling stays in `docs/limitations.md`, and 5a ships with slices 1 and 2 only.

### Slice 4: the two self-serve reads (box 1.5 days; portal decision items D and H)

- **D, pre-flight cost:** `POST /garmr/v1/estimate` (gateway key) runs 5a's admission phases on the posted body and stops before the reserve: it holds, sends and writes nothing. It answers what the request would be estimated at and whether it would be admitted now, revealing only what the caller's own `x-garmr-budget-*` headers already show. It takes the large-body permit, has its own metrics route, and gets 5b's per-key rate limit when 5b lands. **Acceptance:** for each fixture request, the estimate and hold it reports equal what the same real request takes (one test per format). No public "first" claim for it until Marketing rechecks the market the day before.
- **H, the stable budget read:** `GET /garmr/v1/budget` is declared stable and versioned (documented as such in `docs/`), served from 5a's in-memory counters once slice 2's resync exists, with an `as_of` field, and marked advisory: admission is the guarantee. Polling only, no push (Garmr has no connection cap yet). The Claude Code status-line script becomes a good-first issue for `examples/`.

### Slice 5: aliases with fallback and the decision lookup (box 1.5 days)

- **Model aliases with ordered fallback before the first byte** (for example `chat = [ollama:llama3.1, openai:gpt-6-luna]`), as the PRD's 5a row says, consistent with ADR 0006's pinned aliases. A fallback only before the first byte; each attempt priced by its own provider's book; one record per request naming the provider that served it.
- **Decision records by request ID:** `GET /admin/v1/requests/{id}`, an admin API route in `docs/admin-api.openapi.yaml`, returning the per-phase records (routed to X because, refused by Y because), never a prompt or response.

## ADR 0008's two requirements

Checked for 5a: admin sign-in stays pluggable through the public contract (5a adds no sign-in path), and every new admin read (slice 5) ships as an admin API route. No slot opens early.

## Order against the other streams

- Stream B's step B (#26) merges before slice 1's review starts if it can, since it shortens every later CI run; slice 1 does not wait for it.
- Stream D (milestone 8) touches `provider/` and `config/`, not `proxy/`. Where both change the same file, slice 1 merges first and D rebases on it.
- Stream C (9, 11, 12, 13, 16) starts once slice 1 is merged.
- MCP (stream E, milestone 17) is paper only this week; Engineering names which of 5a's contracts it leans on at the catch-ups, so slice 1 settles those shapes with it in mind.

## Review follow-ups

None yet.
