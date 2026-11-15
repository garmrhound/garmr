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
- **Clients** (the software that calls Garmr, on behalf of the users above):
  - **Developer tools**: coding assistants and IDE integrations such as Claude Code, run by a person, one key per developer per team.
  - **Agents**: autonomous workloads with no person behind each request, on managed agent platforms (Google Cloud's agent platform, Amazon Bedrock AgentCore) or self-hosted agent frameworks. Their traffic is sustained and parallel, and a refusal fails a task partway with no one watching.
- **Not for (MVP)**: Consumer apps billing their own end customers, or teams that need a hosted SaaS. It is also not for LLM experimentation or optimization, which is TensorZero's space.

## Hypothesis
We believe **a lean, single-container Rust gateway with built-in dollar and token budgets per developer and team** will **let platform teams control and attribute LLM spend without LiteLLM's operational and security overhead** for **enterprise platform/FinOps teams**.
We'll know we're right when **3 design partners from the author's customer conversations run it in production**.

## Success Metrics
| Metric | Target | How measured |
|---|---|---|
| Design partners in production | 3 | Direct confirmation from partners |
| Added latency from the gateway | loose: under 5 ms p99; strict: under 20 ms p99 (decided 2026-11-06: strict makes a durable reservation before sending). Excluding provider time; Postgres round trip ≤ 1 ms | Load test against a mock provider (`tests/overshoot`) |
| Budget overshoot, strict (the default) | no more than 5% over the cap; only usage above the estimate can overshoot (measured 1.042× with input 20% over the estimate) | Concurrency test with simultaneous requests at the cap (`tests/overshoot`) |
| Budget overshoot, loose | not bounded: everything in flight when the budget runs out still counts. Recorded, not a target (measured 10–11× with 200 requests at once on a $1 cap) | Same test under loose |
| Admission throughput per org | TBD. Needs validation: the request rate of a realistic agent fleet | Load test with many keys in one org against a mock provider |
| Container image size | TBD. Needs validation via benchmark against LiteLLM | Image registry |
| Security patch burden | TBD. Needs a baseline: CVE count and dependency count vs LiteLLM | Dependency audit |

### Capacity (one instance, Postgres round trip ≤ 1 ms)
Decided 2026-11-06 from the 2a Task 13 measurements (`docs/operations.md#capacity`). Several instances come in milestone 4. Adding instances raises settlement and loose throughput, but not strict admissions per org: those take turns on the org's counter rows in Postgres, whatever the instance count.

| Commitment | Target | Measured (2a) |
|---|---|---|
| Sustained requests per second with no lost spend | 500 | ~1,800 settlements/s |
| Strict admissions per second for one org | 250 | ~320 |
| Requests at once on one key, nearly all admitted | 100 | 100: 98%; 50: all |
| Requests in flight | ~12,000 (three quarters of the settlement queue; configurable) | enforced |
| Past any limit | a retryable 503, never silently lost spend | holds while Postgres is up |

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
- Enforcement strategies, chosen per organisation; a team can only tighten (ADR 0004):
  - **Strict** (the default): reserve the request's estimate before sending, refuse if it doesn't fit. Overshoot comes only from usage above the estimate, within the target above. Adds one durable write per request.
  - **Loose**: refuse only once a budget is used up; count the real cost after the response. Faster (one read), but everything in flight when the budget runs out still counts.
- Spend is corrected only through the admin API (refunds, write-offs), never by editing Postgres directly, so every running gateway's counters stay consistent with the ledger.
- Budget limits must hold when several copies of the container run at once.
- Organisations, teams, developers, keys and budgets are managed through Garmr's own **admin API** and stored in Postgres. Each gateway keeps them in an in-memory cache. See ADR 0003.
- Two policies are selectable per organisation, with team overrides (ADR 0004):
  - when the spend store is unavailable: allow (default) or block;
  - when a budget is exhausted: block (default) or alert (soft limit).
- Authentication never fails open, whatever the policy.

### Pricing
- Cost is calculated per request from a **per-model price list**. It covers input, output, cached-read and cached-write tokens, plus reasoning and batch tiers where the provider has them.
- Cost is computed **inside the gateway** from a versioned **price catalog** (ADR 0001): a catalog built into each release, a signed catalog later fetched from the **pricing API** built by the author, and organisation overrides on top.
- The pricing API publishes catalogs. It never computes costs per request, so pricing adds no latency and has no outage mode.
- An organisation can override prices with its own negotiated rates.
- The model priced is the one the provider reports in its response. An unknown model or pricing dimension is never charged $0. Only an operator can make a model free, by configuring an explicit $0 rate for a self-hosted model; token budgets still apply to it.
- A model no provider lists is refused unless the operator sets `unlisted_models = "forward"` on one OpenAI-compatible provider (decided 2026-11-15). A forwarded model that nothing prices is held against token budgets only and recorded at $0, flagged `unpriced`, until back-priced (milestone 13); an org's `on_unknown_model = "block"` still refuses it.

### Visibility
- Every response tells the caller how much of their budget is left, through response headers.
- A "my budget" endpoint returns the caller's own and their team's remaining budget.
- Usage logs and metrics are recorded per developer, per team and per model.

### Deployment
- Ships as a **single small container image** plus **Postgres**, the only persistent dependency (no Redis). Development starts both with `docker compose up` and a seed file. Platform-specific targets like Cloud Run or Kubernetes come later.
- The gateway holds no state of its own; shared state lives in Postgres: an append-only spend ledger, with in-memory counters in each instance (ADR 0002).
- Gateway settings come from config files; organisations, budgets and keys from the admin API.

### Provider API
- The gateway serves **any configured LLM provider** behind one budget model, including streaming. Providers are added one at a time, in the order of the milestone table.
- Each provider's wire format, auth, model IDs and usage dimensions stay at that provider's edge. Budgets, the ledger, policies and rate limits stay provider-neutral.
- Requests route by model name to a configured provider. Fallback is only before the first byte of a response.
- The gateway accepts **both** request formats from clients: Anthropic's native Messages API and the OpenAI-compatible Chat Completions API. Same-format pass-through is exact. Cross-format translation covers only the features both sides support; anything else is refused with a clear error.
- API keys are the security model: gateway keys for developers and agents, service keys for admins. SSO is parked.

### Clients
- A client connects by changing only its base URL and key. No Garmr-specific SDK.
- Developer tools: the docs show how to pin Garmr in a tool's managed settings, so spend can't go around it (a personal subscription, or the tool's own Vertex AI or Bedrock mode). Garmr can't enforce this itself.
- Agents: each agent gets its own key and budget. In the MVP an agent is registered as a developer.
- A refused request returns an error that clients treat as not retryable, so agents stop rather than retry a spent budget.
- Agents that reach Claude through their cloud's own model service (Vertex AI, Bedrock) need those providers (milestone 6).

### Tenancy
- **One company per deployment**: each company runs its own gateway.
- The data model keeps a company (organisation) level above teams, so supporting many companies per deployment later doesn't require a rewrite.

### Constraints
- Written in Rust. The project is also a vehicle for learning Rust.
- Open-source first, with possible commercialisation later.

## Scope
**MVP**: an Anthropic-only gateway in a single container, with gateway-issued keys mapped to developer and team. It enforces dollar and token budgets per developer and team, with reset periods and block-on-exhaustion. Costs come from the pricing API. Remaining budget is reported in response headers and through an endpoint, with usage logs and metrics.

**Out of scope (MVP)**
- Admin UI in the first budget release (2a). It follows as milestone 2c, after admin sign-on and roles (2b).
- Semantic or exact caching of LLM responses. It's a different value proposition, deferred.
- PII and prompt guardrails. Deferred, since vendors like Apigee's Model Armor cover this.
- MCP / A2A proxying. Table stakes for agent gateways, but not core to the budget problem.
- Platform-specific deployment (Cloud Run, Kubernetes CRDs). The target is a generic container first.
- Billing, invoicing, chargeback exports: post-MVP.
- OIDC/JWT and identity-provider groups: v2.
- Providers other than Anthropic: milestones 4 to 10, in the order of the table.

## Delivery Milestones
<!-- Status: pending | in-progress | complete -->

Re-prioritised and confirmed 2026-11-06. Order: budgets stay trustworthy first, then providers are added one at a time, then the operational and UI work. Former numbers are in brackets.

| # | Milestone | Outcome | Status | Plan |
|---|---|---|---|---|
| 1 | Anthropic passthrough | A developer calls Claude through the gateway with a gateway-issued key, including streaming. Usage is logged per developer and team. | complete | `.claude/plans/ai-gateway-m1-anthropic-passthrough.plan.md` |
| 2a | Dollar & token budgets | Budgets per developer and team are enforced, with reset periods, from a Postgres ledger. Costs come from the built-in price catalog with org overrides. Admin API with a bootstrap token and an audit log. Outage and exhaustion policies are selectable, and so is the enforcement strategy: strict (reserve the estimate before sending) or loose (refuse only once a budget is used up, charge after the response). | complete | `.claude/plans/ai-gateway-m2a-budgets.plan.md` |
| 2b | Admin service keys (re-scoped 2026-11-06) | Admin keys issued (with the bootstrap token only), listed and revoked (by any admin credential) through the admin API; otherwise an admin key can do what the bootstrap token can. Hashed at rest, shown once. Audit rows name the key that made each change. Budget import, team-manager and finance roles, dry-run previews, SSO, the CLI and MCP all move to after milestone 12. | complete | `.claude/plans/ai-gateway-m2b-admin-access.plan.md` |
| 3 | Developer visibility [was 3] | Remaining budget in response headers and from the "my budget" endpoint. Prometheus metrics. A refusal the client must not retry, with a clear reason. | complete | `.claude/plans/ai-gateway-m3-visibility.plan.md` |
| 4 | Second provider: OpenAI-compatible upstreams [was 6, first part] | The provider layer: `[[providers]]` in config, a `WireFormat` enum (Anthropic Messages, OpenAI Chat), routing by exact model name, no fallback. A same-format pass-through `POST /v1/chat/completions`, with errors in OpenAI's shape. Models no provider lists go to one provider only if the operator sets `unlisted_models = "forward"`; they are recorded at $0, flagged `unpriced`, until back-priced (milestone 13). Exact OpenAI usage metering, with streamed usage forced on (`stream_options.include_usage`). A stream without usage is uncertain and charged its estimate. Prices are keyed by (provider, model): a dated OpenAI catalog with service tier and long context as price dimensions, and self-hosted rates from config, where an explicit $0 is allowed. Metrics carry a `provider` label. Launch set: OpenAI, vLLM and Ollama (vLLM and Ollama each checked live). DeepSeek and the others follow one at a time, each with a live check. | in-progress | `.claude/plans/ai-gateway-m4-openai-compatible.plan.md` |
| 5 | Cross-format translation [was 3b] | OpenAI-format clients reach Anthropic models, and Anthropic-format clients reach OpenAI-compatible providers, streaming included. Translation covers the features both sides support; anything else is refused with a clear error. Budgets apply the same way. | pending | — |
| 6 | Provider reconciliation [was part of 3] | A report-only job (hourly or daily) compares Garmr's ledger with each provider's usage and cost reports and warns on drift. Anthropic first, then each provider added so far. Provider cost shown beside Garmr's spend. | pending | — |
| 7 | Rate limits per key | Requests and tokens per minute per key, so a runaway agent loop or a leaked key is stopped before it spends. Limits share state across instances once milestone 11 lands. | pending | — |
| 8 | Google Vertex AI [was 6, part] | Claude and Gemini through Vertex AI with service-account auth, so agents on Google Cloud's agent platform are metered. Moved ahead of the rest of the providers (decided 2026-11-06). | pending | — |
| 9 | Amazon Bedrock [was 6, part] | Claude and other models through Bedrock's Converse API with SigV4 signing. | pending | — |
| 10 | Routing strategies, fallback and cheaper-model action [was 5 and 6; strategies added 2026-11-15] | Routing becomes **strategies** an admin chooses per org, team or route. A model may be served by more than one provider; today's rule of one provider per model per format gives way to a strategy's choice. **Built-in strategies:** static (today's exact-name routing), weighted, health-aware (recent errors, latency and 429s), cost-aware (the cheapest healthy provider of the same model), budget-aware (a cheaper priced alias near a budget limit), and fallback, only before the first byte. **Composition:** strategies combine where it makes sense, for example a fallback chain over health-aware weighted providers, and nonsensical combinations are refused when loaded. **Custom strategies:** admins can write their own. Every strategy is a file that can be kept in git, validated before use, and loaded or reloaded by an admin when needed, with a dry run that shows where sample requests would go. Every strategy respects budgets: it never routes to a provider or model with no price unless `unlisted_models` allows it, and a cheaper-model action never costs more than the original. Approval and top-up workflows stay parked. Design to be done when this milestone starts (see Open Questions). | pending | — |
| 11 | Deployment and scale-out [was 4] | Gateway and admin as separate binaries and images, with separate Postgres roles. `PORT` support and readiness after the snapshot loads. Cloud Run guide. Multiple instances with shared rate limits and outage counters (leases). | pending | — |
| 12 | Control-plane UI [was 2c] | Server-rendered web UI inside the admin service: organisations, teams, developers, keys, budgets, price overrides, policies, reconciliation, and the audit log. | pending | — |
| 13 | Back-pricing unpriced usage | When prices for a previously unpriced model become available (a catalog update or a price override), re-price the ledger's settle entries flagged `unpriced` (forwarded models recorded at $0, milestone 4), move the dollar spend counters by the difference, write one audited adjustment entry per request (append-only, never editing the settle entry), and report what changed. | pending | — |
| Parked | SSO and roles for humans [was 2b, 7]; `garmr admin` CLI; MCP server; developer-side identity (OIDC) | Not on the path to multi-provider budgets. Revisit when there are real users who need them. API keys are the security model until then. | parked | — |

## To check later (as of 2026-11-15)

Open items when this session ended. Start the next session here.

**Milestone 4: still to do before it is complete**
- **Task 12 has not started.** It covers:
  - a milestone-wide Rust review and security review of `069dff2..HEAD`, with every CRITICAL or HIGH finding verified adversarially, then fixed, and the rest recorded;
  - full validation, plus `scripts/check-diagrams.sh` and `PROVIDER=all scripts/live-openai-compatible.sh`;
  - closing the PRD row and the plan.
- **Anthropic smoke test (run by the user, a few tokens):** `ANTHROPIC_API_KEY=... scripts/smoke-test.sh`. Tasks 2, 3 and 8 refactored the `/v1/messages` path. The test suite is green, but nothing has been checked against the real Anthropic API since milestone 3.
- **OpenAI live pass (run by the user, a few tokens):** `OPENAI_API_KEY=... scripts/live-openai-compatible.sh`.
  - It checks `gpt-6-luna`, and a forwarded `gpt-5.4-nano` recorded at $0 and flagged `unpriced`.
  - It hasn't run yet: the account returns `credit_balance_exhausted`, even for a direct call to OpenAI. Check the organisation, the project limits and data sharing (for the free daily tokens).
  - Until it runs, the OpenAI path has been tested only against fakes, though the prices were checked against OpenAI's pages.

**Housekeeping for the user**
- Revoke both OpenAI keys pasted into the 2026-11-15 session (the first was already invalid). Set keys in your own shell from now on.
- vLLM on port 8000 was restarted by an agent as a background process of that session after it ran out of GPU memory. Restart it from your own terminal if it isn't running.
- `scripts/smoke-test.sh` may break one admin request under macOS's built-in bash 3.2: an inline JSON body inside a nested `$( … )`. The live script was fixed for this. The smoke test passed for the user before, so their `bash` is likely newer. Unverified.

**Deferred from milestone 4** (details in the plan's Review follow-ups)
- Dollar budgets don't cap forwarded unpriced models until milestone 13. Token budgets do.
- The seed file and the admin service still accept rate overrides for OpenAI Chat providers. They are ignored with a warning, so spend is never undercounted.
- The estimate's bytes ÷ 3 can under-count dense input (CJK, base64). Settlement is exact.
- OpenAI's 10% regional-processing uplift isn't priced.
- Re-check on Ollama upgrades that `num_predict` doesn't override `max_tokens`. Check `n_predict` before enabling any llama.cpp-style provider.
- A request too large for what is left of a budget is refused as "budget exhausted" even when the budget isn't used up. This is existing wording.
- `AppState::new` should take `Upstream` by value.

**Carried over from earlier milestones**
- Two loose `settle_pg` tests are intermittent under full parallel load. The hypothesis is that the Docker VM clock is ahead of the host's; this is unconfirmed.
- Move `LogThrottle` out of `auth`.
- Per-key endpoint limiting (milestone 7).
- The CLAUDE.md wording "`Outage::stats` (one lock)" is slightly inaccurate.

## Open Questions
- **Routing strategies (milestone 10).** Decide when that milestone starts:
  - **The custom-strategy format:** declarative TOML or YAML rules, an embedded script (Rhai or Lua), or WebAssembly. Each trades power against safety, sandboxing and determinism.
  - **The strategy contract:** what a strategy may read (request facts, model, identity, budget remaining, provider health and prices) and what it returns (an ordered list of provider and model choices).
  - **Composition:** which built-ins combine, and in what order (filter, rank, choose, fall back).
  - **Loading:** from files in git via config, via the admin API, or both. Versioned and audited like price overrides, with rollback.
  - **Scope:** where a strategy attaches (gateway, org, team, key or route) and which one wins.
  - **Shared health state across instances:** milestone 11 leases.
  - **Testing:** a dry-run endpoint and a replay of recent ledger requests.
- [x] **One company per deployment, or many?** Decided: one company per deployment, with an organisation level in the data model.
- [x] **License**: Decided: Apache-2.0. Paid enterprise features may later ship separately under another license (open core).
- [x] **Request format**: Decided: both Anthropic native and OpenAI-compatible.
- [x] Where does **spend** live? Decided: an append-only ledger in Postgres with in-memory counters; leases across instances in milestone 4 (ADR 0002).
- [x] Where are budgets defined? Decided: an admin API backed by Postgres (ADR 0003).
- [x] What happens if the pricing API is unavailable? Decided: nothing. Costs are computed locally from the catalog; a fetched catalog keeps its last good copy (ADR 0001).
- [x] Should an outage or an exhausted budget block developers? Decided: both are selectable policies (ADR 0004).
- [ ] Which model does "switch to a cheaper model" pick, and who configures it?
- [x] Do developers belong to exactly one team, or can they be in several? Decided: a developer can be in several teams, with one key per team. The team charged is the key's team (ADR 0003).
- [x] When does the admin UI land? Decided: milestone 2c, after 2b. It manages everything the admin API does, including ADR 0004's policies.
- [ ] Should budgets also apply at organisation level and per project or app, or only per developer and per team?
- [ ] Should the **Vertex AI provider** move ahead of milestone 6? Agents on Google Cloud's agent platform usually reach Claude through Vertex AI, which Garmr can't meter until then.
- [ ] Should agents get a **first-class non-human identity** (a service principal with its own key rotation and audit name), instead of being registered as developers?
- [ ] Should spend be **attributable below the key**, per end user or per agent run? A client-sent label could be used for reporting, but never for enforcement (the weakness noted in Evidence).
- [ ] Where does **rate limiting** land? Runaway agent loops and leaked keys make it more urgent than for people.
- [ ] Which endpoints besides `POST /v1/messages` should pass through (token counting, model list, batches, files)? Decided by what Claude Code and the agent SDKs actually call.

## Risks
| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| agentgateway or TensorZero add OSS hierarchical dollar budgets first | Medium | High | Ship a narrow MVP fast; differentiate on accuracy, the pricing catalog and leanness |
| Provider prices change or the pricing source breaks | High | Medium | Store prices with versions; use last-known prices as a fallback; allow manual overrides |
| Overshoot under loose upsets FinOps users | Medium | Medium | Strict is the default; publish loose's overshoot; teams can only tighten |
| One org's strict admissions take turns on its counters (~300/s at a 1 ms round trip), however many instances run | Medium | High | One-statement reservation next; leases in milestone 4; loose for very large orgs |
| Personal / legal constraints on the maintainer | TBD | High | Tracked privately in `.claude/private/` (git-ignored). Resolve before public release or commercialisation. |
| Clients go around the gateway (personal subscriptions, a tool's Vertex AI or Bedrock mode, direct API keys) | High | High | Document managed settings that pin Garmr; recommend that the provider's API keys are held only by Garmr, plus egress rules |
| Agent fleets exceed one org's admission throughput | Medium | High | Measure in 2a Task 13; batch settlements, shard the org counter or use loose; leases in milestone 4 |
| Learning Rust slows delivery | High | Medium | Keep the MVP narrow; Anthropic only |
| Solo-maintainer bandwidth | High | Medium | Narrow scope; recruit contributors after the OSS release |

---
*Status: DRAFT. Milestones 1, 2a, 2b and 3 complete. Milestone 4 (a second provider: OpenAI-compatible upstreams) is in progress: Tasks 1 to 11 and 8b are done, and vLLM and Ollama are checked live. Task 12 (the final review), the Anthropic smoke test and the OpenAI live pass are pending; see "To check later". Design decisions are in `docs/adr/`; milestone 4 is planned in `.claude/plans/ai-gateway-m4-openai-compatible.plan.md`.*
