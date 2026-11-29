# ADR 0007: Durable mode admits from memory, with Postgres as the record and the coordinator

- **Status:** Accepted (decided 2026-11-16; recorded 2026-11-30). Built in milestone 5a.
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
3. **Strict mode in two zones.**
   - **Far from the cap:** admit from memory, as loose does (the hold is taken in memory and written with the settlement).
   - **Near the cap:** today's Postgres path (locked counters and a durable hold), unchanged.
   - **The threshold** must exceed what all gateways together can spend between two resyncs: roughly gateways × largest request estimate × requests in flight per gateway. The gateway count comes from a small heartbeat table in Postgres.
   - **Fail safe.** A gateway that can't resync, or that misses heartbeats, counts every budget as near the cap and counts more gateways, never fewer. A lowered budget moves its org near the cap at once through the existing `garmr_control` NOTIFY reload.
4. **Leases only on evidence.** Leases (each gateway spending a slice of a budget handed out by Postgres) are built only when near-cap contention is measured at a load a real user has. Leases stay Postgres-only.
5. **Reopen (1) only on evidence that leases can't fix it.**

The two-zone approach supersedes the one-statement reservation: that would keep the locked hot row on every admission, where two zones keep it only for the requests that need it.

## Consequences

- The soft cap no longer waits on Postgres per request; its latency is the gateway's own. Its overshoot is unchanged in kind (everything in flight still counts) and is now also bounded below by the resync interval across gateways, which the audit measures.
- The hard cap's guarantee is unchanged: no admission that could cross the cap is taken without Postgres's lock. Far from the cap, a hold lives in memory until its settlement is written, so a crash between admission and settlement loses that hold together with its spend, exactly as the outage path does today; the settlement guarantee (milestone 5a) covers the durable holds near the cap.
- One more table (the heartbeat) and one more background task (the resync) per gateway. Both are small, and both fail towards the Postgres path, never away from it.
- Multi-instance (milestone 7) is tested as several gateways sharing one Postgres, with leases only under point 4.
- The audit's overshoot criteria must hold with several gateways near the cap before 5a merges. If two-zone strict can't meet them, strict keeps today's path, the ceiling stays in `docs/limitations.md`, and 5a ships loose from memory alone.

## Alternatives turned down

- **An external counter store (Redis and the like).** A second stateful service to run, secure and keep consistent with the ledger, for a problem Postgres plus memory solves. Refused as one decision, per point 1.
- **One-statement reservation.** Fewer round trips, same hot row: the per-org ceiling moves, it doesn't go.
- **Leases first.** They solve contention nobody has measured yet, and add a hand-out protocol and its failure cases. Kept for when the evidence arrives (point 4).
