# Plan: one binary, two gateways on a shared core

*Status: proposed by Product on 2026-12-14, on the board's architecture decision `board-20261214-split-architecture` (approved 14 December 2026, 10:44 pm Sydney: "I like this architecture better"). Under the board's architecture rule (14 December) this plan and its ADR change go back to the board before they merge. Engineering may object on correctness or safety; anything else changes by a pull request to this file.*

Sources: [ADR 0009 section 8](../../docs/adr/0009-mcp-gateway.md) (the design and its component diagram: this plan slices it and adds nothing to it); the architecture review of 14 December 2026 (risks 3 and 7, section 4.2 on separability), which the CEO holds; the milestone 17 plan (`ai-gateway-m17-mcp.plan.md`).

## Summary

Garmr stays one binary. It runs a **model gateway** (today's kernel, providers, pricing and budget engine), an **MCP gateway** (milestone 17's own handler, behind the `mcp` feature), or both, and starts each only when it is configured. Both sit on a **shared core**: identity (keys, memberships, grants, the caller check) and audit (the outbox, usage log line, metrics, decision records), plus the listeners, admin API, config and banner. An operator who wants only MCP runs no budget machinery; one who wants only model budgets builds without `mcp` and gets no MCP code or MCP-only tables. Nothing about how model requests are admitted, priced, held or settled changes.

## Why now

The review found that MCP can't run today without standing up the whole budget runtime (`main.rs` builds providers, the budget gate, the outage buffer, the resync, the reaper and the ledger writer unconditionally; the outbox requires a money consumer; the snapshot bundles keys with price books), and that the MCP handler was planned as a third endpoint on the model kernel, whose phases include admission. The board's 14 December decision that tool calls have nothing to do with budgets makes that coupling pure cost. Splitting now, while milestone 17 is behind a feature and before slice 6 turns it on, is cheaper than after.

## What does not change

