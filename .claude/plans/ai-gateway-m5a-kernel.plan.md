# Plan: Milestone 5a, the request kernel and admission from memory

*Status: approved by Product on 2026-11-30 (stream A of the fast plan, the critical path). Engineering may object on correctness or safety; anything else changes by a pull request to this file.*

Sources: the PRD's Architecture section and milestone 5 row; [ADR 0007](../../docs/adr/0007-admission-from-memory.md) (decided 2026-11-16; Decision 3's bound settled 2026-11-30 with Engineering's safety review); the self-serve portal decision of 2026-11-27 (pre-flight cost and the stable budget read placed in 5a, per-key budgets in 5b, the compliance evidence pack cut); the fast plan of 2026-11-29 (parallel streams, 5a on the critical path).

## Summary

5a turns today's proxy into the kernel the PRD describes (fixed phases, a typed context, the settlement guarantee, one completed event per request) and uses it to take Postgres off the request path where it is safe: loose from memory, and strict in two zones. It then adds the two self-serve reads the portal decision put here (pre-flight cost and the stable budget endpoint), aliases with ordered fallback, and the decision-record lookup.

Nothing a user sees today changes behaviour, except that requests get faster. The latency gate and every audit criterion that passes today must still pass.

## Two halves, and what the 6 December target means

The board's first target (6 December) is "5a merged". Product reads it as **5a's first half**: the slices that change admission (1 to 3 below), because those are what the Show HN gate (the audit rerun with several gateways near the cap) and every later stream depend on. **The second half** (slices 4 and 5) follows on the same kernel, due Friday 11 December.

**Re-dated 2026-11-30.** Review of this plan found that slice 3's first threshold did not bound what gateways admit from memory. The bound that does (an allowance and a claim per gateway, ADR 0007 Decision 3) adds a table and two multi-gateway acceptance tests, so slice 3 cannot be merged by 6 December behind slices 1 and 2. The dates are now: slices 1 and 2 merged by **Sunday 6 December**, with slice 3 in review and its tests passing on its branch; slice 3 merged by **Wednesday 9 December**, the Show HN gate. If slice 3 is not merged by then, strict keeps today's path under slice 3's kill rule and the gate is judged on loose from memory and today's strict. The second half's date (11 December) stands but is at risk behind slice 3; the run reports say so if it moves.

Decided here: the four-crate split (`garmr-kernel`, `garmr-modules`, `garmr-store`, `garmr`) moves to **5c**, where the `garmr-extension` SDK first needs a public kernel crate. Splitting crates now, while four streams work in parallel, would turn every stream's pull request into a conflict over moved files; the module boundaries inside the one crate are enforced with the kernel's types and tests instead.

## Slices

Each slice is one pull request, tests first, with a time box and a kill rule. The reviewer takes them in order; none starts its review before the previous one is approved.

### Slice 1: the kernel phases (box 1.5 days)

