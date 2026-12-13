# Architecture decision records

Each record explains one decision: the context, what was decided, the consequences and the alternatives turned down. Records are not edited after acceptance. A changed decision gets a new record that supersedes the old one.

Vocabulary: ADRs 0002 to 0004 were written before the vocabulary freeze (milestone 4b) and say "developer" for what is now a **member**, "unknown model" for an **unpriced** one, and `charge_reservation` for `hold_estimate`. They keep the words of their day; the [glossary](../glossary.md) and [deprecations](../deprecations.md) map them to today's.

| # | Decision | Status |
|---|---|---|
| [0001](0001-price-catalog.md) | Prices come from a versioned catalog, and Garmr computes cost itself | Accepted |
| [0002](0002-spend-ledger-postgres.md) | Spend is an append-only ledger in Postgres, with an in-memory cache | Accepted |
| [0003](0003-control-plane-admin-api.md) | Organisations, keys and budgets are managed through an admin API backed by Postgres | Accepted (its planned single sign-on, roles and web UI superseded by 0008) |
| [0004](0004-failure-and-exhaustion-policy.md) | What happens on an outage and on an exhausted budget are separate, selectable policies | Accepted |
| [0005](0005-extensions-config.md) | Operators add their own code as `[[extensions]]` entries, each granted explicit capabilities | Accepted (2026-12-13, amended for milestone 5c) |
| [0006](0006-one-model-many-providers.md) | One model from several providers is named once, and clients reach a provider only through aliases the operator declares | Proposed (milestone 8) |
| [0007](0007-admission-from-memory.md) | Durable mode admits from memory, with Postgres as the record and the coordinator; no external counter store | Accepted (to be built in milestone 5a) |
| [0008](0008-what-stays-open.md) | What stays open is everything needed to enforce and audit spend; single sign-on with roles and an admin UI are not planned in this project | Accepted |
| [0009](0009-mcp-gateway.md) | The MCP gateway authorises tool calls on the intersection of the delegation chain, counts them in calls, and never passes a token through | Proposed (draft, milestone 17) |
