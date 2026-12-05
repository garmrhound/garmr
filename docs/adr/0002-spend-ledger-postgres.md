# ADR 0002: Spend is an append-only ledger in Postgres, with an in-memory cache

- **Status:** Accepted
- **Date:** 2026-11-05
- **Milestone:** 2a (single instance), 4 (several instances). Renumbered 2026-11-15: several instances and leases are now milestone 7 (production hardening).

## Context

Running spend must:

- **survive restarts and crashes**, or a restart becomes a way around budgets;
- **work across several instances** (milestone 4);
- **reconcile with Anthropic's bill**, which needs a per-request record, not just totals;
- **add little infrastructure.** LiteLLM needing both Postgres and Redis is a common complaint;
- **stay off the request path's critical latency**: the PRD targets under 5 ms p99 added latency. *Update (2026-11-17): the targets were raised to a soft cap under 10 ms p99 and a hard cap under 50 ms p99 (from 5 ms and 20 ms), per request, one request at a time on a budget (the PRD's Success Metrics, [benchmarks](../benchmarks.md)); the 5 ms figure is kept as it stood when this was decided.*

The control plane ([ADR 0003](0003-control-plane-admin-api.md)) already needs a database, so spend can share it.

## Decision

**Postgres is the only persistent store.** There is no Redis.

- **The ledger is the record of truth.** It has one row per request: request ID (unique, so a retried write is harmless), identity, the budget period, the reservation, the final cost, the catalog version ([ADR 0001](0001-price-catalog.md)) and the outcome.
- **Counters are a cache.** Each instance keeps current-period totals in memory, rebuilt from the ledger at startup.

*Update (2026-12-05): as built, each request writes two ledger entries, a `reserve` and a `settle`, keyed on (request ID, kind), so a retried write is still harmless. The counters are a durable table, `spend_counters`, which strict admission locks and moves in the same transaction as the `reserve` entry; each instance loads its in-memory copy from that table at startup and uses it during a database outage ([data model](../data-model.md)). [ADR 0007](0007-admission-from-memory.md) records the next step, admitting from memory with Postgres as the record.*
- **Reserve, then settle.**
  - Before forwarding, the gateway reserves an estimate (input estimate plus `max_tokens`, priced at the catalog rate) against **both** the developer's and the team's budgets in one transaction, and writes it durably.
  - After the response, it settles to the real cost through a background writer. Settlement runs from `Drop`, which must never block.
  - A crash between the two leaves the reservation charged: an **overcharge**, the safe direction. A cleanup job can correct it later.
  - A request is charged to the period it **started** in, even if it settles after the period rolls over.
- **Change propagation** uses Postgres `LISTEN`/`NOTIFY`, with a periodic full refresh as a backstop.
- **Milestone 4: leases.** Each instance borrows a slice of each budget and spends it locally, so the request path makes no database call. Overshoot is bounded by the number of instances times the slice size. The slice shrinks as a budget runs out, which is how the PRD's 5% target is met. Strict mode sets the slice to zero, so every request checks Postgres.

**Development** runs Postgres too: `docker compose up` starts Garmr and Postgres, and a seed file creates a demo organisation, team, developer, key and budget. In-memory stores exist **only as test stand-ins** for unit tests. Integration tests use a real, disposable Postgres.

*Update (2026-12-05): this changed in milestone 4b. Garmr now ships an ephemeral mode: with no database configured it keeps keys, budgets and spend in memory, lost on restart, and marks every response `x-garmr-store: ephemeral`. It shares the admission and settlement rules with the Postgres store, has no admin API, and a configuration file with no database must opt in with `GARMR_ALLOW_EPHEMERAL=1`. The quick start is a single `docker run` in that mode; production still runs Postgres ([operations](../operations.md)).*

What happens when Postgres is unavailable is a policy setting: [ADR 0004](0004-failure-and-exhaustion-policy.md).

## Consequences

- One store implementation; development matches production.
- Finance gets a per-request ledger that can be reconciled against Anthropic's cost reports.
- "Postgres only, no Redis" is leaner than the main competitor.
- The quick start changes from `docker run` to `docker compose up`.
- Tests need Docker for Postgres.
- In milestone 2a each request makes one durable write before it is sent. Leases remove that in milestone 4.

## Alternatives considered

| Option | Why not |
|---|---|
| Memory only | Restarts reset budgets |
| SQLite in development, Postgres in production | Two SQL dialects and two migration sets. Locking differs, and locking is what reserve-then-settle relies on |
| A memory-only development mode | A second copy of every store (keys, budgets, admins, audit, ledger) that drifts from Postgres. Admin changes lost on restart |
| Redis counters | Not a ledger, so a database is still needed for audit. Adds a second piece of infrastructure |
| Postgres with a database write per request and no leases | The team row becomes a bottleneck at high request rates. Acceptable for one instance (2a), replaced by leases in milestone 4 |