- `authenticate → read → route → admit → send → observe stream → complete → record` as fixed phases, one code path for `/v1/messages` and `/v1/chat/completions` (today's `Exchange` becomes the kernel's driver).
- The typed request context: sections for identity, request facts, route, usage and outcome, each owned by one module, read-only views for the rest; a module that reads a section nobody provides fails at startup.
- The compiled plan per org or team, built once into an immutable value and swapped whole on reload, as `ControlSnapshot` is.
- One "request completed" event per request through a bounded outbox; the ledger, metrics and logs become its consumers. Money consumers apply it idempotently.
- Decision records written per phase to spans (the admin lookup comes in slice 5).
- **The settlement guarantee**, per backend: memory exactly once within a process; Postgres exactly once across crashes through an idempotent settle keyed on the request ID (the ledger's key, already on `main`), a lifetime on every durable hold and a reaper that settles expired holds at their estimate, flagged `hold_expired`. **Which settlement stands:** the first one written. A real settlement that arrives after its hold was reaped changes nothing, and the request stays at its estimate (merged in #31, tested and documented in `docs/operations.md` and `docs/usage-accounting.md`); a stream that outlives the lifetime is the one ordinary way to see it while Garmr has no body deadline. **The hold lifetime is 72 hours** (decided 2026-11-30, up from #31's 24): after the reaper, a lost settlement can no longer be corrected by hand in the append-only ledger, and 72 hours covers a loss on a Friday evening found on Monday, and an outage of up to three days whose buffered settlements another instance replays. The cost is that a stuck hold keeps counting its estimate for up to three days inside its period, which only a lost settlement causes. No setting until an operator asks for one; the 7-day lookback still covers it. If a later policy's `admit` fails, earlier holds are released. Tests inject a failure at every await point of admit and settle (a test-only hook, not compiled into release builds) and check each hold ends settled or expired exactly once.
- **Progress:** part 1, the hold reaper, merged as #31; part 2a, the reaper's metrics and index recheck, in review as #34; part 2b (the phases, the typed context, the outbox, the failure injection, and the 72-hour lifetime) next.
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
- **The bound, by construction** (ADR 0007 Decision 3). Each gateway admits from memory for a budget only within a fixed allowance `S` per budget and period: its unsettled far-zone holds plus its far-zone spend settled since its last resync never exceed `S`, and a request whose estimate does not fit in what is left of `S` takes the Postgres path. `S` is half the cap's headroom split across the live gateways, `S = (cap − counted spend − every live claim) / (2 × N)` at claim time, where `N` is the live heartbeats plus one; Engineering may choose another fraction if the tests show a reason, never one that depends on recent history or requests in flight.
- **Claims.** Before its first far-zone admission for a budget in a period, a gateway commits a claim row (gateway, budget, period, `S`) in a transaction that takes the counter locks and checks `counters + every live claim + S ≤ cap`; if it does not fit, that budget stays on the Postgres path for that gateway. The near-zone check adds every other gateway's live claim. A claim is removed once its gateway's unsettled far-zone holds for that budget are zero, and renewed (with a new `S`) at a resync. The claims table and its migration, with named constraints and a schema test.
- **Fencing and liveness.** A gateway whose resync fails or is past its deadline stops far-zone admission itself. Others keep counting its claims until its heartbeat is older than that deadline plus a margin, on Postgres's clock (`now()`). A new gateway admits nothing from memory until two resync intervals after its first heartbeat. A lowered budget closes the far zone on each gateway through the existing NOTIFY reload.
- Shown in `garmr check` (offline: the rule and the config inputs) and as metrics (`garmr_admission_zone_total{zone}`, and live claims per gateway).
- Fail safe, each with its own test: a failed resync stops far-zone admission; a dead gateway's claims stay counted until its heartbeat expires on Postgres's clock; a new gateway waits two resync intervals; a lowered budget closes the far zone before that gateway's next admission after the reload.
- **In the same pull request:** `docs/limitations.md` and `docs/usage-accounting.md` say what the hard cap no longer covers: a gateway that crashes far from the cap loses up to `S` of spend per budget with no ledger entry for those requests (today they have a durable `reserve` entry), and between a lowered budget and the reload reaching every gateway, admissions within claims already held can cross the new cap by up to the sum of those claims.
- **Acceptance:** the audit's overshoot criteria (hard cap no more than 5% over the cap, only usage above the estimate overshooting) met with **three gateways** near the cap, the 200-request burst on a $1.00 cap split across them; and two tests the burst alone would not catch: **(a) a quiet window, then a burst** of requests at the largest estimate the price book allows on all three gateways, where counted spend never exceeds the cap plus usage above the estimate; **(b) long streams held open on one gateway** up to its allowance while the other two admit up to the cap, where the near-zone check refuses at the cap less that gateway's claim and the cap holds both while the streams are open and after they settle; strict p99 per request within the PRD target (under 50 ms); one org's hard-cap admissions per second, far from the cap, above today's ~320 at a 1 ms round trip, measured and written into `docs/benchmarks.md`.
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

- **2026-11-30, the plan's review (#28):** HIGH, slice 3's first threshold looked backwards, capped nothing between resyncs and missed far-zone holds on other gateways. Fixed above with the allowance and claims, and ADR 0007's guarantee worded as a requirement until slice 3's tests pass. MEDIUM, which settlement stands after the reaper's: the first written (slice 1). MEDIUM, the ledger losing far-zone entries on a crash: in slice 3's pull request. The stream table's narrowing of milestone 13 removed.
- **2026-11-30, from #34's review:** a test of a reaper pass that reaps some holds and then fails; operations.md's wording on the `index` failure reason and the alert's timing. In part 2b or Engineering's docs follow-up.
