# Garmr internals

Diagrams and guides for how Garmr works, drawn from the code as of milestone 4b (OpenAI-compatible providers, ephemeral mode). They are [Mermaid](https://mermaid.js.org/): GitHub renders them in place, and so do VS Code (with a Mermaid extension) and most Markdown viewers.

| Document | What it explains |
|---|---|
| [Your first contribution](first-contribution.md) | A guide for newcomers: what Garmr is, what you need, running the tests, where things live, how a change gets in, two worked examples (a small CLI fix, and adding a provider), and what happens after you open a pull request. |
| [Architecture](architecture.md) | System context, modules and their dependencies, the router and middleware stack, core types, and where milestone 2 plugs in. |
| [Request flow](request-flow.md) | Sequence diagrams for every path a request can take: success, streaming, auth failure, upstream errors, timeouts and client disconnects. |
| [Usage accounting](usage-accounting.md) | How tokens are counted: choosing a meter, the SSE parser, the exactly-once usage record, and when usage is marked "uncertain". |
| [Data model](data-model.md) | The Postgres tables for orgs, keys, budgets, spend and audit, a request's ledger entries, the rules the database enforces, and change notices. |
| [Operations](operations.md) | Key provisioning, the admin API, startup, graceful shutdown, budget store outages, capacity and sizing, running more than one instance, deployment topology and the container build. |
| [Admin API guide](admin-api.md) | Running the control plane task by task: keys, people, budgets, policies, prices, spend and the audit log. |
| [Connecting clients](clients.md) | Pointing Claude Code, the SDKs and agents at Garmr, keeping developers from going around it, and what doesn't work yet. |
| [Admin API spec](admin-api.openapi.yaml) | OpenAPI 3.1 description of every admin route, body and error. A test keeps it equal to the router. |
| [Limitations](limitations.md) | What Garmr doesn't do yet, and where it is weaker than it may look: read before deploying. |
| [Platforms](platforms.md) | Container platform settings that break Garmr (CPU throttling, scale to zero, poolers, shutdown time) and what to set instead. |
| [Glossary](glossary.md) | The words Garmr uses: org, team, member, membership, key, budget, enforcement, policy, provider, unlisted and unpriced, and the four names reserved for milestone 8. |
| [Deprecations](deprecations.md) | Every renamed name still read as an alias until Garmr 1.0, how each warns, what was renamed with no alias, and what keeps its old name. |
| [Benchmarks](benchmarks.md) | How much latency Garmr adds, measured against a stub upstream under strict and loose: the method, how to rerun it, and recorded results with their hardware. |
| [Gateway audit](audit.md) | How far spend goes past a cap under a burst, and how close the recorded cost is to the true cost on cache-heavy and reasoning workloads, against a stub provider and a fixed price table: the method, the scenarios, how to rerun it, and the latest results. |
| [Decisions](adr/README.md) | Architecture decision records: pricing, the spend ledger, the control plane, and outage and exhaustion policies (milestone 2), the `[[extensions]]` draft (proposed, milestone 5), one model from several providers (proposed, milestone 8), admission from memory (milestone 5a) and what stays open. |
| [AI assistance](ai-assistance.md) | The policy on AI-assisted contributions: allowed, disclosed in the pull request, and the contributor owns, understands and tests every line. |
| [Logo and brand assets](../assets/brand/README.md) | Logo and brand assets: the logo, mark, avatar, favicons and social preview in `assets/brand/`, with the colours and how to use them. |

When the code changes, update the diagram in the same commit. A diagram that disagrees with the code is worse than none.
