# ADR 0007: Durable mode admits from memory, with Postgres as the record and the coordinator

- **Status:** Accepted (decided 2026-11-16; recorded 2026-11-30; Decision 3's bound settled 2026-11-30, renewal rule added 2026-12-01). To be built in milestone 5a.
- **Date:** 2026-11-30
- **Milestone:** 5a (loose from memory, two-zone strict), 7 (tested multi-instance; leases only on evidence)
- **Builds on:** [ADR 0002](0002-spend-ledger-postgres.md) (spend is an append-only ledger in Postgres, with an in-memory cache), [ADR 0004](0004-failure-and-exhaustion-policy.md) (outage and exhaustion policies)
- **Supersedes:** milestone 5a's "one-statement reservation, or leases" in the PRD, and milestone 7's "tested multi-instance with leases"

## Context

In durable mode every request's admission talks to Postgres before it is sent: six round trips under the hard cap (`strict`), two under the soft cap (`loose`) ([operations](../operations.md)). Under the hard cap one org's admissions take turns on its locked counter rows, so a single org tops out at about 320 admissions a second at a 1 ms round trip, whatever the number of gateways (PRD, Capacity). With Postgres about 15 ms away the hard cap added a median of about 122 ms ([benchmarks](../benchmarks.md)).

The PRD offered two fixes: a one-statement reservation (fewer round trips, but the same locked hot row) or leases (each gateway spends a slice of the budget handed out by Postgres). A third family of fixes moves the counters to an external store such as Redis.

Garmr already keeps spend in memory: `SpendCounters` (`src/store/spend.rs`) is loaded at startup and moved by every committed or buffered change, for the outage path, and is the whole store in ephemeral mode.

## Decision

1. **No external counter store.** Garmr stays one binary plus Postgres. Redis, Valkey, Dragonfly and anything like them are refused as one decision: if Postgres alone can solve it, the answer is no for all of them. Admission runs on in-process memory, with Postgres as the record and the coordinator.
2. **Loose mode admits from memory.** The in-memory spend counters, moved by this gateway's own settlements, plus a resync of every gateway's spend from Postgres about once a second. No Postgres on the soft cap's request path.
3. **Strict mode in two zones, with a bound that holds by construction.**
   - **Far from the cap:** admit from memory (the hold is taken in memory and written with the settlement), but only within the gateway's **claim** for that budget and period, a fixed amount written to Postgres (next point). A gateway's far-zone exposure for a budget (its unsettled far-zone holds plus the far-zone spend it has settled since its claim was last written) never exceeds its claim. The allowance is spent once per claim: settling a far-zone request does not give it back, and only a renewal (below) refills it. A request whose own estimate does not fit in what is left of the claim takes the Postgres path. Nothing depends on recent history or on how many requests are in flight.
   - **A claim makes the allowance visible.** Before a gateway first admits from memory for a budget in a period, it commits a claim row (gateway, budget, period, amount) in a transaction that holds the same counter locks as a near-zone admission and checks `counters + every other live claim + new claim ≤ cap`. If that does not fit, the gateway takes the Postgres path for that budget.
   - **Renewal is the same locked check.** To refill its allowance, a gateway rewrites its claim in the same kind of locked transaction, against the counters as they stand (which now include what it settled) and every other live claim, and its exposure restarts from its unsettled far-zone holds. A renewed claim is never smaller than those holds: if nothing larger fits, the claim shrinks to exactly the unsettled holds and the gateway takes the Postgres path for that budget until they settle. A gateway renews at most once per resync interval, and only for a budget it has admitted to from memory since its last write, so the claims cost **one locked write per gateway and active budget per renewal**, on the same hot counter rows as a near-zone admission; slice 3's benchmark counts them. A claim is removed only when its gateway's unsettled far-zone holds for that budget are zero.
   - **Near the cap:** today's Postgres path (locked counters and a durable hold), with one change: the check counts every live claim, the admitting gateway's own included (`counters + every live claim + estimate ≤ cap`). Counting only the gateway's own outstanding holds would let it fill the cap near the zone and then spend the rest of its claim from memory.
   - **Why the sum cannot cross the cap.** Two rules hold. First, under the counter locks, counters plus every live claim is at or under the cap at every claim, renewal and near-zone admission (a renewal that can only shrink to the gateway's unsettled holds never raises that total, because those holds are already inside its old claim less what it has settled). Second, each gateway's unsettled far-zone holds plus what it has settled since its claim was last written are at or under its claim. A far-zone settlement adds to the counters exactly what it takes off the claim's remaining room, so between locked writes counters plus every claim's remaining room does not grow. Together: counted spend plus every unsettled hold, in memory or in Postgres, stays at or under the cap. Only usage above a request's estimate can overshoot, as today. The claim's size is a tuning choice: safety comes from the locked check alone, never from how the size was chosen.
   - **Fail safe.** A gateway whose resync fails, or is older than its deadline, stops admitting from memory (it fences itself). A claim stays live until its gateway's heartbeat is older than that deadline plus a margin, measured on Postgres's clock (`now()`), never a gateway's own. A lowered budget closes the far zone through the existing `garmr_control` NOTIFY reload; until the reload reaches a gateway, that gateway can still admit within the claim it already holds.
   - **Until slice 3's acceptance tests pass, this bound is a requirement the design must meet, not a property Garmr claims.**
4. **Leases only on evidence.** The claim in point 3 is a fixed-size, lease-like row, accepted with this decision (2026-11-30) because without it far-zone holds are invisible to the near-zone check and the bound does not exist. Leases in the wider sense (Postgres handing each gateway a variable slice of a budget on demand, renewed and rebalanced) are built only when near-cap contention is measured at a load a real user has. Both stay Postgres-only.
5. **Reopen (1) only on evidence that leases can't fix it.**

The two-zone approach supersedes the one-statement reservation: that would keep the locked hot row on every admission, where two zones keep it only for the requests that need it.

## Consequences

- The soft cap no longer waits on Postgres per request; its latency is the gateway's own. Its overshoot is unchanged in kind (everything in flight still counts) and also grows with the resync interval across gateways, which the audit measures.
- The hard cap's requirement is unchanged: no admission may let counted spend plus everything held cross the cap. Decision 3 meets it by construction, and milestone 5a's slice 3 must prove it with several gateways before it merges.
- What the hard cap no longer covers, written into `docs/limitations.md` and `docs/usage-accounting.md` in the same pull request as slice 3:
  - **A crash far from the cap.** A far-zone hold lives in memory until its settlement is written. A gateway that crashes between admission and settlement loses that hold and its spend, as the outage path does today, so true spend can exceed the record by up to `S` per crashed gateway. Such a request leaves no ledger entry at all, where today it has a durable `reserve` entry. The settlement guarantee (milestone 5a) covers the durable holds near the cap.
  - **A lowered budget.** Until the NOTIFY reload reaches each gateway, far-zone admissions within claims already held can cross the new, lower cap by up to the sum of those claims.
  - **A gateway cut off from Postgres.** A gateway that is alive but cannot reach Postgres for longer than the heartbeat deadline plus its margin fences itself, but far-zone streams it admitted before can still be open. The other gateways stop counting its claim and may admit up to the cap, and those streams settle on top of it when Postgres is back: up to the gateway's claim over the cap, per such gateway.
- Two more small tables (the heartbeat and the claims) and one more background task (the resync) per gateway. All fail towards the Postgres path, never away from it.
- Multi-instance (milestone 7) is tested as several gateways sharing one Postgres, with wider leases only under point 4.
- The audit's overshoot criteria must hold with several gateways near the cap before 5a's slice 3 merges. If two-zone strict can't meet them, strict keeps today's path, the ceiling stays in `docs/limitations.md`, and 5a ships loose from memory alone.

## Alternatives turned down

- **An external counter store (Redis and the like).** A second stateful service to run, secure and keep consistent with the ledger, for a problem Postgres plus memory solves. Refused as one decision, per point 1.
- **One-statement reservation.** Fewer round trips, same hot row: the per-org ceiling moves, it doesn't go.
- **Leases first.** They solve contention nobody has measured yet, and add a hand-out protocol and its failure cases. Kept for when the evidence arrives (point 4).
