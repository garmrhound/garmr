# ADR 0004: What happens on an outage and on an exhausted budget are separate, selectable policies

- **Status:** Accepted
- **Date:** 2026-11-05
- **Milestone:** 2a

## Context

Two different situations get mixed up as "should developers be blocked?":

1. **An outage.** Postgres is unavailable, so spend can't be recorded or checked durably.
2. **An exhausted budget.** Accounting works, and the developer or team has spent its limit.

Organisations answer these differently. Some never want an infrastructure fault to stop developers. Others want budgets to be hard limits at all times. Some want budgets to warn rather than block.

## Decision

Two independent settings, managed through the control plane ([ADR 0003](0003-control-plane-admin-api.md)). Each is set per organisation, and a team can override it.

> **Amended 2026-11-06 (milestone 2a, Task 9):** a team can only **tighten** these settings, never loosen them. The org's budget is enforced under the org's own settings; a team's budgets use the stricter of the org's and the team's. So a team can't switch the org cap to `alert`, or choose `allow` where the org says `block`. The same rule covers the enforcement strategy (strict or loose) added in 2a.

| Setting | Values | Default |
|---|---|---|
| `on_store_unavailable` | `allow`: requests continue, checked against the in-memory counters; ledger writes are buffered and replayed. `block`: requests fail with 503 | `allow` with one live gateway; `block` with more than one (amended 2026-12-14, below) |
| `on_budget_exhausted` | `block`: the request fails with 403 and a clear message, so SDKs don't retry. `alert`: the request goes through, and the overrun is logged and flagged (the PRD's soft limit) | `block` |

> **Amended 2026-12-14 (the board's decision `board-20261214-multi-instance-outage`, from the architecture review of the same day):** `allow` as a **default** is safe for one gateway only. During an outage each gateway admits from its own in-memory counters, which leave out the others' spend, so N gateways on one database could each spend a whole cap: up to N times the cap. So the default depends on how many gateways share the database:
>
> - **The rule.** When more than one gateway is live on the database, an org whose policies set no `on_store_unavailable` is treated as `block`. A team under it can still only tighten, so a team's `allow` does not loosen it. One live gateway keeps the old default, `allow`, unchanged.
> - **Live gateways** are counted from `gateway_heartbeats` as budget claims count them (a heartbeat within its own window, this gateway included), read at startup before the gateway serves and again by every spend resync. During an outage the count last read stands; an outage cannot raise or lower it.
> - **An explicit `allow` still allows**, with more than one live gateway too: the operator chose it. Garmr then logs a warning at startup and again periodically while it holds (naming the orgs by slug), and exposes a metric of how many orgs allow it and how many gateways are live, so the choice is never silent.
> - **What the admin API shows.** The policies read says what this gateway enforces now (as it always has): `block` for an org that set nothing while more than one gateway is live.
> - **Durable mode only.** Ephemeral mode never applies `on_store_unavailable`.
>
> Engineering builds it (pulled forward from milestone 7, where the PRD listed "the safe multi-instance default for `on_store_unavailable`"); the docs that describe the default (`docs/operations.md`, `docs/admin-api.md`) change in the same pull request.

**Rules that no setting changes:**

- **Authentication never fails open.** All active keys are cached in memory and kept current. During an outage only keys created during it are rejected.
- **Every request is recorded.** With `allow` during an outage, ledger writes go to a bounded buffer and are replayed when Postgres returns. If the buffer fills, Garmr logs an error and switches to `block` for the rest of the outage, so spend is never silently lost.
- **An outage is loud.** It produces an error log, a metric (milestone 3) and a flag on the records written during it.
- Overshoot during an `allow` outage can exceed the 5% target. The replayed ledger shows exactly how much.

The other exhaustion actions (switch to a cheaper model, approval workflows) and strict zero-overshoot enforcement remain in milestone 5.

## Consequences

- An organisation can say "never block developers" (`allow`, `alert`), "hard limits always" (`block`, `block`), or anything between.
- `alert` brings the PRD's soft limit forward from milestone 5 into milestone 2a. It costs little, since it's the same accounting without the rejection.
- The bounded buffer is a new component that needs a size limit and tests for replay.

> **Note (2026-11-06, milestone 3):** the outage metric promised above is delivered: `garmr_store_health` (0 up, 1 recovering, 2 down), `garmr_store_down_total`, `garmr_store_unhealthy_seconds`, and the outage buffer gauges (`garmr_outage_buffer_*`). See [operations](../operations.md#metrics).
