# Garmr internals

Diagrams of how Garmr works, drawn from the code as of milestone 1. They are [Mermaid](https://mermaid.js.org/): GitHub renders them in place, and so do VS Code (with a Mermaid extension) and most Markdown viewers.

| Document | What it explains |
|---|---|
| [Architecture](architecture.md) | System context, modules and their dependencies, the router and middleware stack, core types, and where milestone 2 plugs in. |
| [Request flow](request-flow.md) | Sequence diagrams for every path a request can take: success, streaming, auth failure, upstream errors, timeouts and client disconnects. |
| [Usage accounting](usage-accounting.md) | How tokens are counted: choosing a meter, the SSE parser, the exactly-once usage record, and when usage is marked "uncertain". |
| [Data model](data-model.md) | The Postgres tables for orgs, keys, budgets, spend and audit, a request's ledger entries, the rules the database enforces, and change notices. |
| [Operations](operations.md) | Key provisioning, the admin API, startup, graceful shutdown, budget store outages, deployment topology and the container build. |
| [Admin API spec](admin-api.openapi.yaml) | OpenAPI 3.1 description of every admin route, body and error. A test keeps it equal to the router. |
| [Decisions](adr/README.md) | Architecture decision records: pricing, the spend ledger, the control plane, and outage and exhaustion policies (milestone 2). |

When the code changes, update the diagram in the same commit. A diagram that disagrees with the code is worse than none.
