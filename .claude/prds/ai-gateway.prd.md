# Garmr — lean Rust LLM gateway with dollar budgets

*Named after Garmr, the hound that guards the gate of Hel in Norse myth.*

## Problem
Enterprises letting developers use LLMs have no reliable way to say "this developer may spend $X/month and this team $Y/month" and have it enforced. Spend is discovered after the bill arrives, and can't be attributed to people or teams. Existing gateways either lock dollar budgets behind enterprise tiers (Kong, Portkey, agentgateway/Solo), count only tokens (Apigee, agentgateway OSS), or carry a heavy operational and security burden (LiteLLM). The cost of leaving it unsolved: uncontrolled LLM spend and no chargeback to the teams that caused it.

## Evidence
- The author regularly hears this problem directly from enterprise customers in their day-to-day work.
- Customers report being unhappy with LiteLLM. Main complaint: the **CVE and patch burden**, meaning frequent security fixes and a large Python dependency surface to keep patched.
- Competitor research (Nov 2026):
  - Dollar budgets are enterprise-gated in Kong (cost strategy), Portkey (Enterprise/select Pro) and agentgateway (Solo Enterprise).
  - Apigee and the open-source agentgateway enforce tokens only.
  - Envoy and Cloudflare per-user budgets rely on a user ID the client sends.
  - No open-source Rust gateway combines per-developer and per-team dollar budgets in a hierarchy.
  - Some vendor-tier claims in the research came from competitor blogs. Needs validation via a re-check of vendor docs.
- Specific quotes and numbers from customer conversations: TBD. Needs validation via structured notes from the author's customer conversations.

## Users
- **Primary**: Enterprise platform / FinOps teams who give developers access to LLMs and must control and attribute spend per developer and per team.
- **Secondary**: Individual developers, who need to see their own remaining budget.
- **Initial user**: The author, as a solo developer learning Rust and dogfooding the gateway.
- **Not for (MVP)**: Consumer apps billing their own end customers, or teams that need a hosted SaaS. It is also not for LLM experimentation or optimization, which is TensorZero's space.

## Hypothesis
We believe **a lean, single-container Rust gateway with built-in dollar and token budgets per developer and team** will **let platform teams control and attribute LLM spend without LiteLLM's operational and security overhead** for **enterprise platform/FinOps teams**.
We'll know we're right when **3 design partners from the author's customer conversations run it in production**.

## Success Metrics
| Metric | Target | How measured |
|---|---|---|
| Design partners in production | 3 | Direct confirmation from partners |
| Added latency from the gateway | under 5ms p99 (excluding provider time) | Load test against a mock provider |
| Budget overshoot, default mode | no more than 5% over the cap | Concurrency test with simultaneous requests at the cap |
| Budget overshoot, strict mode | 0% | Same test with strict mode enabled |
| Container image size | TBD. Needs validation via benchmark against LiteLLM | Image registry |
| Security patch burden | TBD. Needs a baseline: CVE count and dependency count vs LiteLLM | Dependency audit |

## Requirements

### Identity
- A caller authenticates with a token in the `Authorization` header.
- Once the token is verified, the gateway knows who the developer is, which team they're in, and how much budget each of them has left.
- MVP: the gateway issues its own API keys, each linked to a developer and a team.
- v2: tokens from a company's identity provider (OIDC/JWT), with teams taken from its groups.

### Budgets
- Budgets in **dollars and/or tokens**, per developer and per team. A request must fit within both its developer's budget and its team's budget.
- Each budget resets on its own period: daily, weekly or monthly.
- The action taken when a budget is exceeded is **configurable**:
  - block the request (default);
  - soft limit, which allows the request but alerts;
  - switch to a cheaper model;
  - other actions such as approval or top-up workflows: TBD for post-MVP.
- Enforcement modes:
  - **Default**: fast, best-effort. Simultaneous requests may overshoot slightly, within the target above.
  - **Strict**: optional, with zero overshoot. Not the default.
- Budget limits must hold when several copies of the container run at once.
- Budget data is read from a cache. On a cache miss it is loaded from a backing API.

### Pricing
- Cost is calculated per request from a **per-model price list**. It covers input, output, cached-read and cached-write tokens, plus reasoning and batch tiers where the provider has them.
- In the MVP, prices come from a **separate pricing API**, built by the author, that tracks providers' current published prices and returns costs.
- An organisation can override prices with its own negotiated rates.

### Visibility
- Every response tells the caller how much of their budget is left, through response headers.
- A "my budget" endpoint returns the caller's own and their team's remaining budget.
- Usage logs and metrics are recorded per developer, per team and per model.

