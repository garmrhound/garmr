# ADR 0001: Prices come from a versioned catalog, and Garmr computes cost itself

- **Status:** Accepted
- **Date:** 2026-11-05
- **Milestone:** 2a

## Context

Budgets are in dollars, so every request needs a cost. The PRD first said a separate pricing API would "return costs". Organisations add requirements that rule out calling such a service on the request path:

- **Negotiated rates.** Large customers rarely pay list price.
- **Auditability.** Finance must be able to reproduce any charge: which price, effective when.
- **Air-gapped and locked-down networks.** A third-party service in the request path fails security review, and an outage of it would stop the gateway.
- **New models and pricing dimensions.** An unknown model or tier must never be charged $0.

Anthropic's price for a request depends on more than the model: cache-write duration (5 minutes or 1 hour), cache reads, service tier, speed, long-context rates and server tools such as web search.

## Decision

Cost is computed **inside the gateway** from a **price catalog**: data with a version and an effective date for each price. The catalog has three layers; a higher layer overrides a lower one.

| Layer | Source | Purpose |
|---|---|---|
| 1. Built-in | Shipped in each release | Works offline and air-gapped |
| 2. Fetched (later) | A signed catalog published by the pricing API, pulled periodically and cached on disk | Current list prices without upgrading Garmr. The last good copy is kept through outages |
| 3. Organisation overrides | Set through the admin API | Negotiated per-model rates or a discount percentage |

The catalog holds base rates per model and token type (input, output, cache write by duration, cache read) and multipliers for the dimensions that change price. **The model priced is the one Anthropic reports in its response**, never the client's label.

Every ledger entry ([ADR 0002](0002-spend-ledger-postgres.md)) records the catalog version and the override version it was priced with.

A request whose model or pricing dimension is not in the catalog is charged its reservation and flagged, never $0. An operator can choose to block such models instead.

*Update (2026-12-05): one flagged exception now exists. A model sent on by a provider with `unlisted_models = "forward"` that no price book prices settles at $0 with the `unpriced` flag (and `"unpriced": true` in its `usage_detail`), so it can be priced later (milestone 16); its estimate is still held while it runs. Every other unpriced model or dimension is still charged as above ([usage accounting](../usage-accounting.md)).*

The **pricing API's role changes**: it publishes signed catalogs. It never computes costs per request.

## Consequences

- No network call to price a request; pricing adds no latency and has no outage mode.
- Charges are reproducible from the ledger alone.
- Garmr releases must track price changes until layer 2 exists. Overrides cover the gap.
- Milestone 2a builds layers 1 and 3. Layer 2 arrives with the pricing API.

## Alternatives considered

- **Call the pricing API per request.** Rejected: latency, an outside dependency on every request, and a new outage mode.
- **A hand-edited price table only.** Rejected as the only option: every operator would have to track price changes. It survives as layer 3.