- Model requests: the kernel's phases, admission, the settlement guarantee, pricing, the ledger, the outage policies, the response headers. No benchmark cell may move past the 5a plan's bar.
- The first run: with no config, or a config with no provider and no MCP server, Garmr starts the model gateway exactly as today.
- One binary, one image, one config file, one admin API (`docs/admin-api.openapi.yaml`, MCP routes marked `x-garmr-feature: mcp`).
- Merged migrations. 0009 (`allowlist_grants`) is core: it is the allowlist model 6a extends to models. 0010 and 0011 (its drop, #151) stay where they are.

## Tasks

Each task is its own pull request, tested first (RED, then GREEN), with its acceptance tests named in the body. Order: 1 and 2 after #132 (slice 2) merges; 3 and 4 in any order after 1; 5 with the last of them. All before milestone 17's slice 6 turns `mcp` on by default. None of it reorders stream A: Dan takes tasks 2 and 4 after 5c's task 4 (#157).

### Task 1: start each gateway only when configured (Antigravity lane; Dan sees it first; Rosa reviews: it changes the outbox and `config`)

- `main` starts the core always, the model gateway when a model provider is configured or when no MCP server is (so today's configs are unchanged), and the MCP gateway when `[[mcp_servers]]` has an entry in a build with `mcp` (ADR 0009 section 8's table).
- Without the model gateway: no providers, catalogs or price books, no budget gate, outage buffer, backlog, ledger writer, spend resync (no `gateway_heartbeats` row), hold reaper, two-zone claims or money consumer, and none of their connection pools; `/v1/messages`, `/v1/chat/completions`, `/v1/models`, `/garmr/v1/budget` and `/garmr/v1/estimate/*` are not mounted and answer the gateway's 404.
- `Outbox::gateway` takes the money consumer as an option; with the model gateway on, it ignores `tool_call` as today.
- The banner gains a `gateways` line (`model`, `mcp` or both) and `garmr check` prints the same. In MCP-only mode the banner leaves out the `hard cap` and `decisions` lines that describe the budget store, or says they don't apply.
- **Acceptance:** `an_mcp_only_gateway_starts_no_budget_task_or_pool` (durable: no heartbeat row written within three resync intervals, the store's connection count is the core's alone), `an_mcp_only_gateway_serves_a_tool_call_and_records_it` (durable and ephemeral), `an_mcp_only_gateway_answers_404_on_the_model_routes`, `a_config_with_no_provider_and_no_mcp_server_starts_the_model_gateway_as_today`, and `garmr check`'s new line in `tests/it/init_check/`.

### Task 2: split the control snapshot into identity and spending rules (Dan; Rosa reviews)

- `ControlSnapshot` becomes two parts: identity (usable keys, memberships, grants) and spending rules (each org's budgets, policies and `PriceBooks`). One repeatable-read transaction still loads both and the cache swaps them together; the spending rules are loaded only when the model gateway runs.
- The caller check and the MCP allowlist read only the identity part; admission, settlement and the budget reads only the spending rules (plus the identity they are given).
- The reload hook (`ControlCache::on_replace`, which closes the far zone's claims) fires only when the spending rules changed. A new key or grant no longer closes every claim (the review's risk 9, first half).
- **Acceptance:** `a_key_and_its_org_s_rules_come_from_the_same_reload`, `a_reload_that_adds_only_a_key_keeps_the_far_zone_s_claims`, `a_reload_that_changes_a_budget_closes_the_far_zone_s_claims`, and every existing `settle_pg::` and `budget_pg::` suite green.

### Task 3: MCP-only migrations behind the feature (whoever adds the first MCP-only table; Rosa reviews)

- No MCP-only table exists or is planned, so nothing is built now. The rule, from ADR 0009 section 8: a table only the MCP gateway uses goes in `migrations/mcp/`, embedded and run only with `mcp`, after the core set, versions from 1000001, both migrators with `ignore_missing`; no core table references an MCP one.
- The pull request that adds the first such table also adds: `a_build_without_mcp_embeds_no_mcp_migration`, `the_core_and_mcp_migrators_share_one_history_in_either_order` (core then MCP, and an MCP build's database opened by a build without it), and a schema test asserting no foreign key from a core table to an MCP table. If sqlx 0.8 can't share the history table, the MCP set gets its own table, and the pull request says so.
- Until then, `tests/it/layout.rs` gains one check: no file in `migrations/` creates a table whose name starts `mcp_`, so an MCP-only table can't land in the core set by accident.

### Task 4: the core imports neither gateway (Dan; Rosa reviews)

- Break the `budget` and `record` cycle (the review's risk 7): the usage record and the completed event sit below `budget`, and the cost a record settles at is computed by the model gateway's consumer side, not inside `record`. Break `admin`, `control` and `store`'s ring the same way (`FORBIDDEN_CHANGE_SQLSTATE` and `is_unavailable` out of `store`, the seed-to-snapshot conversion out of the cycle).
- `tests/it/layout.rs` gains the module rule as data: the core's modules (named in the test) import nothing from `mcp` or from the model gateway's (`proxy`, `budget`, `pricing`, `metering`, `provider`, and the store's gate, counters, ledger, writer, outage, resync, reaper, claims, far zone and two zone); `mcp` imports nothing from the model gateway (the guard of #154, kept). `CLAUDE.md`'s dependency paragraph and `docs/architecture.md` say the same.
- **Acceptance:** the layout test fails on today's `main` and passes after; `cargo test --lib`, the `it` suite and the bench's relative bar unchanged.

### Task 5: the docs (with the last task; Hugo reviews, docs only)

- `docs/architecture.md`: the component diagram of ADR 0009 section 8 and the module layering. `docs/operations.md`: which gateway starts when, and what an MCP-only deployment runs (and that its database still has the model gateway's tables, empty). `CLAUDE.md`'s module map: the core, the two gateways, and the `mcp` and `config/mcp_servers.rs` rows (the m17 plan's follow-up). Nothing public names MCP before slice 6 (the m17 plan's rule): until then these lines sit behind the feature's wording or wait for slice 6's docs pull request.

## Not done

- Two binaries (ADR 0009, Alternatives considered).
- Moving the model gateway's tables out of the core set: it needs edits to merged migrations.
- Any budget, price or ledger change for MCP (ADR 0009 section 4).
- A crate split: dropped with milestone 18 (the board, 2026-12-14). The layout test in task 4 holds the layering instead.

## Kill rules

- If a task needs a change to the kernel's phases, the settlement guarantee or how a model request is admitted, it stops and the question comes to Product with Dan's view.
- If any bench cell misses the 5a plan's relative bar after task 2 or 4, that task's pull request does not merge until it is within it.

## Review follow-ups

(none yet)