### Deployment
- Ships as a **single small container image** that runs with plain `docker run`. Platform-specific targets like Cloud Run or Kubernetes come later.
- The gateway holds no state of its own; shared state lives in the cache and backing API.
- Configured through config files.

### Provider API
- The MVP supports **Anthropic models only**, including streaming responses.
- The gateway accepts **both** request formats: Anthropic's native Messages API and the OpenAI-compatible Chat Completions API.

### Tenancy
- **One company per deployment**: each company runs its own gateway.
- The data model keeps a company (organisation) level above teams, so supporting many companies per deployment later doesn't require a rewrite.

### Constraints
- Written in Rust. The project is also a vehicle for learning Rust.
- Open-source first, with possible commercialisation later.

## Scope
**MVP**: an Anthropic-only gateway in a single container, with gateway-issued keys mapped to developer and team. It enforces dollar and token budgets per developer and team, with reset periods and block-on-exhaustion. Costs come from the pricing API. Remaining budget is reported in response headers and through an endpoint, with usage logs and metrics.

**Out of scope (MVP)**
- Admin UI. Configuration is via files and API.
- Semantic or exact caching of LLM responses. It's a different value proposition, deferred.
- PII and prompt guardrails. Deferred, since vendors like Apigee's Model Armor cover this.
- MCP / A2A proxying. Table stakes for agent gateways, but not core to the budget problem.
- Platform-specific deployment (Cloud Run, Kubernetes CRDs). The target is a generic container first.
- Billing, invoicing, chargeback exports: post-MVP.
- OIDC/JWT and identity-provider groups: v2.
- Providers other than Anthropic: next milestone.
- Strict zero-overshoot enforcement as the *default*. It's available only as an option.

## Delivery Milestones
<!-- Status: pending | in-progress | complete -->

| # | Milestone | Outcome | Status | Plan |
|---|---|---|---|---|
| 1 | Anthropic passthrough | A developer calls Claude through the gateway with a gateway-issued key, including streaming. Usage is logged per developer and team. | in-progress | `.claude/plans/ai-gateway-m1-anthropic-passthrough.plan.md` |
| 2 | Dollar & token budgets | Budgets per developer and team are enforced, with reset periods. Requests are blocked when a budget is used up. Costs come from the pricing API. | pending | — |
| 3 | Budget visibility | Remaining budget appears in response headers and from the "my budget" endpoint. Prometheus metrics. | pending | — |
| 3b | OpenAI-compatible endpoint | OpenAI SDK clients call Claude through `/v1/chat/completions`, streaming included. Budgets apply the same way. | pending | — |
| 4 | Multiple instances | Budgets stay consistent across several running containers. Image published. | pending | — |
| 5 | Configurable actions | Soft limit and switch-to-cheaper-model actions. Strict enforcement mode. | pending | — |
| 6 | More providers | OpenAI and Gemini/Vertex, with fallback between providers. | pending | — |
| 7 | Enterprise identity | OIDC/JWT; teams taken from identity-provider groups. | pending | — |

## Open Questions
- [x] **One company per deployment, or many?** Decided: one company per deployment, with an organisation level in the data model.
- [x] **License**: Decided: Apache-2.0. Paid enterprise features may later ship separately under another license (open core).
- [x] **Request format**: Decided: both Anthropic native and OpenAI-compatible.
- [ ] Where does **spend** live? Budget *definitions* come from cache plus the backing API. Shared running spend across instances needs a home, and that decides how much default mode can overshoot.
- [ ] What happens if the pricing API is unavailable? Fail open (allow requests), fail closed (block), or use the last-known prices?
- [ ] Which model does "switch to a cheaper model" pick, and who configures it?
- [ ] Do developers belong to exactly one team, or can they be in several?
- [ ] Should budgets also apply at organisation level and per project or app, or only per developer and per team?

## Risks
| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| agentgateway or TensorZero add OSS hierarchical dollar budgets first | Medium | High | Ship a narrow MVP fast; differentiate on accuracy, the pricing catalog and leanness |
| Provider prices change or the pricing source breaks | High | Medium | Store prices with versions; use last-known prices as a fallback; allow manual overrides |
| Overshoot in default mode upsets FinOps users | Medium | Medium | Publish the overshoot limit; offer strict mode |
| Personal / legal constraints on the maintainer | TBD | High | Tracked privately in `.claude/private/` (git-ignored). Resolve before public release or commercialisation. |
| Learning Rust slows delivery | High | Medium | Keep the MVP narrow; Anthropic only |
| Solo-maintainer bandwidth | High | Medium | Narrow scope; recruit contributors after the OSS release |

---
*Status: DRAFT. Requirements only; implementation planning pending via /plan.*
