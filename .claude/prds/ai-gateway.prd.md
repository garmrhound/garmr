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
- AI-gateway demand: cost control and chargeback ranked first. https://www.linuxfoundation.org/press/state-of-finops-survey-ai-value-and-skills-top-priorities-as-finops-matures-across-technology-value-98-manage-ai-90-saas-64-licensing-48-data-center-1
- Identity and attribution: only 47% of CISOs can identify all their agents (Okta, 2026). https://www.okta.com/newsroom/articles/global-ciso-insights-2026/
- The EU AI Act asks deployers to keep logs at least 6 months (Article 26(6)). https://artificialintelligenceact.eu/article/26/
- Anthropic's Claude apps gateway is the closest competitor for coding-agent buyers. https://code.claude.com/docs/en/claude-apps-gateway
- DevX drives adoption, but rarely alone (checked 2026-11-15). Redis's creator credits its zero-config start and a hello world in 5 minutes (https://oldblog.antirez.com/print.php?postid=201). Ollama won on ease of use, running the same engine as llama.cpp (https://sleepingrobots.com/dreams/stop-using-ollama/, a critic's blog).
- Counter-examples: git, nginx and Kubernetes beat friendlier rivals on network effects, performance and ecosystem (https://github.blog/open-source/git/git-turns-20-a-qa-with-linus-torvalds/). Caddy, with automatic HTTPS, holds under 1% of sites against nginx's 31% (https://w3techs.com/technologies/overview/web_server).
- Enterprises increasingly gate tools chosen bottom-up: only 11% let engineers push self-chosen tools to production (Battery Ventures, 2023, a VC survey: https://techcrunch.com/2023/05/30/have-enterprise-buyers-finally-soured-on-bottoms-up-tech-sales/). DevX gets Garmr evaluated; correctness, audit and controls get it bought.
- Enterprise price sensitivity (a video interview with a software vendor's CEO, 27:13–28:10; one CEO's opinion, noted 2026-11-16, URL TBD): large enterprises now ask which model is used where, which features consume tokens and where to switch, because LLM spend is a growing budget line. Supports attribution by app or feature as well as by person and team.
- Build or buy (same interview and caveat, 30:01–31:30): companies at the speaker's company's scale build routing and gateway in-house, with a sizeable team. Third-party gateways suit smaller firms and firms where technology is not the core skill. Narrows who Garmr is for.
- Model provenance (same interview and caveat, 17:44–18:31): the speaker's company runs open-weight models but no Chinese models in production, because some customers object. Supports model allowlists by attribute, not only by name.

## Users
- **Primary**: Enterprise platform / FinOps teams who give developers access to LLMs and must control and attribute spend per developer and per team.
- **Secondary**: Individual developers, who need to see their own remaining budget.
- **Initial user**: The author, as a solo developer learning Rust and dogfooding the gateway.
- **Clients** (the software that calls Garmr, on behalf of the users above):
  - **Developer tools**: coding assistants and IDE integrations such as Claude Code, run by a person, one key per developer per team.
  - **Agents**: autonomous workloads with no person behind each request, on managed agent platforms (Google Cloud's agent platform, Amazon Bedrock AgentCore) or self-hosted agent frameworks. Their traffic is sustained and parallel, and a refusal fails a task partway with no one watching.
- **Not for (MVP)**: Consumer apps billing their own end customers, or teams that need a hosted SaaS. It is also not for LLM experimentation or optimization, which is TensorZero's space. Nor is it for large technology companies that staff their own gateway team (see Evidence).

## Hypothesis
We believe **a lean, single-container Rust gateway with built-in dollar and token budgets per developer and team** will **let platform teams control and attribute LLM spend without LiteLLM's operational and security overhead** for **enterprise platform/FinOps teams**.
We'll know we're right when **3 design partners from the author's customer conversations run it in production**.

## Success Metrics
| Metric | Target | How measured |
|---|---|---|
| Design partners in production | 3 | Direct confirmation from partners |
| First proxied request (developer experience, top priority) | Within 5 minutes and 3 commands, starting from `docker run` | Timed run-through on a clean machine |
| Added latency from the gateway | soft cap (formerly `loose`): under 5 ms p99; hard cap (formerly `strict`): under 20 ms p99 (decided 2026-11-06: the hard cap makes a durable reservation before sending). Both are per request, one request at a time on a budget (decided 2026-11-15); concurrent requests on one budget queue on its counter rows, are reported separately in `docs/benchmarks.md`, and get their own target in milestone 5 with the reservation redesign. Excluding provider time; Postgres round trip ≤ 1 ms | Load test against a mock provider (`tests/overshoot`) |
| Budget overshoot, hard cap (the default) | no more than 5% over the cap; only usage above the estimate can overshoot (measured 1.042× with input 20% over the estimate) | Concurrency test with simultaneous requests at the cap (`tests/overshoot`) |
| Budget overshoot, soft cap | not bounded: everything in flight when the budget runs out still counts. Recorded, not a target (measured 10–11× with 200 requests at once on a $1 cap) | Same test under soft cap |
| Admission throughput per org | TBD. Needs validation: the request rate of a realistic agent fleet | Load test with many keys in one org against a mock provider |
| Container image size | TBD. Needs validation via benchmark against LiteLLM | Image registry |
| Security patch burden | TBD. Needs a baseline: CVE count and dependency count vs LiteLLM | Dependency audit |

### Capacity (one instance, Postgres round trip ≤ 1 ms)
Decided 2026-11-06 from the 2a Task 13 measurements (`docs/operations.md#capacity`). Several instances come in milestone 7. Adding instances raises settlement and soft-cap throughput, but not hard-cap admissions per org: those take turns on the org's counter rows in Postgres, whatever the instance count.

| Commitment | Target | Measured (2a) |
|---|---|---|
| Sustained requests per second with no lost spend | 500 | ~1,800 settlements/s |
| Hard-cap admissions per second for one org | 250 | ~320 |
| Requests at once on one key, nearly all admitted | 100 | 100: 98%; 50: all |
| Requests in flight | ~12,000 (three quarters of the settlement queue; configurable) | enforced |
| Past any limit | a retryable 503, never silently lost spend | holds while Postgres is up |

## Requirements

### Developer experience (top priority)

DevX is the top priority **for adoption**. Every milestone is judged on it. It never trumps correctness or controls: developers try a gateway, platform and finance teams buy it (see Evidence).

- **Target:** a first proxied request within 5 minutes and 3 commands, starting from `docker run`. Tracked as a success metric (see Success Metrics). Measured in CI by a script that starts from a fresh clone.
- **Drop-in compatibility:** existing OpenAI and Anthropic SDKs work by changing only `base_url` and the key; the quickstart is no longer than LiteLLM's (about 10 lines).
- **Zero-dependency start:** no Postgres, no config file and no particular provider required.
- **Every error says what to do next.** Refusals carry a stable reason code, the request ID and, for budgets, the reset time, in both error shapes.
- **Copy-paste first.** The README opens with a 60-second quickstart, followed by integration snippets: OpenAI and Anthropic SDKs in Python and TypeScript, Vercel AI SDK, LangChain, OpenAI Agents SDK, Claude Agent SDK, Claude Code and Cursor. Caveats live in `docs/limitations.md`.
- **One vocabulary for users,** kept separate from internal terms (see the glossary below).
- **Sane, safe defaults,** with loud warnings for anything ephemeral.

### Architecture: a request kernel with modules

Redesigned 2026-11-15. The core is a small request kernel. Budgets, pricing, rate limits, providers and identity are modules that plug into named slots. Milestone 5 builds it.

- **The kernel** knows nothing about dollars, budgets, prices or any provider. It provides:
  - **Phases.** Every request runs `authenticate → read → route → admit → send → observe stream → complete → record`. The kernel fixes this order.
  - **Typed request context.** The context has sections for identity, request facts, route, usage and outcome. Each section is owned by one module. Other modules get read-only views. Each module declares what it reads. For example, budgets read identity, route and usage. A missing dependency fails at startup.
  - **A compiled plan per org or team.** The chosen modules form a pipeline. It is built once into an immutable plan, and swapped whole on reload, as `ControlSnapshot` is today. Each plan is validated on load, versioned and audited, and can be rolled back. A bad reload never affects requests in flight. Admins load strategies and policies this way.
  - **Streaming pass-through.** Bytes reach the client unbuffered. Modules can observe the stream but never hold it up.
  - **The settlement guarantee.** Every hold a policy takes is settled, or expired, exactly once. Each store backend gives this in its own way:
    - **Memory** (ephemeral mode, milestone 4b): exactly once within one process. A crash loses holds and spend together.
    - **Postgres**: exactly once across crashes, through three mechanisms:
      - settles are idempotent, keyed on the request id and enforced by a unique constraint in Postgres;
      - every hold has a TTL;
      - a reaper settles expired holds at their estimate.

    If a later policy's `admit` fails, the earlier holds are released. Deterministic simulation tests prove the guarantee by injecting failures at every await point.
  - **One "request completed" event per request.** It goes through a bounded outbox. The ledger, metrics and logs are consumers, and so are audit and OTel later. Consumers that touch money apply it idempotently.
  - **Decision records.** Every phase records why: "routed to X because…", "refused by Y because…". These go to spans and audit, and later power routing dry runs.
  - **The registry and isolation.**
    - Modules are chosen by name in config.
    - Every slot has its own timeout and failure rule.
    - A library extension that panics or times out fails its own request, never the process.
- **Modules plug into slots.**

  | Slot | Modules now | Later |
  |---|---|---|
  | Wire format | Anthropic, OpenAI Chat. Each reads requests, rewrites bodies and parses usage. | Bedrock, Vertex (milestone 8) |
  | Caller check | Gateway API keys | JWT/OIDC (6), ID-JAG (parked) |
  | Policy: `admit` before sending, `settle` after | Budgets (dollars and tokens), rate limits per key (both milestone 5) | Model allowlists (6), guardrails (10) |
  | Sinks and exporters | Postgres ledger, logs, metrics | Audit, OTel, webhooks (9) |
  | Router | One phase, exact name | Strategies (12); the trait is defined then |

  The policy order is allowlists → rate limits → guardrails → budgets, cheapest first. Money is held only when everything else passes. Config order applies within each group.

  The router and guardrail exist as kernel phases now. Their traits are designed in milestones 12 and 10, when they have real implementations. No abstraction before its second use.
- **Shared services.** Pricing (cost from usage and a price book) is a module that budgets, logging and reconciliation use. It is not part of the kernel. The Postgres store is another shared service.
- **Capabilities.**
  - Each extension declares what it needs, such as reading prompt text, reading identity or redacting messages. The operator grants these in config, and the kernel enforces them.
  - No extension ever receives provider keys or gateway keys.
  - Extensions cannot skip or change the hold, settle or record steps.
  - **Not a security boundary for linked code.** The capability checks bind callouts (B), which run in their own process. For a linked Rust extension (the SDK, A) they are not a security boundary: linked code runs inside Garmr's process. So security-sensitive extensions should be callouts.
  - **Config shape.** Each extension is an `[[extensions]]` entry with `slot`, `url` (callouts), `timeout_ms`, `on_failure` and `capabilities`.
- **How operators add their own code.** There are two ways, with different promises.
  - **(B) Callout: the stable contract.** The operator runs a small service in any language. Garmr calls it with one plain HTTP/JSON request and gets one answer back. The format is `garmr-callout/v1`, with a JSON schema, a reference service and a test kit. Upgrades never break a `v1` service. A new format comes as `v2`, alongside it. Design rules, from the problems verified in Envoy `ext_proc` (see Open Questions):
    - one call per slot per request, made before the upstream call and never inside the response stream. So there are no per-phase or per-chunk round trips, and no failure that can't be undone;
    - a narrow, typed answer: allow or deny, plus a few permitted edits. Only guardrail redaction may change the request. Garmr re-parses and re-estimates any edit, and recomputes Content-Length itself;
    - an explicit, allowlisted projection of the request is sent. Never raw headers, `Authorization` or keys;
    - fail-closed by default for security slots, drop-and-count for sinks, with a bounded timeout. Every fail-open is counted and flagged `callout_skipped` in the ledger;
    - hard size caps in both directions, with a clear static error;
    - stateless, pooled, unary calls, so ordinary HTTP load balancing works;
    - a callout latency budget, shown in metrics.
  - **(A) Library build: unstable until 1.0.** The operator implements a slot in Rust through one small `garmr-extension` SDK crate, and builds their own Garmr. Nothing else is public. These interfaces may change while milestones 6 to 17 land. That is said openly.
  - **(C) WebAssembly: not planned.**
- **Crates.** Start with four:
  - `garmr-kernel`: the phases, the context and the slot traits. No I/O.
  - `garmr-modules`: providers, identity, budgets, pricing and rate limits.
  - `garmr-store`: Postgres.
  - `garmr`: the HTTP servers, the admin API and the binary.

  Plus `garmr-extension`, the SDK. Layering inside crates is enforced with lints. Split further only when a boundary stops changing. Optional subsystems (admin UI, OTel, guardrails, later MCP) sit behind Cargo features.
- **Gates.** A latency benchmark in CI holds the PRD's targets before and after: soft cap under 5 ms p99, hard cap under 20 ms p99. The test suite, both live scripts and the smoke test stay green.
- **The rule for new features.** A new provider, verifier, policy, sink or strategy lands as a module behind a slot, with its own tests. The kernel does not change to add one.

### Identity
- A caller authenticates with a token in the `Authorization` header.
- Once the token is verified, the gateway knows who the developer is, which team they're in, and how much budget each of them has left.
- MVP: the gateway issues its own API keys, each linked to a developer and a team.
- Tokens from a company's identity provider (OIDC/JWT), with teams taken from its groups: milestone 6 (was v2).
- **End user ("on behalf of").** A request can carry an end-user subject, separate from the key holder (the developer or agent). Garmr records it in the ledger and can apply per-end-user budgets beneath the developer and team budgets.
- **Trust levels:**
  - **verified**: a signed JWT, checked against the org's configured issuer and JWKS, with audience and expiry checked;
  - **asserted**: a header or body field, recorded as asserted and used only as a label, never for budgets or chargeback;
  - **absent**.
- **Agent and run identity:** an agent or workload id, plus a run or conversation id, for grouping.
- **Actor type.** Each request is recorded as one of person, agent, agent_for_person (an agent with a verified end user) or app_for_person (an app, named by its app id, serving a verified end user with no agent: a valid and smaller case). Derived from the identity already on the request, never sent by the client: an agent id makes it agent or agent_for_person; otherwise a verified end user makes it app_for_person, with the app id from the key (see Open Questions, attribution by app); otherwise person. Usage reports and metrics can filter and group by it. Decided 2026-11-16, and "actor" is kept for this (and for RFC 8693's `act`, the same sense): the admin API's audit field `actor`, the admin caller, gets another name: `changed_by` (decided 2026-11-16), beside the existing `created_by`; storage keeps `admin_audit.actor`; done in the 4b hardening branch (H7). Open for milestone 6a: a verified end user with neither an agent id nor an app id.
- **Delegation chain:** RFC 8693 `act` claims are recorded for audit; authorisation is based on the outermost actor.
- **Forwarding to providers:** a keyed hash (HMAC, per-org secret) of the end user goes to providers' abuse fields (OpenAI `safety_identifier`, Anthropic `metadata.user_id`, Bedrock `requestMetadata`), truncated to each provider's limit. A client's raw value is never forwarded.
- **Privacy:**
  - end-user ids are never used as metrics labels;
  - personal data is hashed at the edge;
  - storage and erasure of plain ids is decided in milestone 6.
- **SSO and RBAC.** OIDC sign-in for people, with IdP groups mapped to teams and roles, and per-group model allowlists, by name or by model metadata tag (see Model metadata).
- **ID-JAG** (`draft-ietf-oauth-identity-assertion-authz-grant`, Okta "Cross App Access"; the MCP Enterprise-Managed Authorization extension) is parked. When built, it is a thin layer on milestone 6's IdP JWT validation. Revisit when any of these happens:
  - a customer's agent platform must call Garmr on behalf of named users through Okta or Ping;
  - Garmr starts its MCP gateway;
  - the draft reaches WG last call;
  - a mainstream LLM client ships ID-JAG for inference.

### Budgets
- Budgets in **dollars and/or tokens**, per developer and per team. A request must fit within both its developer's budget and its team's budget.
- Each budget resets on its own period: daily, weekly or monthly.
- The action taken when a budget is exceeded is **configurable**:
  - block the request (default);
  - alert, which allows the request and flags it `over_limit`; from milestone 9 it also emits the 100% notification event, once per period (see Visibility; not to be confused with the soft-cap strategy);
  - switch to a cheaper model;
  - other actions such as approval or top-up workflows: TBD for post-MVP.
- Enforcement strategies, chosen per organisation; a team can only tighten (ADR 0004):
  - **Hard cap** (formerly `strict`, the default): reserve the request's estimate before sending, refuse if it doesn't fit. Overshoot comes only from usage above the estimate, within the target above. Adds one durable write per request.
  - **Soft cap** (formerly `loose`): refuse only once a budget is used up; count the real cost after the response. Faster (one read), but everything in flight when the budget runs out still counts.
- Spend is corrected only through the admin API (refunds, write-offs), never by editing Postgres directly, so every running gateway's counters stay consistent with the ledger.
- Budget limits must hold when several copies of the container run at once.
- Organisations, teams, developers, keys and budgets are managed through Garmr's own **admin API** and stored in Postgres. Each gateway keeps them in an in-memory cache. See ADR 0003.
- Two policies are selectable per organisation, with team overrides (ADR 0004):
  - when the spend store is unavailable: allow (default) or block;
  - when a budget is exhausted: block (default) or alert.
- Authentication never fails open, whatever the policy.

### Pricing
- Cost is calculated per request from a **per-model price list**. It covers input, output, cached-read and cached-write tokens, plus reasoning and batch tiers where the provider has them.
- Cost is computed **inside the gateway** from a versioned **price catalog** (ADR 0001): a catalog built into each release, a signed catalog later fetched from the **pricing API** built by the author, and organisation overrides on top.
- The pricing API publishes catalogs. It never computes costs per request, so pricing adds no latency and has no outage mode.
- An organisation can override prices with its own negotiated rates.
- The model priced is the one the provider reports in its response. An unknown model or pricing dimension is never charged $0. Only an operator can make a model free, by configuring an explicit $0 rate for a self-hosted model; token budgets still apply to it.
- A model no provider lists (unlisted) is refused unless the operator sets `unlisted_models = "forward"` on one OpenAI-compatible provider (decided 2026-11-15). What a forwarded model costs depends on the provider it goes to:
  - a hosted (catalog-priced) provider holds dollars at the dearest reachable rates. The request settles at $0, flagged `unpriced`, unless the response prices it, until back-priced (milestone 16);
  - a config-priced (self-hosted) provider prices it through its `default_model`.
  An org's `on_unpriced_model` (formerly `on_unknown_model`) of `block` refuses a forwarded model that nothing prices.

### Model metadata
- Each model a provider lists (from milestone 8, each canonical model; ADR 0006) carries optional metadata tags: publisher (who trained it), origin (country of the publisher), open_weights (true or false) and fine_tuned_from (for a fine-tune; named so it isn't confused with pricing's base model of a dated snapshot). The tag is `publisher`, not `developer`: "developer" is a deprecated spelling since the 4b vocabulary freeze (decided 2026-11-16).
- Tags for hosted models ship in the catalog. Tags for self-hosted and fine-tuned models are declared by the operator in config.
- Garmr records tags and enforces policy on them. It does not verify them: a self-hosted model's lineage is whatever the operator declares. Docs say so and claim no verification (see Honest claims: a guarantee is claimed only once a test proves it).
- Model allowlists (milestone 6) may match on tags as well as names. A model with a missing tag fails any rule that names that tag, deny rules included: "no origin X" means "origin known and not X".

### Visibility
- Every response tells the caller how much of their budget is left, through response headers.
- A "my budget" endpoint returns the caller's own and their team's remaining budget.
- Usage logs and metrics are recorded per developer, per team and per model.
- **Budget notifications.** A budget can carry thresholds (for example 50%, 80%, 100%). Crossing one emits a single event per period. Events go out through the bounded outbox of the "request completed" event (see Architecture) to a webhook sink; delivery is at-least-once with an idempotency key.
- **Spend-rate alerts.** A key, member or agent (by agent id) spending faster than a configured rate (dollars per hour) emits an event. This catches runaway agent loops before the budget does. Alert only: it never blocks.
- **Quiet by default:** no event when nothing crosses a line. Each event carries the ID of the request that crossed the line (for a rate alert, the window and its first and last request IDs) and where to look it up in the admin API, so an operator can drill down.

### Deployment

**Deployment modes.** One image, two modes, chosen by whether `DATABASE_URL` is set. **Ephemeral (no database):** `docker pull` and `docker run` with a provider key start a gateway at once, with a generated dev key and a small daily budget ($5, hard cap). Keys, budgets and spend live in memory and are lost on restart; there is no admin API, ledger or audit log, and only one instance. Garmr says so in a startup banner, the `garmr_store_mode` metric and the `x-garmr-store: ephemeral` header, and loading a seed file in this mode needs `GARMR_ALLOW_EPHEMERAL=1`. **Durable (Postgres):** every feature, more than one instance, budgets that survive restarts. Upgrading is the same image plus `DATABASE_URL` and a seed file or admin token. There is no SQLite tier: a second SQL dialect would double the schema and query tests (ADR 0002).

| Capability | Ephemeral | Durable (Postgres) |
|---|---|---|
| Proxy, both formats, metering | yes | yes |
| Keys | dev key, or a seed loaded into memory | admin API and seed |
| Budgets (hard cap and soft cap) | in memory, reset on restart | durable, shared by instances |
| Usage record | logs and metrics | ledger, logs and metrics |
| `/garmr/v1/budget` and headers | yes | yes |
| Admin API | off (configuring `[admin]` without a database is an error) | full |
| Price overrides | from the seed, fixed for the run | live reload |
| Audit log | none | yes |
| Settled exactly once | within one process; a crash loses holds and spend together | across crashes (idempotent settles, hold TTL and reaper) |
| Several instances | no | yes |

Garmr runs on any container platform. `docs/` gets a short page of platform gotchas, written in 4b: CPU throttled between requests stalls the writer, refresher and `LISTEN`, so keep CPU allocated; scale-to-zero cold starts, so keep a minimum of one instance; each instance keeps its own in-memory limits until milestone 7; transaction-mode poolers break `LISTEN`.

- Ships as a **single small container image** plus **Postgres**, which is optional (no Redis). Development starts both with `docker compose up` and a seed file. Platform-specific targets like Cloud Run or Kubernetes come later.
- In durable mode, the gateway holds no state of its own; shared state lives in Postgres: an append-only spend ledger, with in-memory counters in each instance (ADR 0002).
- Gateway settings come from config files; organisations, budgets and keys from the admin API.

### Provider API
- The gateway serves **any configured LLM provider** behind one budget model, including streaming. Providers are added one at a time, in the order of the milestone table.
- Each provider's wire format, auth, model IDs and usage dimensions stay at that provider's edge. Budgets, the ledger, policies and rate limits stay provider-neutral.
- Requests route by model name to a configured provider. Fallback is only before the first byte of a response.
- The gateway accepts **both** request formats from clients: Anthropic's native Messages API and the OpenAI-compatible Chat Completions API. Same-format pass-through is exact. Cross-format translation covers only the features both sides support; anything else is refused with a clear error.
- API keys are the security model: gateway keys for developers and agents, service keys for admins. SSO is milestone 6b.

### Clients
- A client connects by changing only its base URL and key. No Garmr-specific SDK.
- Developer tools: the docs show how to pin Garmr in a tool's managed settings, so spend can't go around it (a personal subscription, or the tool's own Vertex AI or Bedrock mode). Garmr can't enforce this itself.
- Agents: each agent gets its own key and budget. In the MVP an agent is registered as a developer.
- A refused request returns an error that clients treat as not retryable, so agents stop rather than retry a spent budget.
- Agents that reach Claude through their cloud's own model service (Vertex AI, Bedrock) need those providers (milestone 8).

### Tenancy
- **One company per deployment**: each company runs its own gateway.
- The data model keeps a company (organisation) level above teams, so supporting many companies per deployment later doesn't require a rewrite.

### Constraints
- Written in Rust. The project is also a vehicle for learning Rust.
- Open source, under the commitments below (see Open source commitments).

### Glossary (user-facing terms)

- **User-facing terms:** org, team, member (a person or an agent; replaces "developer"), membership (a member's place in one team; keys and a member's own budgets attach to it, and the word stays visible in the admin API), key, budget, hard cap and soft cap, policy, provider, model alias, canonical model, pinned alias, provider location, extension.
- **Model names (ADR 0006), reserved by milestone 4b and not configurable before milestone 8:** a *canonical model* is one model however many providers serve it, named once. A *model alias* is any name an operator configures for clients to send; the canonical name is the default alias. A *pinned alias* is an alias that goes to one provider and never falls back. A *provider location* is one provider slug per location, such as `vertex-global`.
- **Internal only:** slot, module, plan, phase, capability, decision record.
- **Rules:**
  - "unlisted" means a model no provider lists (routing).
  - "unpriced" means a model nothing prices (pricing).
  - Policy values are made consistent: `on_unknown_model` → `on_unpriced_model`, and `charge_reservation` → `hold_estimate`.
  - `GATEWAY_CONFIG` → `GARMR_CONFIG`, keeping the old name as an alias.
  - The admin API accepts slugs everywhere and returns `limit_usd` alongside the micros.
  - There is one way to declare a provider: `[[providers]]`, with `[upstream]` deprecated.
- The code renames happen in milestone 4b, with backwards-compatible aliases and a deprecation period.

## Open source commitments

- **Licence.** Garmr is Apache-2.0 and will stay Apache-2.0. We will not relicense existing or future core code under a source-available licence (BSL, SSPL, ELv2 or similar). Contributions are accepted under the DCO; there is no CLA, so no single party can relicense contributors' work.
- **What stays open, permanently.** Everything needed to enforce and audit spend: dollar and token budgets at every level (org, team, member, end user), hard and soft caps, the ledger, pricing and overrides, routing and fallback, rate limits, SSO/OIDC and RBAC, the admin API and UI, metrics and OTel export, and the callout contract. If a paid offering ever exists, it will be hosting or support, or a separate product, never one of these features taken out or held back.
- **Governance.** Decisions are made in public issues and ADRs. Maintainers are listed in MAINTAINERS.md, with how to become one. The goal is maintainers from at least two organisations, and then a neutral foundation home.
- **Security.** Report vulnerabilities privately (SECURITY.md). Releases are signed and ship an SBOM. Dependencies are gated by `cargo deny` in CI. No `unsafe` code (`#![forbid(unsafe_code)]`).
- **No telemetry.** Garmr never sends data to its authors or any third party. Any future usage reporting will be opt-in and documented.
- **Honest claims.** Benchmarks ship with a harness anyone can rerun; no competitor numbers others can't reproduce. A guarantee is claimed only once a test proves it.

## Scope
**MVP**: an Anthropic-only gateway in a single container, with gateway-issued keys mapped to developer and team. It enforces dollar and token budgets per developer and team, with reset periods and block-on-exhaustion. Costs come from the built-in price catalog, with org overrides. Remaining budget is reported in response headers and through an endpoint, with usage logs and metrics.

**Out of scope (MVP)**. Bullets now on the roadmap cite their milestone.
- Admin UI in the first budget release (2a). It is now milestone 14 (was 2c), after admin sign-on and roles (2b).
- Semantic or exact caching of LLM responses. It's a different value proposition, parked.
- PII and prompt guardrails. Now milestone 10, though vendors like Apigee's Model Armor also cover this.
- MCP / A2A proxying. MCP is milestone 17; A2A is parked. Table stakes for agent gateways, but not core to the budget problem.
- Platform-specific deployment (Cloud Run, Kubernetes CRDs). The target is a generic container first.
- Billing, invoicing, chargeback exports: post-MVP.
- OIDC/JWT and identity-provider groups: milestone 6 (SSO for people in 6b).
- Providers other than Anthropic: milestones 4 and 8, in the order of the table.

## Delivery Milestones
<!-- Status: pending | in-progress | complete -->

**Committed:** milestones 4b to 8. **Directions:** milestones 9 to 17, planned but not promised; their order and scope may change with user feedback.

Re-prioritised and confirmed 2026-11-06, and re-prioritised again on 2026-11-15 (see the footer). Order: budgets stay trustworthy first, then providers are added one at a time, then the operational and UI work. Former numbers are in brackets.

| # | Milestone | Outcome | Status | Plan |
|---|---|---|---|---|
| 1 | Anthropic passthrough | A developer calls Claude through the gateway with a gateway-issued key, including streaming. Usage is logged per developer and team. | complete | `.claude/plans/ai-gateway-m1-anthropic-passthrough.plan.md` |
| 2a | Dollar & token budgets | Budgets per developer and team are enforced, with reset periods, from a Postgres ledger. Costs come from the built-in price catalog with org overrides. Admin API with a bootstrap token and an audit log. Outage and exhaustion policies are selectable, and so is the enforcement strategy: strict (reserve the estimate before sending) or loose (refuse only once a budget is used up, charge after the response). | complete | `.claude/plans/ai-gateway-m2a-budgets.plan.md` |
| 2b | Admin service keys (re-scoped 2026-11-06) | Admin keys issued (with the bootstrap token only), listed and revoked (by any admin credential) through the admin API; otherwise an admin key can do what the bootstrap token can. Hashed at rest, shown once. Audit rows name the key that made each change. Budget import, team-manager and finance roles, dry-run previews, SSO, the CLI and MCP all move to after milestone 12 (now 14). | complete | `.claude/plans/ai-gateway-m2b-admin-access.plan.md` |
| 3 | Developer visibility [was 3] | Remaining budget in response headers and from the "my budget" endpoint. Prometheus metrics. A refusal the client must not retry, with a clear reason. | complete | `.claude/plans/ai-gateway-m3-visibility.plan.md` |
| 4 | Second provider: OpenAI-compatible upstreams [was 6, first part] | The provider layer: `[[providers]]` in config, a `WireFormat` enum (Anthropic Messages, OpenAI Chat), routing by exact model name, no fallback. A same-format pass-through `POST /v1/chat/completions`, with errors in OpenAI's shape. Models no provider lists go to one provider only if the operator sets `unlisted_models = "forward"`; they are recorded at $0, flagged `unpriced`, until back-priced (milestone 16). Exact OpenAI usage metering, with streamed usage forced on (`stream_options.include_usage`). A stream without usage is uncertain and charged its estimate. Prices are keyed by (provider, model): a dated OpenAI catalog with service tier and long context as price dimensions, and self-hosted rates from config, where an explicit $0 is allowed. Metrics carry a `provider` label. Launch set: OpenAI, vLLM and Ollama (vLLM and Ollama each checked live). DeepSeek and the others follow one at a time, each with a live check. | complete | `.claude/plans/ai-gateway-m4-openai-compatible.plan.md` |
| 4b | First run and developer experience (new) | Ephemeral mode (see Deployment): a gateway starts from `docker pull` and `docker run` with a provider key. Container contract: listen on `$PORT` (binding `0.0.0.0` in the image); log to stdout; health and readiness checks, with readiness only once the key snapshot has loaded; graceful SIGTERM shutdown; config and secrets from env or files. Optional single-port mode: the admin API and metrics served on the gateway's port at `/admin/v1/...` and `/metrics`, each keeping its own token. It is off by default, and the three separate listeners remain the default; it is for platforms that expose one port per service (Fly.io, Railway, Cloud Run). Published multi-arch images (amd64 and arm64) and static binaries, from a release workflow: semver, changelog, signed images, SBOM, `SECURITY.md` and CI. `garmr init`, `garmr check` (prints the resolved routing table: model → provider → price source) and `garmr version`. `GARMR_CONFIG`, with no provider required by default. `GET /v1/models`. An `x-garmr-cost-usd` header on every response. Stable refusal reason codes, with the request ID and reset time, in both error shapes. A README rewrite, `docs/limitations.md`, and a short page of platform gotchas in `docs/`. The vocabulary freeze: the glossary, renames with aliases, slugs in the admin API, and a draft of the `[[extensions]]` config shape. **Metric:** first request within 5 minutes and 3 commands. **Open-source readiness:** public CI on every PR (fmt, clippy, tests against Postgres, coverage, `cargo deny`, the OpenSSF Scorecard); `SECURITY.md` with private vulnerability reporting; signed images (cosign), an SPDX SBOM and SLSA provenance; `GOVERNANCE.md`, `MAINTAINERS.md`, `CONTRIBUTING.md` with the DCO, the Contributor Covenant 2.1 and a policy on disclosing AI assistance; `#![forbid(unsafe_code)]`; a CHANGELOG (Keep a Changelog), semver and an MSRV policy (latest stable minus two); the callout schema published as a crate; a benchmark harness anyone can rerun; the OpenSSF Best Practices "passing" badge; `.claude/` curated as public design history or untracked; labelled good-first issues and GitHub Discussions. | in-progress | `.claude/plans/ai-gateway-m4b-first-run.plan.md` |
| 5 | Modular architecture | Keep the Architecture section's design, re-sliced by value. **5a, the kernel:** the phases, the settlement guarantee and the completed event. The store slot gets two backends (memory, from 4b's ephemeral mode, and Postgres). Decision records can be looked up by request ID through the admin API (`GET /admin/v1/requests/{id}`). **Model aliases with ordered fallback** before the first byte (for example `chat = [ollama:llama3.1, openai:gpt-6-luna]`), pulled forward from routing. A fix for the per-org hard-cap ceiling (about 320/s at a 1 ms Postgres round trip): one-statement reservation, or leases. **5b, policies:** budgets and rate limits per key, plus **per-end-user budgets from a trusted key** (a key may assert end users, whose budgets are created from a plan template on first sight; spend reported by end user). **5c, callouts:** `garmr-callout/v1`, with FastAPI and Hono templates, a published JSON Schema, a `garmr callout test <url>` CLI and a worked example; mTLS or signed requests to callouts; a data classification per callout; and the unstable `garmr-extension` SDK. No behaviour change for existing features; the latency gate holds. | pending | — |
| 6 | Identity and attribution | Two phases in one milestone. **6a:** IdP JWT validation (issuer trust and JWKS per org, audience, expiry, `jti`, mapping to a membership); verified end users through JWT, beside 5b's trusted-key end users, with an end-user subject on each request (verified or asserted); per-end-user budgets; **rate limits per end user and per identity**, on the policy slot from 5b (per instance until milestone 7 shares them); agent and run ids; the hashed id forwarded to providers; delegation chains recorded; actor type recorded on every request. **6b:** OIDC SSO for people; IdP groups → RBAC, with the roles org admin, team manager, finance read-only and auditor; per-group model allowlists, by name or by model metadata tag (see Model metadata); **cost centres** taken from IdP groups. | pending | — |
| 7 | Production hardening (new, from the core of old 13) | TLS and mTLS on Garmr's listeners; egress proxy support; separate Postgres roles; tested multi-instance with leases; a Helm chart; secret rotation without a restart; a backup, restore and upgrade guide; the safe multi-instance default for `on_store_unavailable`, with a startup warning. | pending | — |
| 8 | Provider reach: Bedrock, Vertex AI, Azure OpenAI and cross-format translation [was 7] | Claude, Gemini and other models through Amazon Bedrock (the Converse API, SigV4) and Google Vertex AI (service-account auth); Azure OpenAI as an OpenAI-format provider. Any client format reaches any model: OpenAI-format clients reach Claude, and Anthropic-format clients reach OpenAI-compatible, Bedrock and Gemini models, streaming included. Translation covers the features both sides support; anything else is refused with a clear error. Budgets apply the same way. One translation layer serves every format pair. | pending | — |
| 9 | Audit logging and OTel export [was 8] | Request metadata is always logged. Optional prompt and response capture goes to a store the customer controls, with retention settings (the EU AI Act asks deployers to keep logs at least 6 months). Through Garmr, captured prompts and responses are readable only by the auditor role (6b), and each read is itself audited; the store itself is the customer's to protect. Every other view shows request metadata only. OpenTelemetry GenAI spans (`gen_ai.*`, `user.hash`, `gen_ai.agent.id`). W3C `traceparent` is always accepted from the client, so Garmr's span joins the caller's trace; Garmr sends its own child context on to a provider only where the operator turns it on, off by default (hosted providers don't share their traces, so it would only hand them a linkable ID; useful for self-hosted ones), decided 2026-11-16. Built as sinks on milestone 5a's completed event. SIEM export first. Budget-threshold and spend-rate events to a webhook sink (see Visibility). | pending | — |
| 10 | Guardrails [was 9] | Guardrail slot implementations: PII redaction, secret scanning, prompt-injection and jailbreak checks. Callouts to external services (Presidio, Model Armor, Prisma AIRS and the like) through `garmr-callout/v1` (milestone 5c), with per-slot fail rules. Request-side only at first; response checks run after the stream, never inside it. | pending | — |
| 11 | Declarative control plane (new) | A GitOps `garmr apply` of orgs, teams, budgets, policies and overrides from files, with diff and dry run, plus a two-person approval for budget, policy and price changes. The files are the seed format, grown (routing assignments from milestone 12 included), so an ephemeral gateway runs straight from them (`GARMR_SEED_FILE`) and a durable one applies them: one format for both modes (noted 2026-11-16). | pending | — |
| 12 | Routing strategies [was 10] | **Routing is built entirely on strategies** (decided 2026-11-15): there is no routing outside them. Today's exact-name routing becomes the built-in `static` strategy, and ADR 0006's pinned aliases are a constraint no strategy may override. A **strategy engine** designed for UX and performance: a few high-level strategies an admin can pick in one line, combinations of them, and a way to build one's own at a finer grain; compiled once into the org's or team's plan (the kernel's compiled plan) so choosing costs no per-request interpretation. Routing becomes **strategies** an admin chooses per org, team or route. A model may be served by more than one provider; today's rule of one provider per model per format gives way to a strategy's choice. **Built-in strategies:** static (today's exact-name routing), weighted, health-aware (recent errors, latency and 429s), cost-aware (the cheapest healthy provider of the same model), budget-aware (a cheaper priced alias near a budget limit), and fallback, only before the first byte. Simple alias fallback is already in 5a. **Composition:** strategies combine where it makes sense, for example a fallback chain over health-aware weighted providers, and nonsensical combinations are refused when loaded. **Custom strategies:** admins can write their own. Every strategy is a file that can be kept in git, validated before use, and loaded or reloaded by an admin when needed, with a dry run that shows where sample requests would go. Every strategy respects budgets: it never routes to a provider or model with no price unless `unlisted_models` allows it, and a cheaper-model action never costs more than the original. Approval and top-up workflows stay parked. **Two layers, and ephemeral mode is a requirement** (decided 2026-11-16): strategy *definitions* (named, reusable) live in the config file beside `[[providers]]`, with a deployment default, so a gateway with no database and no seed still routes; *which org, team or route uses which strategy* is control-plane data, from the seed in ephemeral mode, the admin API in durable mode, and milestone 11's files. Every built-in strategy works in ephemeral mode: what it keeps (health, latency, circuit breakers) is per instance in memory in both modes. The dry run extends 4b's `garmr check` routing table (offline: "this request, from this team, goes to this provider at this price, because"). Reloading definitions on a file change or SIGHUP swaps the compiled plan without restarting, so an ephemeral gateway keeps its in-memory spend while strategies are tuned (the same mechanism as milestone 7's secret rotation). A strategy that counts against a provider allowance (credits, committed spend; see Open Questions) warns in ephemeral mode, where that count resets on restart, as budgets already say. Design to be done when this milestone starts (see Open Questions). Custom strategies use milestone 5's router phase, via callout (B) or library (A). Content-based automatic routing (a decision model reads the request and picks a model) is one such custom strategy: opt-in, never built into the core, and a placeholder for now (decided 2026-11-16; see Open Questions). The router trait is defined in this milestone, when it first has real implementations. | pending | — |
| 13 | Provider reconciliation and chargeback export [was 11] | A report-only job (hourly or daily) compares Garmr's ledger with each provider's usage and cost reports and warns on drift. Anthropic first, then each provider added so far. Provider cost shown beside Garmr's spend. Adds CSV and FOCUS 1.x period-closed exports by cost centre. | pending | — |
| 14 | Control-plane UI [was 12] | Server-rendered web UI inside the admin service: organisations, teams, developers, keys, budgets, price overrides, policies, reconciliation, and the audit log. Moved ahead of scale-out (decided 2026-11-15). Task-first: "why was this refused", team spend against budget, issue a key. | pending | — |
| 15 | Deployment and scale-out [was 13] | Optional separate gateway and admin images, for teams that want to split the planes; multi-region and data-residency guidance. The hardening core moved to milestone 7 (decided 2026-11-15); the UI still comes before the rest of deployment. | pending | — |
| 16 | Back-pricing unpriced usage [was 14] | When prices for a previously unpriced model become available (a catalog update or a price override), re-price the ledger's settle entries flagged `unpriced` (forwarded models recorded at $0, milestone 4), move the dollar spend counters by the difference, write one audited adjustment entry per request (append-only, never editing the settle entry), and report what changed. | pending | — |
| 17 | MCP gateway [was 15] | After everything for the AI gateway is complete. An MCP gateway that reuses Garmr's identity (6), guardrails (10), ledger and policies: tool registry, per-group tool allowlists, per-call audit, per-tool budgets, OAuth 2.1 per the MCP authorization spec (no token passthrough), and ID-JAG / Enterprise-Managed Authorization if its triggers have been met. | pending | — |
| Parked | CLI beyond `init`, `check`, `version` and `callout test`; semantic or exact caching; prompt management; ID-JAG (until its triggers, see Identity); A2A proxying | Weak demand, or no client for it yet. Revisit when real users need them. `garmr init`, `check` and `version` moved into 4b. | parked | — |

## To check later (as of 2026-11-16)

Open items when this session ended. Start the next session here.

**Next step: the hardening branch** (`.claude/plans/ai-gateway-m4b-hardening.plan.md`, H1 to H7, see below), then milestone 4b's remaining tasks: the CHANGELOG (12), the README rewrite (16), `scripts/first-run.sh` (17), the ephemeral bench (18), the rest of 19, then 20 and 21. **Task 9 (renames with aliases, the vocabulary freeze) is done and merged into `main`** (2026-11-16; see the plan's Progress): the Vertex live check and the compose smoke test pass on the new names, coverage 97.21%. Its open items (the `config.rs` split, the CHANGELOG entry for the renames and the metrics changes, removing the aliases at 1.0) are in the plan's Review follow-ups. Planned and confirmed 2026-11-15 in `.claude/plans/ai-gateway-m4b-first-run.plan.md`: 21 tasks in the three phases below (no history rewrite unless the scan finds something; `.claude/` stays tracked, curated). Task 1 is done. **Wave 1 is done** and merged into `m4b/wave-1` (2026-11-15; see the plan's Progress): Tasks 2, 6, 8, 11, the first part of 12, 15, the stub upstream and benchmark halves of 17 and 18, and two Task 19 items; Tasks 13 and 14 are written but not yet run on GitHub. **Wave 2 step 1 is done** and merged into `main` (2026-11-16; `5140f3b..72a7918`, see the plan's Progress): Tasks 3 (banner, `/readyz`, store mode), 4 (single-port mode), 5 (`init`, `check`, `version`), 7 (the cost headers) and 10 (slugs and `*_usd` in the admin API). Its open items (the Docker manual check, `commit unknown` in images, `init`'s `garmr.toml` against `serve`'s default path, and the review LOWs) are in the plan's Review follow-ups. Task 9 ran alone because it touched the same handlers, config keys and metrics. Phases:
1. **Zero to first request:** ephemeral mode, the container contract, `init`/`check`/`version`, `/v1/models`, the cost header, refusal reason codes.
2. **The vocabulary freeze:** renames with aliases, slugs in the admin API, one provider declaration, `[[extensions]]`.
3. **Open-source readiness:** CI, signed multi-arch releases, SBOM, the community and security files, the README rewrite, `docs/limitations.md`, the platform-gotchas page, and the 5-minute fresh-clone check. Git history: decided 2026-11-15, no rewrite unless the pre-publication scan finds a real secret (see the plan's Decision 8).

**The hardening branch, next** (`.claude/plans/ai-gateway-m4b-hardening.plan.md`, approved 2026-11-16), from a senior review of the dependency and build-vs-buy decisions. It fixes an SSE metering bug that overcharges streams carrying an ignored event over 64 KiB (H1); documents that there is no header-read timeout, body deadline or connection cap yet, and that every listener accepts cleartext HTTP/2 (H2, checked); enables tokio's `sync` feature (H3); bans `openssl`, `native-tls` and `ring` in `deny.toml` (H4); and refuses a remote `DATABASE_URL` without verified TLS unless `[database] allow_insecure_tls = true` (H5, a breaking change for the CHANGELOG); and renames the admin audit's `actor` field to `changed_by` (H7), since "actor" now names the request's actor type. Its before-1.0 items (Garmr's own accept loop, a body deadline, an in-flight cap, fuzzing) go into the 4b plan's Review follow-ups.

The design inputs for 4b and 5 are already in this PRD: Developer experience, Architecture, Deployment modes, Glossary, Open source commitments, and Evidence. The research and persona reviews behind them are summarised in the Evidence section and in commit `ee89560`.

**Milestone 4: complete (2026-11-15). One live check is left**
- **Done instead:** a free live run against OpenRouter (`PROVIDER=openrouter`, 2026-11-15) passed every check against a real hosted OpenAI-format API. See the plan's "Live check against OpenRouter".
- **OpenAI live pass (run by the user, a few tokens):** `OPENAI_API_KEY=... scripts/live-openai-compatible.sh`.
  - It checks `gpt-6-luna`, and a forwarded `gpt-5.4-nano` recorded at $0 and flagged `unpriced`.
  - It hasn't run yet: the account returns `credit_balance_exhausted`, even for a direct call to OpenAI. Check the organisation, the project limits and data sharing (for the free daily tokens).
  - Until it runs, the OpenAI path has been tested only against fakes, though the prices were checked against OpenAI's pages.

**Evidence for milestone 8 (Vertex AI), probed 2026-11-15** (tiny live calls with a service account holding `roles/aiplatform.user`, project `PROJECT_ID`, the `global` location; Cloud SQL through `cloud-sql-proxy` with IAM login also checked out with no code change, see the 4b plan)
- **Claude on Vertex** (`…/publishers/anthropic/models/claude-opus-5-5:rawPredict` and `:streamRawPredict`, `"anthropic_version": "vertex-2023-10-16"` in the body, no `model` in it): 200 for both. Its usage block (cache-write 5m and 1h split, `speed`, `output_tokens_details.thinking_tokens`) and stream events are Anthropic's own, so the Anthropic parsers can be reused. Request IDs look like `req_vrtx_…`. New for Garmr: the model in the path, the version in the body, and OAuth bearer tokens (an hour each) minted from the service account.
- **Gemini through the OpenAI-compatible endpoint** (`…/locations/global/endpoints/openapi/chat/completions`, `google/gemini-2.5-flash`): 200 for both. Reasoning sits outside `completion_tokens`. The plain response has no `completion_tokens` at all (`prompt 6, reasoning 12, total 18`), and the stream reports `completion 1, reasoning 11, total 18`. Garmr would never undercount: missing counts are uncertain, and a total beyond prompt + completion is metered as output, flagged. Billing it exactly needs a quirk.
- **gpt-oss** (`openai/gpt-oss-120b-maas`, same endpoint): 200 for both, consistent counts, `prompt_tokens_details: null`. A 6-word prompt counted 73 input tokens (a chat template).
- **Through Garmr today (2026-11-16)**, Vertex's OpenAI-compatible endpoint works as an `openai_chat` provider priced in config (`base_url` `…/locations/global/endpoints/openapi`, an OAuth token as the key): `scripts/live-openai-compatible.sh` (`PROVIDER=vertex`, gpt-oss) and the smoke test (Gemini 2.5 Flash, the default live provider now) pass. One quirk found: **a Vertex stream puts a `usage` object on every chunk**, holding only `extra_properties.google.traffic_type` until the last chunk has the counts. Garmr meters the right tokens but flags the stream `usage_uncertain`, so it settles as `incomplete`. Milestone 8's Vertex quirk should treat a usage object with no counts as absent, and read `traffic_type` as the price dimension.
- **Gemini's usage isn't even stable between identical calls:** a second run's stream also left `completion_tokens` out. So the Gemini quirk must handle a missing `completion_tokens` everywhere, not only in plain responses. Rerun `scripts/live-vertex.py` when milestone 8 starts.
- Every OpenAI-compatible response carries `extra_properties.google.traffic_type` (`ON_DEMAND`): on-demand and provisioned throughput are priced differently, so this is a price dimension.
- Today Garmr can reach the OpenAI-compatible endpoint as an `openai_chat` provider (model names with `/` are valid) only with a token that expires within the hour. Garmr sends a fixed key, so token minting (`gcp_auth`, or similar) is milestone 8's auth work, designed with Bedrock's SigV4.

**Deferred from milestone 4** (details in the plan's Review follow-ups)
- [x] `scripts/smoke-test.sh` under macOS's built-in bash 3.2 (an inline JSON body inside a nested `$( … )`): fixed in m4b Task 19 (`c77bddd`; the org body is in a variable, checked under `/bin/bash` 3.2.57). A manual smoke-test run under `/bin/bash` is still to do.
- Dollar budgets don't cap forwarded unpriced models until milestone 16. Token budgets do.
- The seed file and the admin service still accept rate overrides for OpenAI Chat providers. They are ignored with a warning, so spend is never undercounted.
- The estimate's bytes ÷ 3 can under-count dense input (CJK, base64). Settlement is exact.
- OpenAI's 10% regional-processing uplift isn't priced.
- Re-check on Ollama upgrades that `num_predict` doesn't override `max_tokens`. Check `n_predict` before enabling any llama.cpp-style provider.
- A request too large for what is left of a budget is refused as "budget exhausted" even when the budget isn't used up. This is existing wording.
- `AppState::new` should take `Upstream` by value.

**Before the repo goes public** (m4b Tasks 15 and 21)
- Enable GitHub private vulnerability reporting (Settings > Security).
- Fill in the conduct contact placeholder in `CODE_OF_CONDUCT.md`. (`MAINTAINERS.md` says "Independent", decided 2026-11-15.)
- Open a test PR with an unsigned commit to confirm the DCO job fails.
- Scorecard's SARIF upload needs code scanning, which a private repo gets only with GitHub Advanced Security: until the repo is public that step fails.

**Benchmark** (m4b Task 18)
- Rerun `scripts/bench/run.sh` on an idle machine (ideally Postgres outside Docker Desktop) and replace the loaded results in `docs/benchmarks.md`.
- Strict target: decided 2026-11-15, per request, one at a time on a budget (see Success Metrics). Concurrent requests on one budget get a target in milestone 5. Rerun `scripts/bench/run.sh` on an idle machine to replace the loaded numbers.

**Test infrastructure**
- `#[sqlx::test]` names its databases after the test path, so several worktrees running `cargo test` against one Postgres collide: sqlx's cleanup at test-binary start drops other runs' `_sqlx_test` databases (SQLSTATE 55006, or 23505), failing `settle_pg` and others at setup. Give each worktree its own master database (CLAUDE.md, Commands), or run one at a time. CI is unaffected (one run per job).
- `overshoot` `fleet::a_strict_fleet_is_admitted_settled_and_accounted_for` fails under heavy machine load: an outage is declared and buffered writes are lost at shutdown. It passed on a quiet machine.

**Found while testing on Cloud SQL (2026-11-15)**
- The request that finds the store down took about 2 s to fail, though `database.reserve_timeout_ms` is 250. Waiting on a connection whose other end has gone seems to take longer than that timeout. Look at it in Wave 2 or milestone 7's hardening: it bounds how long clients wait at the start of an outage.

**Carried over from earlier milestones**
- [x] Done (m4b Task 19): the two loose `settle_pg` tests (`loose_spend_accumulates_and_then_refuses`, `loose_settlements_queued_together_write_their_reserves_and_counts`) started their policy and budget at Postgres's `clock_timestamp()` but admitted at the host's clock. A database clock about 20 to 60 ms ahead makes the policy not yet in force (`Strict`), which reproduces the recorded failure exactly. The tests now start them an hour ago by the host's clock (`already_in_force()`). Measured over 10 minutes: the Docker Desktop VM clock wandered 0.7 to 12 ms behind the host and never ahead, so the lead was inferred, not observed. Other suites write `effective_from: None` then admit at the host clock too (`tests/budget_pg`, `tests/outage_pg`, `tests/overshoot/tenants.rs`, `tests/admin`, `tests/control/snapshot.rs`); check them if they flake.
- Move `LogThrottle` out of `auth`.
- Per-key endpoint limiting (milestone 5b).
- The CLAUDE.md wording "`Outage::stats` (one lock)" is slightly inaccurate.

## Open Questions
- **Limits on how much goes to one provider (credits, committed spend): in Garmr, or at the provider?** Opened 2026-11-15, needs more work. Framing so far:
  - Garmr's budgets are client-side: their subject is always an org, team, member or end user. A limit on a vendor is vendor management, with a different owner, and the provider knows its own bill.
  - The provider's own limit is stronger: it also covers use of the key outside Garmr.
  - Doing it in Garmr would add spend counters on the hard cap's admission path.
  - Garmr's likely role is to react and to show: treat a provider's quota or credit refusal as provider health for routing strategies (milestone 12), and report spend by provider (the ledger already records it; milestone 13 reconciles it).
  - The open part: what each provider can actually enforce (Anthropic, OpenAI, Vertex AI, Bedrock, Azure): hard dollar caps or alerts only, how fresh the data is, and the error at the limit. GCP budgets are believed to alert rather than cap, and Vertex quotas to limit rate, not dollars: unverified. If a provider Garmr serves can't cap at all, a Garmr-side provider allowance may be justified, as an input to routing, not as a budget.
  - Decided 2026-11-15: limits on the egress or server side (per provider, location or upstream: spend allowances, quotas, concurrency, traffic shares) belong to routing strategies (milestone 12), never to budgets. Budgets stay client-side.
- **Routing strategies (milestone 12).** Decide when that milestone starts:
  - **The custom-strategy format:** decided 2026-11-15: custom strategies use the router slot via callout (B) or library (A); no WebAssembly.
  - **The strategy contract:** what a strategy may read (request facts, model, identity, budget remaining, provider health and prices) and what it returns (an ordered list of provider and model choices).
  - **Composition:** which built-ins combine, and in what order (filter, rank, choose, fall back).
  - **Loading:** from files in git via config, via the admin API, or both. Versioned and audited like price overrides, with rollback.
  - **Scope:** where a strategy attaches (gateway, org, team, key or route) and which one wins.
  - **Shared health state across instances:** milestone 7 leases.
  - **Testing:** a dry-run endpoint and a replay of recent ledger requests.
  - **Two kinds of strategy:** decided 2026-11-16. *Caller intent* is the core: the caller states intent by the model alias it sends (for example `summarise-cheap`, `code-best`), and strategies choose among providers and models for that alias. *Content-based automatic routing*, where a decision model reads the request and picks a model, is an opt-in custom strategy through milestone 5's router phase (callout or library): never built into the core, off unless an operator turns it on, and only ever choosing within the alias's allowed set (never for a pinned alias). Garmr ships no built-in prompt classifier. It is a placeholder for now, for the maintainers or the community to build. Candidates to evaluate: TypeSafe AI's Jev (a "System One" decision model), other hosted and open-weight decision models, and open-source routers; research in progress (2026-11-16) will propose what the strategy receives, how it falls back, and the privacy opt-in for sending prompt text to a decision service. An intent alias may span several models (`summarise-cheap` across providers and models), while ADR 0006 (Proposed) defines an alias as another name for one canonical model: amend ADR 0006 for multi-model aliases when it is accepted (agreed 2026-11-16).
- [x] **One company per deployment, or many?** Decided: one company per deployment, with an organisation level in the data model.
- [x] **License**: Decided: Apache-2.0, permanently (see Open source commitments).
- [x] **Request format**: Decided: both Anthropic native and OpenAI-compatible.
- [x] Where does **spend** live? Decided: an append-only ledger in Postgres with in-memory counters; leases across instances in milestone 7 (ADR 0002).
- [x] Where are budgets defined? Decided: an admin API backed by Postgres (ADR 0003).
- [x] What happens if the pricing API is unavailable? Decided: nothing. Costs are computed locally from the catalog; a fetched catalog keeps its last good copy (ADR 0001).
- [x] Should an outage or an exhausted budget block developers? Decided: both are selectable policies (ADR 0004).
- [ ] Which model does "switch to a cheaper model" pick, and who configures it? Proposed 2026-11-16, needs author decision: the admin names a cheaper alias per alias, in the strategy definition (milestone 12's budget-aware strategy). Garmr never picks one itself, and the cheaper choice never costs more than the original.
- [x] Do developers belong to exactly one team, or can they be in several? Decided: a developer can be in several teams, with one key per team. The team charged is the key's team (ADR 0003).
- [x] When does the admin UI land? Decided: milestone 14 (was 2c), after 2b. It manages everything the admin API does, including ADR 0004's policies.
- [ ] Should budgets also apply at organisation level and per project or app, or only per developer and per team?
  - **Attribution by app or feature.** The interview (27:13–28:10) supports per-app and per-feature attribution. Simplest form: an `app` field the admin sets on the key, so it is trusted rather than client-asserted, used for reporting first and budgets later.
- [x] Should the **Vertex AI provider** move ahead of the other providers (milestone 7)? Agents on Google Cloud's agent platform usually reach Claude through Vertex AI, which Garmr can't meter until then. Decided: milestone 8.
- [ ] Should agents get a **first-class non-human identity** (a service principal with its own key rotation and audit name), instead of being registered as developers?
  - **Agents as first-class identities.** The interview (11:20–12:07) treats "the user, the agent, or the agent for the user" as a core unsolved distinction. The actor type (see Identity) needs agents to be distinguishable from people, which argues for yes.
- [x] Should spend be **attributable below the key**, per end user or per agent run? A client-sent label could be used for reporting, but never for enforcement (the weakness noted in Evidence). Decided: milestone 6.
- [x] Where does **rate limiting** land? Decided: per key in 5b, per end user in 6. Runaway agent loops and leaked keys make it more urgent than for people.
- [ ] Which endpoints besides `POST /v1/messages` should pass through (token counting, model list, batches, files)? Decided by what Claude Code and the agent SDKs actually call.
- **Extension design (milestone 5):** the exact message schema per slot, versioning and deprecation of `garmr-callout/v1`, and which slots allow mutation (only guardrail redaction, re-validated).
  - the hold TTL default;
  - outbox delivery and backpressure;
  - which context sections are exposed to callouts;
  - capability names.
- **Evidence on Envoy `ext_proc`: verified 2026-11-15.** Checked against Envoy docs and issues. Confirmed: a round trip per phase; buffered bodies hit size limits (Envoy AI Gateway issue #1662); streaming is lock-step per chunk, with a 200 ms default per-message timeout; failures mid-response can't be undone; complex modes; a single fail-open switch. Partly true: mutation (defaults allow most headers) and scaling (one stream per request). Correction: bodies are off by default, but every header, including `Authorization`, is sent by default. Envoy AI Gateway is now Agent Router (Agentic AI Foundation). Lessons applied in the Architecture section. Sources: https://www.envoyproxy.io/docs/envoy/latest/api-v3/extensions/filters/http/ext_proc/v3/ext_proc.proto, https://github.com/envoyproxy/ai-gateway/issues/1662, https://www.envoyproxy.io/docs/envoy/latest/version_history/v1.34/v1.34.0
- [ ] **Enforcement strategy per alias.** Small, cheap, high-volume models are now used where an LLM call was once too costly (interview, 29:04–29:22). A hard-cap target of under 20 ms p99 (Success Metrics) is large against such calls. Should an org be able to run soft cap on named aliases while the rest stay on hard cap? ADR 0004 lets a team only tighten, so this would be an org-level setting that a team could still tighten to hard cap, and it needs an ADR 0004 amendment. Measured overhead is in `docs/benchmarks.md`.
- [ ] **Rate limits in tokens.** Are 5b's per-key rate limits in requests, tokens per minute, or both? Agents that run all day make tokens per minute the more useful unit.

## Risks
| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| agentgateway or TensorZero add OSS hierarchical dollar budgets first | Medium | High | Ship a narrow MVP fast; differentiate on accuracy, the pricing catalog and leanness |
| Provider prices change or the pricing source breaks | High | Medium | Store prices with versions; use last-known prices as a fallback; allow manual overrides |
| Overshoot under the soft cap upsets FinOps users | Medium | Medium | Hard cap is the default; publish the soft cap's overshoot; teams can only tighten |
| One org's hard-cap admissions take turns on its counters (about 320/s at a 1 ms round trip), however many instances run | Medium | High | Per-org ceiling fixed in 5a (one-statement reservation, or leases); multi-instance leases in milestone 7; soft cap for very large orgs |
| Clients go around the gateway (personal subscriptions, a tool's Vertex AI or Bedrock mode, direct API keys) | High | High | Document managed settings that pin Garmr; recommend that the provider's API keys are held only by Garmr, plus egress rules |
| Agent fleets exceed one org's admission throughput | Medium | High | Measure in 2a Task 13; batch settlements, shard the org counter or use the soft cap; leases in milestone 7 |
| Learning Rust slows delivery | High | Medium | Keep the MVP narrow; Anthropic only |
| Solo-maintainer bandwidth | High | Medium | Narrow scope; recruit contributors after the OSS release |
| Single maintainer: a stall or departure leaves users without fixes or releases | High | High | Release engineering in 4b (semver, changelog, signed images, SBOM, `SECURITY.md`, CI) and documentation, so others can run and ship Garmr |
| Inference prices fall faster than expected, so dollar caps matter less to buyers (the interviewee expects a steep fall, 32:17 and 54:25) | Medium | Medium | Token budgets and rate limits hold whatever the price; attribution, audit and model governance still sell; the same interview expects volume to rise and enterprises to care more as spend grows |

---
*Status: DRAFT. Milestones 1 to 4 are complete (milestone 4 on 2026-11-15, after the Anthropic smoke test; the OpenAI live pass waits for account credit, see "To check later"). The roadmap was re-prioritised on 2026-11-15 after persona reviews, and milestone 4b (first run and developer experience) is in progress in `.claude/plans/ai-gateway-m4b-first-run.plan.md` (Task 1, Wave 1, Wave 2 step 1 and Task 9 done; the hardening branch next, then the CHANGELOG, README rewrite, first-run script and the rest). Design decisions are in `docs/adr/`; milestone 4 is planned in `.claude/plans/ai-gateway-m4-openai-compatible.plan.md`.*
