# Garmr — lean Rust LLM gateway with dollar budgets

*Named after Garmr, the hound that guards the gate of Hel in Norse myth.*

## Problem
Organisations letting developers use LLMs have no reliable way to say "this developer may spend $X/month and this team $Y/month" and have it enforced. Spend is discovered after the bill arrives, and can't be attributed to people or teams. Existing gateways now offer dollar budgets, but each one checked (2026-11-16) leaves a gap: Bifrost and agentgateway check a budget before the request and charge it after: per Bifrost's own article, the last request in a window can overshoot, and per agentgateway's docs, the request that crosses the limit completes. LiteLLM reserves first, but its reservation path carries open accounting bugs. In one LiteLLM issue (#11364, closed as fixed July 2026), a user on a cache-heavy Anthropic workload recalculated spend 40–50% below LiteLLM's figure (one user's estimate, not an invoice comparison; see Evidence). The most complete ones carry a heavy operational and security burden (LiteLLM). First-party gateways cap one vendor's tools only (Anthropic's Claude apps gateway). Checked 2026-11-16; see Evidence. The cost of leaving it unsolved: uncontrolled LLM spend and no chargeback to the teams that caused it.

## Evidence
- Users report being unhappy with LiteLLM. Main complaint: the **CVE and patch burden**, meaning frequent security fixes and a large Python dependency surface to keep patched. Borne out publicly in 2026 (primary for the releases and CVE IDs, checked 2026-11-16): malicious releases 1.82.7 and 1.82.8 on PyPI (2026-03-24), published with credentials stolen in the Trivy compromise (CVE-2026-33634, whose record lists LiteLLM 1.82.7–1.82.8 as affected), stole cloud and AI provider credentials; a pre-authentication SQL injection (CVE-2026-42208) and others followed. LiteLLM's GitHub security page lists 19 advisories published in 2026 (5 critical, 7 high; checked 2026-11-16), and three LiteLLM CVEs are on CISA's Known Exploited Vulnerabilities catalogue (CVE-2026-42208, -42271, -59822). LiteLLM is also porting its request path to Rust, with the common /v1/messages configuration (Anthropic models on Anthropic, Bedrock or Vertex AI, simple-shuffle routing) due by 2026-12-01 and other requests staying on a Python worker, which narrows the 'lean Rust' difference.
- Competitor research (re-checked 2026-11-16 against vendor docs unless marked):
  - LiteLLM (Python, MIT): the free version has budgets per key, user and team; the organisation level is Enterprise. It reserves budget before a call. Project budgets were outside the reservation and could overshoot (#34101, fixed on main 2026-11-09). Leaked reservations refused users far below the cap (#27639, closed 2026-06-09 with an opt-out setting rather than a confirmed root-cause fix), and spend counters that inflate under load refuse requests far below the cap (#36926, open). Issue #34732 is also cited, not re-checked this round.
  - Bifrost (Go, Apache-2.0, Maxim AI): dollar budgets for customer, team and virtual key in the free version. Budgets are checked before a request and charged after it, and the last request in a window can overshoot. Projects, business units, budget alerting and clustering are Enterprise; several free nodes on one Postgres are not supported (a vendor's own article; verify in docs.getbifrost.ai).
  - agentgateway (Rust, Apache-2.0, Agentic AI Foundation): the free version now has dollar or token budgets per API key, stored in SQLite or Postgres, standalone mode only. Per its docs, the request that crosses the limit completes and the next is refused. Solo Enterprise adds Kubernetes budgets (a CRD) keyed by user, group, virtual key, model or provider, with spend held in Redis; shared counts across replicas are implied, not documented.
  - Anthropic's Claude apps gateway: free (no licence or seat fee), one container plus Postgres, spend caps per user, IdP group and organisation, by day, week or month. Group and organisation caps are per-developer defaults, not a shared pool. Costs are at list price unless the admin sets per-upstream, per-model contracted rates or a multiplier; the docs call it "a circuit breaker rather than an invoice". Claude tools only.
  - Respan gateway (Rust, MIT or Apache-2.0): launched 2026-10-20, described as pre-alpha in press coverage; its open-source docs show cost tracking but no budgets, while the marketing page claims per-customer spend limits.
  - Portkey: acquired by Palo Alto Networks (closed 2026-05-29), now the gateway of Prisma AIRS (per a competitor's blog; verify on the repository / vendor press release). Portkey open-sourced its gateway on 2026-03-24, claiming everything that previously required a SaaS subscription, including cost controls; a competitor's blog says persistent storage and compliance features stay in the cloud (unverified).
  - Kong, Apigee, Envoy, Cloudflare: not re-checked this round. Earlier notes (Kong and Portkey dollar budgets gated to enterprise tiers, Apigee tokens only, Envoy and Cloudflare per-user budgets relying on a client-sent user ID) came partly from competitor blogs and are unverified; none is relied on here.
  - TensorZero archived its repository in June 2026, and Helicone has been in maintenance mode since its acquisition by Mintlify in March 2026 (TensorZero per byteiota, Helicone per a competitor's blog; verify on the repository / vendor press release).
  - What remains true: among the gateways checked (2026-11-16), LiteLLM and Bifrost offer budgets at two levels for free; LiteLLM's reservation path has open accounting bugs, and Bifrost charges after the request, so its last request in a window can overshoot (per its own article). None documents exactly-once settlement, and none documents both caps holding under concurrency within Garmr's documented overshoot bound (hard cap: 5%). In Rust, agentgateway is the only active alternative with verified budgets; Respan's gateway is described as pre-alpha in press coverage, and LiteLLM's Rust path is due for /v1/messages on 2026-12-01.
- Specific quotes and numbers from customer conversations: TBD. Needs validation via structured notes from the author's customer conversations.
- 98% of FinOps teams now manage AI spend, up from 31% two years earlier (State of FinOps 2026, 1,192 respondents). The survey's top AI cost challenges, in the order listed, are visibility, allocation to business units and value/ROI (N=649; no percentages published). https://www.linuxfoundation.org/press/state-of-finops-survey-ai-value-and-skills-top-priorities-as-finops-matures-across-technology-value-98-manage-ai-90-saas-64-licensing-48-data-center-1
- Identity and attribution: only 47% of CISOs can identify all their agents (Okta, 2026). https://www.okta.com/newsroom/articles/global-ciso-insights-2026/
- The EU AI Act asks deployers to keep logs at least 6 months (Article 26(6)). https://artificialintelligenceact.eu/article/26/
- Anthropic's Claude apps gateway is the closest competitor for coding-agent buyers. See Competitor research for what it does and does not cap. https://code.claude.com/docs/en/claude-apps-gateway
- DevX drives adoption, but rarely alone (checked 2026-11-15). Redis's creator credits its zero-config start and a hello world in 5 minutes (https://oldblog.antirez.com/print.php?postid=201). Ollama won on ease of use, running the same engine as llama.cpp (https://sleepingrobots.com/dreams/stop-using-ollama/, a critic's blog).
- Counter-examples: git, nginx and Kubernetes beat friendlier rivals on network effects, performance and ecosystem (https://github.blog/open-source/git/git-turns-20-a-qa-with-linus-torvalds/). Caddy, with automatic HTTPS, holds under 1% of sites against nginx's 31% (https://w3techs.com/technologies/overview/web_server).
- Organisations increasingly gate tools chosen bottom-up: only 11% let engineers push self-chosen tools to production (Battery Ventures, 2023, a VC survey: https://techcrunch.com/2023/05/30/have-enterprise-buyers-finally-soured-on-bottoms-up-tech-sales/). DevX gets Garmr evaluated; correctness, audit and controls get it bought.
- Database distance dominates Garmr's overhead (primary, our own measurement, 2026-11-16, `docs/benchmarks.md`): against Cloud SQL Postgres 16 through the Auth Proxy at a 15 ms round trip, one request at a time, the soft cap added 37 ms p50 and the hard cap 123 ms p50, because each request makes 2 and 6 round trips. The overhead targets in Success Metrics assume Postgres in the gateway's zone (about 1 ms); two of the round trips can be cut (see the 4b plan's follow-ups).
- Large organisations' price sensitivity (a video interview with a software vendor's CEO, 27:13–28:10; one CEO's opinion, noted 2026-11-16, https://www.youtube.com/watch?v=_qRv_CveLik): large organisations now ask which model is used where, which features consume tokens and where to switch, because LLM spend is a growing budget line. Supports attribution by app or feature as well as by person and team.
- Build or buy (same interview and caveat, 30:01–31:30): companies at the speaker's company's scale build routing and gateway in-house, with a sizeable team. Third-party gateways suit smaller firms and firms where technology is not the core skill. Narrows who Garmr is for.
- Model provenance (same interview and caveat, 17:44–18:31): the speaker's company runs open-weight models but no Chinese models in production, because some customers object. Supports model allowlists by attribute, not only by name.
- Budgets are being blown (secondary, IDC as reported by Flexera and IDC's blog): 90.5% of organisations surveyed were over their 2026 token budgets by August; 9% could review AI costs weekly or more often; among 1,400 IT leaders, budgeting for token pricing was the top barrier when evaluating AI vendor pricing; engineering sees overruns live but cannot act, finance can act but sees the bill weeks late.
- Market size and stage (secondary, Gartner as reported by Kong and TrueFoundry): AI gateways under $250M a year, projected $1B by 2028; 15% of software engineering leaders have deployed one, 31% are rolling out, 22% evaluating; rated embryonic, 1–5% penetration. Gartner lists MCP gateway support as mandatory (as reported by Kong, a vendor that sells one).
- Prompt caching can make a gateway's cost figure wrong (checked 2026-11-16; the issue is primary, but the figures are one user's estimate). In LiteLLM issue #11364 (closed as fixed July 2026), a user with a ~70% cache-hit Anthropic workload recalculated spend 40–50% below LiteLLM's figure, which charged cache reads at the full input rate (not an invoice comparison). Providers count cached tokens differently (OpenAI inside prompt_tokens, Anthropic outside), so a single formula over- or under-counts depending on the provider (our inference from the providers' docs).
- Runaway agents (mixed): a catalogue of 63 confirmed budget-overrun incidents across 18 ecosystems (arXiv 2606.04056, primary, checked 2026-11-16); a Mandiant case of over 15,000 calls in under an hour for about $50,000 (as reported by Techstrong). Dollar figures in vendor blogs are unverified.
- Agent attribution is unsolved (primary, checked 2026-11-16): the FinOps Foundation says there is no accepted allocation method for multi-agent workloads; in a CSA and Aembit survey (228 respondents, January 2026) 68% could not very clearly distinguish agent actions from human ones (only 32% could); 69% said they can trace an agent's actions back to its context or initiator, but only 25% agreed strongly, and only 6% hold the initiating human responsible when an agent misbehaves.
- Practitioner lessons (experience reports on dev.to and a gateway vendor's blog, individual accounts; not one of the three grades, so leads rather than evidence): attribution before quotas; attribution by key breaks once a key is shared, identity holds; failed requests still cost input tokens; one attribution dimension is never enough; one gateway author's rule of thumb is that per-request cost summed over a period should be within 2% of the invoice (a vendor's claim); the 2% target in Success Metrics is our proposal, to validate in milestone 13.
- Chargeback standard (primary and secondary, checked 2026-11-16): FOCUS 1.5, due December 2026, adds requester columns (PrincipalId, CredentialId, RequesterDetails). LiteLLM's FOCUS export is experimental and reports request counts, not tokens; a FOCUS export proposed for Coder (PR #29253, v1.2, closed unmerged October 2026) set billed cost to zero and had no team attribution.
- Coding agents and protocol (primary, GitHub issues and source, checked 2026-11-16): Codex speaks only the Responses API. With its built-in OpenAI provider, base-URL override included, it tries WebSocket first and retries a failed upgrade about five times before falling back to HTTP/SSE (#19821, open). A custom provider entry uses HTTP/SSE unless `supports_websockets = true`.
- Shared provider quota (a vendor's claim, and practitioner blogs): provider rate limits are per organisation, so one job can 429 every team. A shared org-wide limit gives no team a floor; the post's remedy is sub-quotas under the org ceiling, enforced at a gateway, with interactive traffic ahead of batch (an individual's blog).
- **Sources, primary (checked 2026-11-16):**
  - LiteLLM multi-tenant architecture: https://docs.litellm.ai/docs/proxy/multi_tenant_architecture
  - LiteLLM Rust migration: https://docs.litellm.ai/blog/rust-migration-rerouted and https://docs.litellm.ai/rust-migration
  - LiteLLM issues: https://github.com/BerriAI/litellm/issues/34101, https://github.com/BerriAI/litellm/issues/34732 (not re-checked), https://github.com/BerriAI/litellm/issues/27639, https://github.com/BerriAI/litellm/issues/36926, https://github.com/BerriAI/litellm/issues/11364
  - LiteLLM stability update: https://docs.litellm.ai/blog/stability
  - LiteLLM FOCUS export: https://docs.litellm.ai/docs/observability/focus
  - agentgateway budgets: https://agentgateway.dev/docs/standalone/latest/documentation/llm/cost-controls/budget-limits/ and https://agentgateway.dev/docs/standalone/latest/documentation/llm/cost-controls/budget-limits/per-key/
  - Claude apps gateway spend limits: https://code.claude.com/docs/en/claude-apps-gateway-spend-limits ; https://cloud.google.com/blog/topics/developers-practitioners/announcing-claude-apps-gateway-for-google-cloud
  - State of FinOps 2026: https://www.linuxfoundation.org/press/state-of-finops-survey-ai-value-and-skills-top-priorities-as-finops-matures-across-technology-value-98-manage-ai-90-saas-64-licensing-48-data-center-1
  - FinOps for AI overview: https://www.finops.org/wg/finops-for-ai-overview/
  - CSA agent identity research note (not cited for its 28% figure, which the CSA/Aembit report does not support): https://labs.cloudsecurityalliance.org/research/csa-research-note-ai-agent-identity-sprawl-authorization-202/
  - CSA note on LiteLLM vulnerabilities: https://labs.cloudsecurityalliance.org/research/csa-research-note-litellm-ai-gateway-critical-vuln-chain-202/
  - Budget-overrun incident catalogue: https://arxiv.org/pdf/2606.04056
  - Codex WebSocket fallback: https://github.com/openai/codex/issues/19821
  - Coder FOCUS export: https://github.com/coder/coder/pull/29253
  - GitHub Copilot budgets: https://docs.github.com/en/copilot/concepts/billing-and-usage/organizations-and-enterprises/budgets
  - LiteLLM users and team budgets: https://docs.litellm.ai/docs/proxy/users
  - LiteLLM security advisories (GitHub): https://github.com/BerriAI/litellm/security/advisories
  - CVE-2026-33634 record: https://cveawg.mitre.org/api/cve/CVE-2026-33634
  - CISA Known Exploited Vulnerabilities catalogue: https://www.cisa.gov/known-exploited-vulnerabilities-catalog
  - agentgateway Solo Enterprise budgets (vendor docs): https://docs.solo.io/agentgateway/2.2.x/llm/budget-limits/
  - Claude apps gateway docs: https://code.claude.com/docs/en/claude-apps-gateway-deploy ; https://code.claude.com/docs/en/claude-apps-gateway ; https://code.claude.com/docs/en/claude-apps-gateway-config
  - Respan OSS gateway docs: https://www.respan.ai/docs/oss-gateway/introduction
  - GitHub Copilot changelog, 2026-05-29 (user-level budgets, GA 2026-06-01): https://github.blog/changelog/2026-05-29-updates-to-github-copilot-billing-and-plans ; Copilot usage-based billing: https://github.blog/news-insights/company-news/github-copilot-is-moving-to-usage-based-billing/
  - Cursor spend limits (vendor docs): https://cursor.com/docs/account/billing/spend-limits
  - Codex provider configuration (source): https://github.com/openai/codex/blob/main/codex-rs/model-provider-info/src/lib.rs
  - State of FinOps 2026 data: https://data.finops.org/
  - CSA/Aembit survey report (Identity and Access Gaps in the Age of Autonomous AI): https://cloudsecurityalliance.org/artifacts/identity-and-access-gaps-in-the-age-of-autonomous-ai ; press release: https://cloudsecurityalliance.org/press-releases/2026/03/24/more-than-two-thirds-of-organizations-cannot-clearly-distinguish-ai-agent-from-human-actions
  - FOCUS 1.5 release scope (FinOps Foundation): https://focus.finops.org/focus-1-5-release-scope/
- **Sources, secondary (analyst findings through summaries):**
  - Gartner market overview, via Kong: https://konghq.com/resources/reports/gartner-complimentary-report
  - Gartner Hype Cycle for AI governance, via TrueFoundry: https://www.truefoundry.com/blog/9-takeaways-from-gartner-r-2026-hype-cycle-tm-for-ai-governance-technologies
  - IDC, via Flexera: https://www.flexera.com/blog/product/idc-ai-cost-management/ ; IDC's blog: https://www.idc.com/resource-center/blog/ai-tokenomics-cost-governance-gap/
  - Forrester, agent control plane: https://www.forrester.com/report/your-ai-agents-need-an-independent-control-plane/RES200786
- **Sources, vendor blogs and individual reports:**
  - Bifrost enforcement: https://www.getmaxim.ai/articles/enforce-ai-budgets/
  - Portkey and Helicone, after their acquisitions: https://llmgateway.io/blog/portkey-alternatives
  - Respan gateway: https://www.respan.ai/ai-gateway
  - Token metering lessons: https://dev.to/manojkagitha/who-is-paying-for-this-token-metering-at-the-llm-gateway-3jlp
  - Attribution failure modes: https://rikuq.com/blog/finops/llm-gateway-attribution-harder-than-cloud-finops/
  - Cached-token pitfalls: https://langfuse.com/resources/engineering/llm-cost-management
  - Shared quota: https://tianpan.co/blog/2026/07/04/the-noisy-neighbor-is-you
  - FOCUS 1.5 scope commentary (tokeneconomics.com): https://www.tokeneconomics.com/projects/what-1-5-does-for-ai-cost-and-what-it-does-not/
  - TensorZero shutdown (byteiota): https://byteiota.com/tensorzero-shuts-down-what-oss-llmops-cant-survive/
  - LiteLLM advisory count (ajayk.sh): https://www.ajayk.sh/blog/ai-gateway-llm-gateway-explained-2026/
  - Portkey's own open-source release, 2026-03-24 (GlobeNewswire mirror): https://lite.aol.com/tech/story/0022/20260324/9677252.htm
  - Respan launch, press write-up: https://aiweekly.co/alerts/respan-launches-open-source-rust-ai-gateway-built-on-plugins
  - Solo blog, 2026-07-09 (agentgateway USD budgets): https://www.solo.io/blog/from-tokens-to-budgets-cost-management-in-solo-enterprise-for-agentgateway
  - Cursor per-member limits, forum thread of 2025-12-01: https://forum.cursor.com/t/individual-spend-limits-are-not-available-for-your-team/144929
  - Mandiant case, via Techstrong: https://techstrong.ai/features/how-to-stop-runaway-ai-agent-costs-before-they-hit-your-cloud-bill/
  - Codex WebSocket fallback, a third-party repository's pull request: https://github.com/PIsberg/llm-fw/pull/569

## Users
- **Primary**: Platform and FinOps teams in large organisations who give developers access to LLMs and must control and attribute spend per developer and per team.
- **Secondary**: Individual developers, who need to see their own remaining budget.
- **Initial user**: The author, as a solo developer learning Rust and dogfooding the gateway.
- **Clients** (the software that calls Garmr, on behalf of the users above):
  - **Developer tools**: coding assistants and IDE integrations such as Claude Code, run by a person, one key per developer per team. Only API-billed traffic can pass through Garmr. Vendor-billed tools (Cursor and ChatGPT-plan Codex by seat, Copilot by AI credits) never pass through Garmr in their own modes (bring-your-own-key modes can, except Responses-only tools such as Codex until the Responses API decision). GitHub Copilot has per-user budgets (changelog, GA 2026-06-01). Cursor's per-member limits are Enterprise-only (its docs; the change dates from 2025, per a forum thread). For ChatGPT-plan Codex this is unverified (press summaries only; OpenAI's pages could not be checked). Garmr does not promise one view across them.
  - **Agents**: autonomous workloads with no person behind each request, on managed agent platforms (Google Cloud's agent platform, Amazon Bedrock AgentCore) or self-hosted agent frameworks. Their traffic is sustained and parallel, and a refusal fails a task partway with no one watching.
- **Not for (MVP)**: Consumer apps billing their own end customers, or teams that need a hosted SaaS. It is also not for LLM experimentation or optimization, which Garmr does not do (TensorZero, the nearest tool, was archived in June 2026, per byteiota; verify on the repository). Nor is it for large technology companies that staff their own gateway team (see Evidence).

## Hypothesis
We believe **a lean, single-container Rust gateway whose dollar caps hold under concurrency and whose recorded cost matches the provider's invoice** will **let platform teams control and attribute LLM spend without LiteLLM's operational and security overhead** for **platform and FinOps teams**.
We'll know we're right when **3 design partners from the author's customer conversations run it in production**. Each answers first: "why not Bifrost, agentgateway or the Claude apps gateway?"

## Success Metrics
| Metric | Target | How measured |
|---|---|---|
| Design partners in production | 3 | Direct confirmation from partners; each answers first "why not Bifrost, agentgateway or the Claude apps gateway?" |
| First proxied request (developer experience, top priority) | Within 5 minutes and 3 commands, starting from `docker run` | Timed run-through on a clean machine |
| Added latency from the gateway | soft cap (formerly `loose`): under 10 ms p99; hard cap (formerly `strict`): under 50 ms p99 (raised by the CEO on 2026-11-17 from 5 ms and 20 ms, because the gateway's overhead is small against LLM call times; the split was decided 2026-11-06: the hard cap makes a durable reservation before sending). Both are per request, one request at a time on a budget (decided 2026-11-15); concurrent requests on one budget queue on its counter rows, are reported separately in `docs/benchmarks.md`, and get their own target in milestone 5 with the reservation redesign. Excluding provider time; Postgres round trip ≤ 1 ms | Load test against a mock provider (`tests/overshoot`) |
| Budget overshoot, hard cap (the default) | no more than 5% over the cap; only usage above the estimate can overshoot (measured 1.042× with input 20% over the estimate) | Concurrency test with simultaneous requests at the cap (`tests/overshoot`) |
| Budget overshoot, soft cap | not bounded: everything in flight when the budget runs out still counts. Recorded, not a target (measured 10–11× with 200 requests at once on a $1 cap) | Same test under soft cap |
| Admission throughput per org | TBD. Needs validation: the request rate of a realistic agent fleet | Load test with many keys in one org against a mock provider |
| Container image size | TBD. Needs validation via benchmark against LiteLLM | Image registry |
| Security patch burden | TBD. Baseline to verify: LiteLLM's GitHub security page lists 19 advisories published in 2026 (checked 2026-11-16), three of them on CISA's Known Exploited Vulnerabilities list (CVE-2026-42208, -42271, -59822), against Garmr's cargo deny advisory count and dependency count. | Dependency audit |
| Cost accuracy | Garmr's recorded cost within 2% of the provider's reported cost per period, cached and reasoning tokens included (target proposed 2026-11-16; needs validation in milestone 13), excluding requests flagged `unpriced` (until milestone 16) and failed calls (see Pricing), which the reconciliation reports separately; OpenAI's regional uplift is a known gap until priced | Reconciliation job; and a public test against a cache-heavy workload (see Open Questions: a reproducible gateway audit) |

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
- **Drop-in compatibility:** existing OpenAI and Anthropic SDKs work by changing only `base_url` and the key, for the Messages and Chat Completions APIs; Responses-only clients such as Codex can't pass through until the Responses API decision (see Open Questions), and `docs/limitations.md` says so; the quickstart is no longer than LiteLLM's (about 10 lines).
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
  | Wire format | Anthropic, OpenAI Chat. Each reads requests, rewrites bodies and parses usage. | Bedrock, Vertex (milestone 8); OpenAI Responses (see Open Questions) |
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

  Plus `garmr-extension`, the SDK. Layering inside crates is enforced with lints. Split further only when a boundary stops changing. Optional subsystems (OTel, guardrails, later MCP) sit behind Cargo features.
- **Gates.** A latency benchmark in CI holds the PRD's targets before and after: soft cap under 10 ms p99, hard cap under 50 ms p99 (raised from 5 ms and 20 ms on 2026-11-17, Success Metrics). The test suite, both live scripts and the smoke test stay green.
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
- **Actor type.** Each request is recorded as one of person, agent, agent_for_person (an agent with a verified end user) or app_for_person (an app, named by its app id, serving a verified end user with no agent: a valid and smaller case). Derived from the identity already on the request, never sent by the client: an agent id makes it agent or agent_for_person; otherwise a verified end user makes it app_for_person, with the app id from the key's admin-set `app` tag (see Open Questions, attribution tags); otherwise person. Usage reports and metrics can filter and group by it. Decided 2026-11-16, and "actor" is kept for this (and for RFC 8693's `act`, the same sense): the admin API's audit field `actor`, the admin caller, gets another name: `changed_by` (decided 2026-11-16), beside the existing `created_by`; storage keeps `admin_audit.actor`; done in the 4b hardening branch (H7). Open for milestone 6a: a verified end user with neither an agent id nor an app id.
- **Delegation chain:** RFC 8693 `act` claims are recorded for audit; authorisation is based on the outermost actor.
- **Forwarding to providers:** a keyed hash (HMAC, per-org secret) of the end user goes to providers' abuse fields (OpenAI `safety_identifier`, Anthropic `metadata.user_id`, Bedrock `requestMetadata`), truncated to each provider's limit. A client's raw value is never forwarded.
- **Privacy:**
  - end-user ids are never used as metrics labels;
  - personal data is hashed at the edge;
  - storage and erasure of plain ids is decided in milestone 6.
- **IdP groups (milestone 6a).** Group claims in a validated IdP token map a member to teams, select per-group model allowlists, by name or by model metadata tag (see Model metadata), and supply the member's cost centre (see Open Questions, cost centre). Single sign-on for people and roles: not planned in this project.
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
  - approval or top-up workflows: not planned in this project.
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
- Failed calls (decided 2026-11-16). A provider error status returned before generation (429, 5xx, a refused 4xx) settles at $0, flagged `upstream_error`: charging the estimate would let a burst of 429s drain members' budgets for calls nobody billed. An error after generation started (an error event mid-stream, a stream cut short, a client that leaves) settles at the larger of the estimate and the counted usage, never $0, as it does today. Milestone 13's reconciliation checks each provider's bill; a provider found to charge for errors gets a per-provider rule that meters them. Follow-ups outside the PRD (the 4b plan): `docs/usage-accounting.md` stops saying Anthropic doesn't bill failed requests (it isn't documented), and CLAUDE.md's "never report zero" rule names provider error statuses as its documented, flagged exception beside forwarded unpriced models. Noted 2026-11-16, from the code (not yet run against a live provider): a provider's 4xx or 5xx settles at $0, flagged `upstream_error`, for both wire formats and for hosted and self-hosted providers, so any input tokens a provider bills for a failed call are not recorded. A client that leaves after the request was sent, a stream cut short and an upstream failure after sending are each charged at least the admission estimate, flagged. Apart from provider error statuses and the 3xx responses Garmr answers with a 502, the only $0 outcomes of a failed or unpriced call are a request that never reached the provider (a connection that never opened, or a client that left before the request was sent) and a forwarded unpriced model (flagged `unpriced`, until milestone 16); a model an operator configures at $0 also settles at $0, by design.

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
- **Spend-rate alerts.** A key, member or agent (by agent id) spending faster than a configured rate (dollars per hour) emits an event. This catches runaway agent loops before the budget does. Alert only by default; the opt-in breaker (`on_rate_exceeded = "block"` per key or agent, milestone 9) can block.
- **Quiet by default:** no event when nothing crosses a line. Each event carries the ID of the request that crossed the line (for a rate alert, the window and its first and last request IDs) and where to look it up in the admin API, so an operator can drill down.
- **Forecast.** The "my budget" endpoint and the admin API report a projected exhaustion date for each budget, from spend so far this period. No new data: it reads the spend counters and the period start, so it also works in ephemeral mode. (Proposed 2026-11-16; milestone 9, with the notifications.)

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
- API keys are the security model: gateway keys for members and agents, service keys for admins. From milestone 6a, callers can also present a validated IdP token. Single sign-on for people is not part of this project (see Open source commitments).

### Clients
- A client connects by changing only its base URL and key, for the Messages and Chat Completions APIs (Responses-only clients such as Codex excluded; see Developer experience). No Garmr-specific SDK.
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
- **What stays open, permanently.** Everything needed to enforce and audit spend: dollar and token budgets at every level (org, team, member, end user), hard and soft caps, the ledger and the audit log of admin changes, pricing and overrides, routing and fallback, rate limits, caller identity needed to enforce budgets (gateway keys and IdP token validation), the admin API with full and read-only admin keys, metrics and export, and the extension contract.
- **Governance.** Decisions are made in public issues and ADRs. Maintainers are listed in MAINTAINERS.md, with how to become one. The goal is maintainers from at least two organisations, and then a neutral foundation home.
- **Security.** Report vulnerabilities privately (SECURITY.md). Releases are signed and ship an SBOM. Dependencies are gated by `cargo deny` in CI. No `unsafe` code (`#![forbid(unsafe_code)]`).
- **No telemetry.** Garmr never sends data to its authors or any third party. Any future usage reporting will be opt-in and documented.
- **Honest claims.** Benchmarks ship with a harness anyone can rerun; no competitor numbers others can't reproduce. A guarantee is claimed only once a test proves it.

## Scope
**MVP**: an Anthropic-only gateway in a single container, with gateway-issued keys mapped to developer and team. It enforces dollar and token budgets per developer and team, with reset periods and block-on-exhaustion. Costs come from the built-in price catalog, with org overrides. Remaining budget is reported in response headers and through an endpoint, with usage logs and metrics.

**Out of scope (MVP)**. Bullets now on the roadmap cite their milestone.
- An admin UI. Not planned in this project.
- Semantic or exact caching of LLM responses. It's a different value proposition, parked.
- Built-in PII redaction, secret scanning and prompt-injection detectors. Not planned in this project; milestone 10 builds the guardrail slot and callouts to services such as Presidio or Model Armor.
- MCP / A2A proxying. MCP is milestone 17; A2A is parked. Table stakes for agent gateways, but not core to the budget problem.
- Platform-specific deployment (Cloud Run, Kubernetes CRDs). The target is a generic container first.
- Billing, invoicing, chargeback exports: post-MVP.
- OIDC/JWT and identity-provider groups: milestone 6a. Single sign-on for people and roles: not planned in this project.
- Providers other than Anthropic: milestones 4 and 8, in the order of the table.

## Delivery Milestones
<!-- Status: pending | in-progress | complete | not planned -->

**Committed:** milestones 4b to 8. **Directions:** milestones 9 to 17, planned but not promised; their order and scope may change with user feedback.

Re-prioritised and confirmed 2026-11-06, and re-prioritised again on 2026-11-15 (see the footer). Order: budgets stay trustworthy first, then providers are added one at a time, then the operational work. Milestones 6b and 14 are not planned in this project (2026-11-17); their numbers are kept so the others keep theirs. Former numbers are in brackets.

| # | Milestone | Outcome | Status | Plan |
|---|---|---|---|---|
| 1 | Anthropic passthrough | A developer calls Claude through the gateway with a gateway-issued key, including streaming. Usage is logged per developer and team. | complete | `.claude/plans/ai-gateway-m1-anthropic-passthrough.plan.md` |
| 2a | Dollar & token budgets | Budgets per developer and team are enforced, with reset periods, from a Postgres ledger. Costs come from the built-in price catalog with org overrides. Admin API with a bootstrap token and an audit log. Outage and exhaustion policies are selectable, and so is the enforcement strategy: strict (reserve the estimate before sending) or loose (refuse only once a budget is used up, charge after the response). | complete | `.claude/plans/ai-gateway-m2a-budgets.plan.md` |
| 2b | Admin service keys (re-scoped 2026-11-06) | Admin keys issued (with the bootstrap token only), listed and revoked (by any admin credential) through the admin API; otherwise an admin key can do what the bootstrap token can. Hashed at rest, shown once. Audit rows name the key that made each change. Budget import, dry-run previews, the CLI and MCP move to later milestones. Team-manager and finance roles and SSO: not planned in this project (2026-11-17). | complete | `.claude/plans/ai-gateway-m2b-admin-access.plan.md` |
| 3 | Developer visibility [was 3] | Remaining budget in response headers and from the "my budget" endpoint. Prometheus metrics. A refusal the client must not retry, with a clear reason. | complete | `.claude/plans/ai-gateway-m3-visibility.plan.md` |
| 4 | Second provider: OpenAI-compatible upstreams [was 6, first part] | The provider layer: `[[providers]]` in config, a `WireFormat` enum (Anthropic Messages, OpenAI Chat), routing by exact model name, no fallback. A same-format pass-through `POST /v1/chat/completions`, with errors in OpenAI's shape. Models no provider lists go to one provider only if the operator sets `unlisted_models = "forward"`; they are recorded at $0, flagged `unpriced`, until back-priced (milestone 16). Exact OpenAI usage metering, with streamed usage forced on (`stream_options.include_usage`). A stream without usage is uncertain and charged its estimate. Prices are keyed by (provider, model): a dated OpenAI catalog with service tier and long context as price dimensions, and self-hosted rates from config, where an explicit $0 is allowed. Metrics carry a `provider` label. Launch set: OpenAI, vLLM and Ollama (vLLM and Ollama each checked live). DeepSeek and the others follow one at a time, each with a live check. | complete | `.claude/plans/ai-gateway-m4-openai-compatible.plan.md` |
| 4b | First run and developer experience (new) | Ephemeral mode (see Deployment): a gateway starts from `docker pull` and `docker run` with a provider key. Container contract: listen on `$PORT` (binding `0.0.0.0` in the image); log to stdout; health and readiness checks, with readiness only once the key snapshot has loaded; graceful SIGTERM shutdown; config and secrets from env or files. Optional single-port mode: the admin API and metrics served on the gateway's port at `/admin/v1/...` and `/metrics`, each keeping its own token. It is off by default, and the three separate listeners remain the default; it is for platforms that expose one port per service (Fly.io, Railway, Cloud Run). Published multi-arch images (amd64 and arm64) and static binaries, from a release workflow: semver, changelog, signed images, SBOM, `SECURITY.md` and CI. `garmr init`, `garmr check` (prints the resolved routing table: model → provider → price source) and `garmr version`. `GARMR_CONFIG`, with no provider required by default. `GET /v1/models`. An `x-garmr-cost-usd` header on every response. Stable refusal reason codes, with the request ID and reset time, in both error shapes. A README rewrite, `docs/limitations.md`, and a short page of platform gotchas in `docs/`. The vocabulary freeze: the glossary, renames with aliases, slugs in the admin API, and a draft of the `[[extensions]]` config shape. **Metric:** first request within 5 minutes and 3 commands. **Open-source readiness:** public CI on every PR (fmt, clippy, tests against Postgres, coverage, `cargo deny`, the OpenSSF Scorecard); `SECURITY.md` with private vulnerability reporting; signed images (cosign), an SPDX SBOM and SLSA provenance; `GOVERNANCE.md`, `MAINTAINERS.md`, `CONTRIBUTING.md` with the DCO, the Contributor Covenant 2.1 and a policy on disclosing AI assistance; `#![forbid(unsafe_code)]`; a CHANGELOG (Keep a Changelog), semver and an MSRV policy (latest stable minus two); the callout schema published as a crate; a benchmark harness anyone can rerun; the OpenSSF Best Practices "passing" badge; `.claude/` curated as public design history or untracked; labelled good-first issues and GitHub Discussions. | complete | `.claude/plans/ai-gateway-m4b-first-run.plan.md` |
| 5 | Modular architecture | Keep the Architecture section's design, re-sliced by value. **5a, the kernel:** the phases, the settlement guarantee and the completed event. The store slot gets two backends (memory, from 4b's ephemeral mode, and Postgres). Decision records can be looked up by request ID through the admin API (`GET /admin/v1/requests/{id}`). **Model aliases with ordered fallback** before the first byte (for example `chat = [ollama:llama3.1, openai:gpt-6-luna]`), pulled forward from routing. The per-org hard-cap ceiling (about 320/s at a 1 ms Postgres round trip) is fixed by admitting from memory ([ADR 0007](../../docs/adr/0007-admission-from-memory.md), decided 2026-11-16): loose admits from the in-memory spend counters with a resync of every gateway's spend about once a second, and strict runs in two zones (from memory far from the cap, today's locked Postgres path near it, with a fail-safe threshold); no external counter store; leases only on evidence. This supersedes the one-statement reservation. Acceptance includes the audit's overshoot criteria with several gateways near the cap, and loose and strict latency against the targets. **Pre-flight cost** (`POST /garmr/v1/estimate`, on 5a's admission phases, holding, sending and writing nothing; its estimate and hold equal the real request's) and **the stable budget read** (`GET /garmr/v1/budget` declared stable and versioned, from memory with `as_of`, advisory, polling only) come here too (portal decision, 2026-11-27). **5b, policies:** rate limits in requests and tokens per minute per key, member and team, plus one shared per-provider tokens-per-minute ceiling refused before the provider would 429 (decided 2026-11-21); budgets per key inside the member's, as per-key counters, so spend shows by tool on one member budget (portal decision, 2026-11-27); plus **per-end-user budgets from a trusted key** (a key may assert end users, whose budgets are created from a plan template on first sight; spend reported by end user). **5c, callouts:** `garmr-callout/v1`, with FastAPI and Hono templates, a published JSON Schema, a `garmr callout test <url>` CLI and a worked example; mTLS or signed requests to callouts; a data classification per callout; and the unstable `garmr-extension` SDK. The four-crate split moves to 5c, where the SDK first needs a public kernel crate (decided 2026-11-30: splitting crates while four streams run in parallel would make every pull request a conflict over moved files). No behaviour change for existing features; the latency gate holds. Two requirements from [ADR 0008](../../docs/adr/0008-what-stays-open.md), checked when this milestone's plans are written and opening no slot early: admin sign-in is pluggable through the public contract, so anyone can add a sign-in method without changing Garmr, and every admin action or read ships as an admin API route, so everything can be scripted. | pending | `.claude/plans/ai-gateway-m5a-kernel.plan.md`, `.claude/plans/ai-gateway-m5b-policies.plan.md` |
| 6 | Identity and attribution | Two phases in one milestone. **6a:** IdP JWT validation (issuer trust and JWKS per org, audience, expiry, `jti`, mapping to a membership); verified end users through JWT, beside 5b's trusted-key end users, with an end-user subject on each request (verified or asserted); per-end-user budgets; **rate limits per end user and per identity**, on the policy slot from 5b (per instance until milestone 7 shares them); agent and run ids; the hashed id forwarded to providers; delegation chains recorded; actor type recorded on every request; **agent principals** with a named owner, on-behalf-of proven by the IdP token on the actor type; member-minted child keys only once cascading revocation and per-key budgets exist, then with the child's cap inside the parent's counters, expiry no later than the parent's, depth 1, a minting rate limit and an audit row per mint, all under the intersection rule; until then child keys through the admin API only (Engineering's condition, accepted in full); every ledger entry carries the actor type and chain, with an admin API read of ledger entries by member, agent, team and period (portal decision, 2026-11-27); **per-group model allowlists**, by name or by model metadata tag (see Model metadata), and **cost centres** taken from IdP groups (both moved in from 6b on 2026-11-17). **Read-only admin keys** (added 2026-11-17, now on the permanent open list): an admin key issued read-only may call every admin API read (lists, spend, the audit log, the catalog) and no change, refused with 403 `permission_error`, issued and revoked as 2b's keys are, and recorded in the audit log. They come here, before milestone 9, so that milestone's audited read of captured prompts can be kept from them. **The person a change was made for** (decided 2026-11-17): an admin API change may name the person it was made for (`on_behalf_of`), recorded in its audit row beside `changed_by` and marked as asserted by that key, not verified. Any key holder may use it, so a tool acting through one service key (a team's own scripts or portal) leaves an audit log that names people, with no private hook. The named roles (team manager, finance read-only, auditor) are not planned in this project. 6a's plan checks ADR 0008's two requirements (admin sign-in pluggable through the public contract; every admin action or read an admin API route), since its token validation is where an outside sign-in method would plug in. **6b:** single sign-on for people and roles: not planned in this project (2026-11-17). | pending | — |
| 7 | Production hardening (new, from the core of old 13) | TLS and mTLS on Garmr's listeners; egress proxy support; separate Postgres roles; tested multi-instance (several gateways on one Postgres; leases only on measured near-cap contention, ADR 0007); a Helm chart; secret rotation without a restart; a backup, restore and upgrade guide; the safe multi-instance default for `on_store_unavailable`, with a startup warning. | pending | — |
| 8 | Provider reach: Bedrock, Vertex AI, Azure OpenAI and cross-format translation [was 7] | Claude, Gemini and other models through Amazon Bedrock (the Converse API, SigV4) and Google Vertex AI (service-account auth); Azure OpenAI as an OpenAI-format provider. Any client format reaches any model: OpenAI-format clients reach Claude, and Anthropic-format clients reach OpenAI-compatible, Bedrock and Gemini models, streaming included. Translation covers the features both sides support; anything else is refused with a clear error. Budgets apply the same way. One translation layer serves every format pair. **Slices** (decided 2026-11-30): (1) Claude through Vertex AI and Bedrock in the Anthropic body (`rawPredict` with `vertex-2023-10-16`; Bedrock's InvokeModel with the Anthropic body and the `anthropic_version` Bedrock's docs give, read on the day), reusing the Anthropic parsers, plus Gemini through Vertex's OpenAI-compatible endpoint with its usage quirks; token minting from a service account and SigV4 signing; ADR 0006's aliases accepted with it, since Claude then has a second provider; (2) Azure OpenAI as an OpenAI-format provider (API version, key or Entra token); (3) cross-format translation, after the cloud slices, as its own slice: it is provider-neutral and no cloud slice needs it. Each slice is built against the clouds' published API docs and recorded fixtures; live checks stay manual scripts the maintainer runs. | pending | — |
| 9 | Audit logging and OTel export [was 8] | Request metadata is always logged. Optional prompt and response capture goes to a store the customer controls, with retention settings (the EU AI Act asks deployers to keep logs at least 6 months). Through Garmr, captured prompts and responses are readable only through an admin API read that is off by default, and each read is itself audited. Who may read: only an admin key issued for that read alone (a capture-read key, which can do nothing else), never a full or read-only key by default (decided 2026-11-17: an operator, or an outside role system, can grant prompt access without full admin rights; the details are settled in this milestone's plan, on the public admin API); the store itself is the customer's to protect. Every other view shows request metadata only. OpenTelemetry GenAI spans (`gen_ai.*`, `user.hash`, `gen_ai.agent.id`). W3C `traceparent` is always accepted from the client, so Garmr's span joins the caller's trace; Garmr sends its own child context on to a provider only where the operator turns it on, off by default (hosted providers don't share their traces, so it would only hand them a linkable ID; useful for self-hosted ones), decided 2026-11-16. Built as sinks on milestone 5a's completed event. SIEM export first. Budget-threshold and spend-rate events to a webhook sink; an opt-in spend-rate breaker (`on_rate_exceeded = "block"` per key or agent, off by default) refuses with `retry-after` once the rate is exceeded; and a projected exhaustion date in the my-budget endpoint and the admin API (see Visibility). | pending | — |
| 10 | Guardrails [was 9] | The guardrail slot and callouts to external services (Presidio, Model Armor, Prisma AIRS and the like) through `garmr-callout/v1` (milestone 5c), with per-slot fail rules, and a worked example of a Presidio callout for PII redaction. Request-side only at first; response checks run after the stream, never inside it. Built-in PII redaction, secret scanning, prompt-injection and jailbreak detectors are not planned in this project (2026-11-21). | pending | — |
| 11 | Declarative control plane (new) | A GitOps `garmr apply` of orgs, teams, budgets, policies and overrides from files, with diff and dry run. The files are the seed format, grown (routing assignments from milestone 12 included), so an ephemeral gateway runs straight from them (`GARMR_SEED_FILE`) and a durable one applies them: one format for both modes (noted 2026-11-16). A two-person approval is not planned in this project (2026-11-21). | pending | — |
| 12 | Routing strategies [was 10] | **Routing is built entirely on strategies** (decided 2026-11-15): there is no routing outside them. Today's exact-name routing becomes the built-in `static` strategy, and ADR 0006's pinned aliases are a constraint no strategy may override. A **strategy engine** designed for UX and performance: a few high-level strategies an admin can pick in one line, combinations of them, and a way to build one's own at a finer grain; compiled once into the org's or team's plan (the kernel's compiled plan) so choosing costs no per-request interpretation. Routing becomes **strategies** an admin chooses per org, team or route. A model may be served by more than one provider; today's rule of one provider per model per format gives way to a strategy's choice. **Built-in strategies:** static (today's exact-name routing), weighted, health-aware (recent errors, latency and 429s), cost-aware (the cheapest healthy provider of the same model), budget-aware (a cheaper priced alias near a budget limit), and fallback, only before the first byte. Simple alias fallback is already in 5a. **Composition:** strategies combine where it makes sense, for example a fallback chain over health-aware weighted providers, and nonsensical combinations are refused when loaded. **Custom strategies:** admins can write their own. Every strategy is a file that can be kept in git, validated before use, and loaded or reloaded by an admin when needed, with a dry run that shows where sample requests would go. Every strategy respects budgets: it never routes to a provider or model with no price unless `unlisted_models` allows it, and a cheaper-model action never costs more than the original. Approval and top-up workflows are not planned in this project. **Two layers, and ephemeral mode is a requirement** (decided 2026-11-16): strategy *definitions* (named, reusable) live in the config file beside `[[providers]]`, with a deployment default, so a gateway with no database and no seed still routes; *which org, team or route uses which strategy* is control-plane data, from the seed in ephemeral mode, the admin API in durable mode, and milestone 11's files. Every built-in strategy works in ephemeral mode: what it keeps (health, latency, circuit breakers) is per instance in memory in both modes. The dry run extends 4b's `garmr check` routing table (offline: "this request, from this team, goes to this provider at this price, because"). Reloading definitions on a file change or SIGHUP swaps the compiled plan without restarting, so an ephemeral gateway keeps its in-memory spend while strategies are tuned (the same mechanism as milestone 7's secret rotation). A strategy that counts against a provider allowance (credits, committed spend; see Open Questions) warns in ephemeral mode, where that count resets on restart, as budgets already say. Design to be done when this milestone starts (see Open Questions). Custom strategies use milestone 5's router phase, via callout (B) or library (A). Content-based automatic routing (a decision model reads the request and picks a model) is one such custom strategy: opt-in, never built into the core, and a placeholder for now (decided 2026-11-16; see Open Questions). The router trait is defined in this milestone, when it first has real implementations. | pending | — |
| 13 | Provider reconciliation and chargeback export [was 11] | A report-only job (hourly or daily) compares Garmr's ledger with each provider's usage and cost reports and warns on drift. Anthropic first, then each provider added so far. Provider cost shown beside Garmr's spend. Adds CSV and FOCUS period-closed exports by cost centre, targeting FOCUS 1.5 once ratified (December 2026): the requester columns carry the member and key, token quantities are exported per token kind, labelled with TokenDirection and TokenCacheAction (input, output, cache read, cache write), with reasoning tokens as Output, since FOCUS 1.5 has no reasoning value (an `x_` column if a separate count is wanted), list cost comes from the catalog and contracted cost from the org's overrides. | pending | — |
| 14 | Control-plane UI [was 12] | Not planned in this project (2026-11-17); the number is kept. | not planned | — |
| 15 | Deployment and scale-out [was 13] | Optional separate gateway and admin images, for teams that want to split the planes; multi-region and data-residency guidance. The hardening core moved to milestone 7 (decided 2026-11-15). | pending | — |
| 16 | Back-pricing unpriced usage [was 14] | When prices for a previously unpriced model become available (a catalog update or a price override), re-price the ledger's settle entries flagged `unpriced` (forwarded models recorded at $0, milestone 4), move the dollar spend counters by the difference, write one audited adjustment entry per request (append-only, never editing the settle entry), and report what changed. | pending | — |
| 17 | MCP gateway [was 15] | After everything for the AI gateway is complete. An MCP gateway that reuses Garmr's identity (6), guardrails (10), ledger and policies: per-group tool allowlists, per-call audit, per-tool budgets, OAuth 2.1 per the MCP authorization spec (no token passthrough), and ID-JAG / Enterprise-Managed Authorization if its triggers have been met. A tool registry is not planned in this project (2026-11-21). | pending | — |
| Parked | CLI beyond `init`, `check`, `version` and `callout test`; semantic or exact caching; prompt management; ID-JAG (until its triggers, see Identity); A2A proxying | Weak demand, or no client for it yet. Revisit when real users need them. `garmr init`, `check` and `version` moved into 4b. | parked | — |

### Order of work: the fast plan (decided 2026-11-30)

The board asked for everything through milestone 17 as fast as quality allows (2026-11-29). Speed comes from parallel streams, never from a weaker bar: every milestone keeps its acceptance tests. The order inside each stream is Product's; the milestone table above stays the scope.

| Stream | Order | Starts |
|---|---|---|
| A, the critical path | 5a (`.claude/plans/ai-gateway-m5a-kernel.plan.md`), 5c, 6a, 10, 17 | now |
| B | test-speed step B (#26, the 4b plan's "Make the tests fast"), 5b (`.claude/plans/ai-gateway-m5b-policies.plan.md`), 7, 15 | now |
| C | 9, 11, 12, 13 (direct providers only; FOCUS chargeback export there as parity, portal item E), 16 | once 5a's slice 1 (the kernel phases) is merged |
| D | 8, in the slice order in its row | now; touches `provider/` and `config/`, not `proxy/`, and rebases on 5a's slice 1 where both touch a file |
| E | 17 on paper only: the PRD section and an ADR draft by 3 December; Engineering records MCP fixtures after | now; no milestone 17 code before stream A reaches it |

**First target, Sunday 6 December:** 5a's first half merged (slices 1 to 3: kernel phases, loose from memory, two-zone strict), step B merged, 5b in review, milestone 8's first slice passing against recorded fixtures. 5a's second half (pre-flight cost, the stable budget read, aliases with fallback, the decision lookup) follows by Friday 11 December.

**The bottleneck is review and merge, not writing code.** At most one code pull request per active stream waits on review, plus at most two small docs or CI pull requests; the Reviewer takes stream A first, then B, then D, then C. A stream with its slot full starts nothing new: it writes tests and the next slice's design.

**If usage limits bite,** stop C first, then D, and say so in the run reports.

## To check later (as of 2026-11-16)

Open items when this session ended. Start the next session here.

**Launch (Product, 2026-11-16): `.claude/plans/launch-v0.1.0.plan.md`.** The checklist from here to a public repository with v0.1.0 final, with owners: the history rewrite (authorised by the CEO on 2026-11-16, superseding Task 21's "no rewrite"), images that report their commit, v0.1.0 final, the quickstart check, the benchmark rerun, then on the day: public, Discussions, private vulnerability reporting, the `main` ruleset, the social preview and Marketing's launch week. Launch date Tuesday 24 November 2026 (Sydney), approved by the CEO on 16 November; go/no-go at the weekly review on 23 November. Handoffs 05 and 06 are merged (#25, #26); 07 and 08 (README status, Postgres placement, the security address) are approved for one docs pull request before launch. v0.1.0 is tagged after the quickstart check on 18 November. After launch: test-speed step B (#37, after the tag; step A merged in #32), then milestone 5a (Product writes its plan, with ADR 0007 on admission without Postgres on every request, the CEO's decision of 16 November). The Show HN still waits for milestone 5.

**Milestone 4b is complete** (2026-11-16, merged in #29). Its last pull request: the CHANGELOG (12), the README rewrite (16), `scripts/first-run.sh` (17), the ephemeral bench (18), the rest of 19, the review (20) and the scan and `.claude/` curation (21; no real secret or personal data found; the maintainer chose to remove the old Google Cloud project ID from history anyway, done 2026-11-16, with `v0.1.0-rc.1` re-tagged and re-signed). After it merges, only the maintainer's launch-day items remain: make the repository public, enable private vulnerability reporting, upload the social preview, enable Discussions and swap in its link. Before making it public: the old project ID is still reachable through GitHub's pull request refs (#21 to #29), so a GitHub Support ticket (raised 2026-11-16) asks to dereference them and clear cached views. Go public only once the old commit answers 404, or after recreating the repository if Support declines (the 4b plan's "History rewrite"). Then the test-speed task (the plan's Review follow-ups). **Task 9 (renames with aliases, the vocabulary freeze) is done and merged into `main`** (2026-11-16; see the plan's Progress): the Vertex live check and the compose smoke test pass on the new names, coverage 97.21%. Its open items (the `config.rs` split, the CHANGELOG entry for the renames and the metrics changes, removing the aliases at 1.0) are in the plan's Review follow-ups. Planned and confirmed 2026-11-15 in `.claude/plans/ai-gateway-m4b-first-run.plan.md`: 21 tasks in the three phases below (no history rewrite unless the scan finds something; `.claude/` stays tracked, curated). Task 1 is done. **Wave 1 is done** and merged into `m4b/wave-1` (2026-11-15; see the plan's Progress): Tasks 2, 6, 8, 11, the first part of 12, 15, the stub upstream and benchmark halves of 17 and 18, and two Task 19 items; Tasks 13 and 14 are written but not yet run on GitHub. **Wave 2 step 1 is done** and merged into `main` (2026-11-16; `533b178..6915a77`, see the plan's Progress): Tasks 3 (banner, `/readyz`, store mode), 4 (single-port mode), 5 (`init`, `check`, `version`), 7 (the cost headers) and 10 (slugs and `*_usd` in the admin API). Its open items (the Docker manual check, `commit unknown` in images, `init`'s `garmr.toml` against `serve`'s default path, and the review LOWs) are in the plan's Review follow-ups. Task 9 ran alone because it touched the same handlers, config keys and metrics. Phases:
1. **Zero to first request:** ephemeral mode, the container contract, `init`/`check`/`version`, `/v1/models`, the cost header, refusal reason codes.
2. **The vocabulary freeze:** renames with aliases, slugs in the admin API, one provider declaration, `[[extensions]]`.
3. **Open-source readiness:** CI, signed multi-arch releases, SBOM, the community and security files, the README rewrite, `docs/limitations.md`, the platform-gotchas page, and the 5-minute fresh-clone check. Git history: decided 2026-11-15, no rewrite unless the pre-publication scan finds a real secret (see the plan's Decision 8).

**The hardening branch is done and merged into `main`** (2026-11-16; `.claude/plans/ai-gateway-m4b-hardening.plan.md`, approved 2026-11-16; the 4b plan's Progress has the results), from a senior review of the dependency and build-vs-buy decisions. It fixes an SSE metering bug that overcharges streams carrying an ignored event over 64 KiB (H1); documents that there is no header-read timeout, body deadline or connection cap yet, and that every listener accepts cleartext HTTP/2 (H2, checked); enables tokio's `sync` feature (H3); bans `openssl`, `native-tls` and `ring` in `deny.toml` (H4); and refuses a remote `DATABASE_URL` without verified TLS unless `[database] allow_insecure_tls = true` (H5, a breaking change for the CHANGELOG); and renames the admin audit's `actor` field to `changed_by` (H7), since "actor" now names the request's actor type. Its before-1.0 items (Garmr's own accept loop, a body deadline, an in-flight cap, fuzzing) go into the 4b plan's Review follow-ups.

**The gateway audit, part one, is done** (2026-11-16, handoff 05; `scripts/audit/run.sh`, results in `docs/audit.md`). It found one gap: an Anthropic stream whose `message_delta` has no usage was under-counted and not flagged, and since a hard cap enforces the counted spend, a strict burst of such streams really spent up to 1.12 times its cap (see the 4b plan's Review follow-ups). **The gap is fixed** (branch `fix/anthropic-delta-usage`, commit `68fbaad`): such a stream is now flagged `usage_uncertain` and settles at the larger of its estimate and its counts. The audit was rerun twice after the fix (2026-11-16, at `622e0d8`) and met every criterion in both runs, the two agreeing; `docs/audit.md` has the new results. Part two (other gateways) comes after milestone 5.

Ten author decisions from the 2026-11-16 market research were made on 2026-11-16 and are recorded in Open Questions, marked decided: the per-run budget, the rate breaker, the FOCUS export timing, the cheaper-model pick, the audit's timing, the 6b team-manager raise, the MCP position, the Hypothesis wording, the success test and the pull-forwards.

The design inputs for 4b and 5 are already in this PRD: Developer experience, Architecture, Deployment modes, Glossary, Open source commitments, and Evidence. The research and persona reviews behind them are summarised in the Evidence section and in commit `ee89560`.

**Milestone 4: complete (2026-11-15). One live check is left**
- **Done instead:** a free live run against OpenRouter (`PROVIDER=openrouter`, 2026-11-15) passed every check against a real hosted OpenAI-format API. See the plan's "Live check against OpenRouter".
- **OpenAI live pass (run by the user, a few tokens):** `OPENAI_API_KEY=... scripts/live-openai-compatible.sh`.
  - It checks `gpt-6-luna`, and a forwarded `gpt-5.4-nano` recorded at $0 and flagged `unpriced`.
  - It hasn't run yet: the account returns `credit_balance_exhausted`, even for a direct call to OpenAI. Check the organisation, the project limits and data sharing (for the free daily tokens).
  - Until it runs, the OpenAI path has been tested only against fakes, though the prices were checked against OpenAI's pages.

**Evidence for milestone 8 (Vertex AI), probed 2026-11-15** (tiny live calls with a service account holding `roles/aiplatform.user` in a test project, the `global` location; Cloud SQL through `cloud-sql-proxy` with IAM login also checked out with no code change, see the 4b plan)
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
- [x] The conduct contact in `CODE_OF_CONDUCT.md` is filled in (houndgarmr@gmail.com, the author's choice, 2026-11-16). (`MAINTAINERS.md` says "Independent", decided 2026-11-15.)
- Open a test PR with an unsigned commit to confirm the DCO job fails.
- Scorecard's SARIF upload needs code scanning, which a private repo gets only with GitHub Advanced Security. `scorecard.yml` skips itself while the repo is private (a job condition on the event's `repository.private`); after the repo goes public, check its first run.
- Enable GitHub Discussions (Settings > General > Features). Then replace the `TODO` comment in `docs/first-contribution.md`'s "How to pick an issue" with the line it holds, which links to Discussions (handoff 06, 2026-11-16).

**Benchmark** (m4b Task 18)
- Rerun `scripts/bench/run.sh` on an idle machine (ideally Postgres outside Docker Desktop) and replace the loaded results in `docs/benchmarks.md`.
- Strict target: decided 2026-11-15, per request, one at a time on a budget (see Success Metrics). Concurrent requests on one budget get a target in milestone 5. Rerun `scripts/bench/run.sh` on an idle machine to replace the loaded numbers.

**Test infrastructure**
- `#[sqlx::test]` names its databases after the test path, so several worktrees running `cargo test` against one Postgres collide: sqlx's cleanup at test-binary start drops other runs' `_sqlx_test` databases (SQLSTATE 55006, or 23505), failing `settle_pg` and others at setup. Give each worktree its own master database (CLAUDE.md, Commands), or run one at a time. CI is unaffected (one run per job).
- [x] `overshoot` failed on every CI run (GitHub's private-repo runners have 2 vCPUs): fixed on `ci/green` (2026-11-16; the 4b plan's Progress, "CI green"). The scenarios run one at a time, the sender retries retryable 503s as SDKs do, and the fleet's checks allow the designed outage path while still requiring every admitted request to settle. Reproduced and checked in a 2-CPU Linux container. Not yet seen green on GitHub itself: check the first run after the push.
- Product follow-ups from that diagnosis are in the 4b plan's Review follow-ups: the outage buffer replays one write at a time (about 140 a second on CI), and one slow acquire plus one failed probe marks the store down. Fixed on `ci/green` after its review: a settlement is no longer dropped when busy writes are followed by a passing probe, and a reservation's commit with no answer is looked up in Postgres (`pg_xact_status`) rather than guessed.

**Found while testing on Cloud SQL (2026-11-15)**
- The request that finds the store down took about 2 s to fail, though `database.reserve_timeout_ms` is 250. Waiting on a connection whose other end has gone seems to take longer than that timeout. Look at it in Wave 2 or milestone 7's hardening: it bounds how long clients wait at the start of an outage.

**Carried over from earlier milestones**
- [x] Done (m4b Task 19): the two loose `settle_pg` tests (`loose_spend_accumulates_and_then_refuses`, `loose_settlements_queued_together_write_their_reserves_and_counts`) started their policy and budget at Postgres's `clock_timestamp()` but admitted at the host's clock. A database clock about 20 to 60 ms ahead makes the policy not yet in force (`Strict`), which reproduces the recorded failure exactly. The tests now start them an hour ago by the host's clock (`already_in_force()`). Measured over 10 minutes: the Docker Desktop VM clock wandered 0.7 to 12 ms behind the host and never ahead, so the lead was inferred, not observed. Other suites write `effective_from: None` then admit at the host clock too (`tests/budget_pg`, `tests/outage_pg`, `tests/overshoot/tenants.rs`, `tests/admin`, `tests/control/snapshot.rs`); check them if they flake.
- [x] Done (m4b Task 19): `LogThrottle` moved out of `auth` (to `logging`).
- Per-key endpoint limiting (milestone 5b).
- [x] Done (m4b Task 19): the CLAUDE.md wording of `Outage::stats` is corrected.

## Open Questions
- **Limits on how much goes to one provider (credits, committed spend): in Garmr, or at the provider?** Opened 2026-11-15, needs more work. Framing so far:
  - Garmr's budgets are client-side: their subject is always an org, team, member or end user. A limit on a vendor is vendor management, with a different owner, and the provider knows its own bill.
  - The provider's own limit is stronger: it also covers use of the key outside Garmr.
  - Doing it in Garmr would add spend counters on the hard cap's admission path.
  - Garmr's likely role is to react and to show: treat a provider's quota or credit refusal as provider health for routing strategies (milestone 12), and report spend by provider (the ledger already records it; milestone 13 reconciles it).
  - The open part: what each provider can actually enforce (Anthropic, OpenAI, Vertex AI, Bedrock, Azure): hard dollar caps or alerts only, how fresh the data is, and the error at the limit. GCP budgets are believed to alert rather than cap, and Vertex quotas to limit rate, not dollars: unverified. If a provider Garmr serves can't cap at all, a Garmr-side provider allowance may be justified, as an input to routing, not as a budget.
  - Decided 2026-11-15: limits on the egress or server side (per provider, location or upstream: spend allowances, quotas, concurrency, traffic shares) belong to routing strategies (milestone 12), never to budgets. Budgets stay client-side.
  - Fair sharing (noted 2026-11-16). A provider's rate limit is one ceiling for the whole organisation, and per-team limits don't protect it (our inference, not the post's; see Evidence). Candidate strategy input: a reserved share of the provider's tokens per minute for each team, plus a shared burst pool. Egress-side, so it belongs to routing strategies.
- **Routing strategies (milestone 12).** Decide when that milestone starts:
  - **The custom-strategy format:** decided 2026-11-15: custom strategies use the router slot via callout (B) or library (A); no WebAssembly.
  - **The strategy contract:** what a strategy may read (request facts, model, identity, budget remaining, provider health and prices) and what it returns (an ordered list of provider and model choices).
  - **Composition:** which built-ins combine, and in what order (filter, rank, choose, fall back).
  - **Loading:** from files in git via config, via the admin API, or both. Versioned and audited like price overrides, with rollback.
  - **Scope:** where a strategy attaches (gateway, org, team, key or route) and which one wins.
  - **Shared health state across instances:** milestone 7 leases.
  - **Testing:** a dry-run endpoint and a replay of recent ledger requests.
  - **Two kinds of strategy:** decided 2026-11-16. *Caller intent* is the core: the caller states intent by the model alias it sends (for example `summarise-cheap`, `code-best`), and strategies choose among providers and models for that alias. *Content-based automatic routing*, where a decision model reads the request and picks a model, is an opt-in custom strategy through milestone 5's router phase (callout or library): never built into the core, off unless an operator turns it on, and only ever choosing within the alias's allowed set (never for a pinned alias). Garmr ships no built-in prompt classifier. It is a placeholder for now, for the maintainers or the community to build. Candidates to evaluate: TypeSafe AI's Jev (a "System One" decision model), other hosted and open-weight decision models, and open-source routers; research done 2026-11-16 (`.claude/research/routing-decision-models.md`) proposes what the strategy receives, how it falls back, and the privacy opt-in for sending prompt text to a decision service; its proposed wording is not applied yet. An intent alias may span several models (`summarise-cheap` across providers and models), while ADR 0006 (Proposed) defines an alias as another name for one canonical model: amend ADR 0006 for multi-model aliases when it is accepted (agreed 2026-11-16).
- [ ] **The gateway's own model calls** (proposed 2026-11-16, needs author decision). A strategy or module that calls a model for Garmr's own purposes (a router or decision model, a verifier, a summariser, an embedding for a cache) spends money no client asked for. Proposed: every such call is metered, priced and charged to the request that caused it, written as its own line in the ledger with a reason, and counted against the same budgets. Otherwise recorded cost stops matching the invoice when milestone 12 ships. Applies to milestone 5's module slots and milestone 12's strategies.
- [ ] **Budgets and cascades** (proposed 2026-11-16, needs author decision). A cascade strategy (cheap model first, escalate if a verifier rejects the answer) turns one request into two or three provider calls. Under the hard cap, either (a) the hold covers the worst path (cheap call, verifier, dear call), or (b) each escalation goes back through admission and can be refused, returning the cheap answer or an error. Decide before milestone 12, because (a) refuses more near a cap and (b) changes what a client may receive.
- [ ] **A per-request input cap** (proposed 2026-11-16, needs author decision). A policy limit on one request's estimated input tokens, separate from period budgets, refused before admission with its own reason code. Stops one oversized prompt from using a day's budget, and bounds the estimate's error on dense input. Small; could join milestone 5b's rate limits.
- [x] **One company per deployment, or many?** Decided: one company per deployment, with an organisation level in the data model.
- [x] **License**: Decided: Apache-2.0, permanently (see Open source commitments).
- [x] **Request format**: Decided: both Anthropic native and OpenAI-compatible.
- [x] Where does **spend** live? Decided: an append-only ledger in Postgres with in-memory counters; leases across instances in milestone 7 (ADR 0002).
- [x] Where are budgets defined? Decided: an admin API backed by Postgres (ADR 0003).
- [x] What happens if the pricing API is unavailable? Decided: nothing. Costs are computed locally from the catalog; a fetched catalog keeps its last good copy (ADR 0001).
- [x] Should an outage or an exhausted budget block developers? Decided: both are selectable policies (ADR 0004).
- [x] Which model does "switch to a cheaper model" pick, and who configures it? Decided 2026-11-16: the admin names a cheaper alias per alias, in the strategy definition (milestone 12's budget-aware strategy). Garmr never picks one itself, and the cheaper choice never costs more than the original.
- [x] Do developers belong to exactly one team, or can they be in several? Decided: a developer can be in several teams, with one key per team. The team charged is the key's team (ADR 0003).
- [x] When does the admin UI land? Decided: milestone 14 (was 2c), after 2b. It manages everything the admin API does, including ADR 0004's policies. Superseded 2026-11-17: not planned in this project.
- [ ] Should budgets also apply at organisation level and per project or app, or only per developer and per team?
  - **Attribution tags** (proposed 2026-11-16). A key carries admin-set tags: app, cost_centre, environment, and free ones. They are trusted because the admin sets them. Client-sent labels are recorded as asserted and used as labels only, never for budgets or chargeback (see Trust levels). Every tag is a reporting dimension from the start, so finance, platform and product can each cut spend their own way; budgets by tag come later. Practitioner reports say a single attribution unit chosen up front breaks later analysis.
  - **Cost centre** (decided 2026-11-16): each request records the key's admin-set `cost_centre` tag and the member's IdP-group cost centre (milestone 6a) as separate fields. Chargeback uses the key tag when it is set, else the IdP group, and records which it used. An app's key (`app_for_person`) belongs to the app's cost centre, not the end user's; a person's own key falls back to their group. Both are set by an admin or the IdP, so both are trusted.
- [x] Should the **Vertex AI provider** move ahead of the other providers (milestone 7)? Agents on Google Cloud's agent platform usually reach Claude through Vertex AI, which Garmr can't meter until then. Decided: milestone 8.
- [ ] Should agents get a **first-class non-human identity** (a service principal with its own key rotation and audit name), instead of being registered as developers?
  - **Agents as first-class identities.** The interview (11:20–12:07) treats "the user, the agent, or the agent for the user" as a core unsolved distinction. The actor type (see Identity) needs agents to be distinguishable from people, which argues for yes.
- [x] Should spend be **attributable below the key**, per end user or per agent run? A client-sent label could be used for reporting, but never for enforcement (a client-sent label can be forged; see Trust levels). Decided: milestone 6.
- [x] Where does **rate limiting** land? Decided: per key in 5b, per end user in 6. Runaway agent loops and leaked keys make it more urgent than for people.
- [ ] Which endpoints besides `POST /v1/messages` should pass through (token counting, model list, batches, files)? Decided by what Claude Code and the agent SDKs actually call.
  - OpenAI Responses API. Codex speaks only this, and with its built-in OpenAI provider tries WebSocket first (#19821). Proposed: POST /v1/responses over HTTP and SSE as a third wire format; answer the WebSocket upgrade with 426 and test whether Codex then falls back at once: #19821 reports about five retries (roughly 75 s) before the HTTP fallback after a failed upgrade, and a 426 is untested. Until then Codex traffic cannot pass through Garmr; say so in docs/limitations.md.
- **Extension design (milestone 5):** the exact message schema per slot, versioning and deprecation of `garmr-callout/v1`, and which slots allow mutation (only guardrail redaction, re-validated).
  - the hold TTL default;
  - outbox delivery and backpressure;
  - which context sections are exposed to callouts;
  - capability names.
- **Evidence on Envoy `ext_proc`: verified 2026-11-15.** Checked against Envoy docs and issues. Confirmed: a round trip per phase; buffered bodies hit size limits (Envoy AI Gateway issue #1662); streaming is lock-step per chunk, with a 200 ms default per-message timeout; failures mid-response can't be undone; complex modes; a single fail-open switch. Partly true: mutation (defaults allow most headers) and scaling (one stream per request). Correction: bodies are off by default, but every header, including `Authorization`, is sent by default. Envoy AI Gateway is now Agent Router (Agentic AI Foundation). Lessons applied in the Architecture section. Sources: https://www.envoyproxy.io/docs/envoy/latest/api-v3/extensions/filters/http/ext_proc/v3/ext_proc.proto, https://github.com/envoyproxy/ai-gateway/issues/1662, https://www.envoyproxy.io/docs/envoy/latest/version_history/v1.34/v1.34.0
- [ ] **Enforcement strategy per alias.** Small, cheap, high-volume models are now used where an LLM call was once too costly (interview, 29:04–29:22). A hard-cap target of under 50 ms p99 (Success Metrics, raised from 20 ms on 2026-11-17) is large against such calls. Should an org be able to run soft cap on named aliases while the rest stay on hard cap? ADR 0004 lets a team only tighten, so this would be an org-level setting that a team could still tighten to hard cap, and it needs an ADR 0004 amendment. Measured overhead is in `docs/benchmarks.md`.
- [ ] **Rate limits in tokens.** Are 5b's per-key rate limits in requests, tokens per minute, or both? Agents that run all day make tokens per minute the more useful unit.
- [x] **A budget per agent run.** Decided 2026-11-16: not in 6a. After 6a, once a run id can be trusted (verified, or set by a trusted key).
- [x] **A spend-rate breaker that can block.** Decided 2026-11-16: yes, opt-in and off by default, in milestone 9 with the alerts: `on_rate_exceeded = "block"` per key or agent refuses with `retry-after` once the rate is exceeded.
- [x] **The FOCUS export ahead of reconciliation.** Decided 2026-11-16: it stays in milestone 13 and is not pulled ahead of the reconciliation job.
- [ ] **Where OpenAI Responses sits in the provider order.** Partly decided 2026-11-16 (see Pull-forwards): not in the committed range (4b to 8) for now; the first candidate for a pull-forward, reconsidered when milestone 5 completes. Proposed: in the Later column of the wire-format row, as a third wire format (see the endpoints question above).
- [x] **A reproducible gateway audit.** Decided 2026-11-16 (timing): Garmr-only numbers (cost accuracy on a cache-heavy workload and overshoot against the cap, against a mock provider) ship with 4b's benchmark harness; side-by-side runs against other gateways come after milestone 5. The audit is a script that runs the same cache-heavy and concurrent workloads through Garmr and other open-source gateways against a mock provider, and reports recorded cost against true cost and overshoot against the cap. It fits Honest claims (a harness anyone can rerun; no numbers others can't reproduce) and is the main marketing asset.
- [x] **A team manager raising a member's cap.** Decided 2026-11-16: yes, in 6b's team-manager role: a team manager can raise a member's cap within the team's own budget, with an audit entry. Milestone 6's 6b text now says so. Superseded 2026-11-17: not planned in this project.
- [x] **MCP position.** Decided 2026-11-16: milestone 17 stays where it is. Garmr positions itself as the spend-control gateway that sits beside an MCP gateway; revisit when identity (milestone 6) lands. The "mandatory" claim is Gartner's as reported by Kong, a vendor that sells an MCP gateway.
- [x] **Hypothesis and headline.** Decided 2026-11-16: the proposed rewording is adopted (see Hypothesis). It is a hypothesis, not a claim; Honest claims still governs what the docs say.
- [x] **Success test.** Decided 2026-11-16: "3 design partners" stays, and each answers first "why not Bifrost, agentgateway or the Claude apps gateway?" (see Hypothesis and Success Metrics).
- [x] **Pull-forwards.** Decided 2026-11-16: none enters the committed range (4b to 8) now. The Responses API is the first candidate, reconsidered when milestone 5 completes.
- [x] **The audit's timing** (see the reproducible gateway audit question). Decided 2026-11-16, as recorded there.

## Risks
| Risk | Likelihood | Impact | Mitigation |
|---|---|---|---|
| Free dollar budgets are now common (Bifrost, LiteLLM, agentgateway per key), so "has dollar budgets" no longer differentiates | Happened | High | Compete on caps with a stated, tested overshoot bound, exactly-once settlement, cost that matches the invoice, and pooled team budgets; publish a test anyone can rerun (see Open Questions: a reproducible gateway audit) |
| LiteLLM's Rust request path covers the common configuration (target 2026-12-01 for /v1/messages) and narrows the performance argument; a full port would remove it | High (our judgement) | Medium | Lean on security posture and correctness, which a port does not change; keep the benchmark harness honest |
| First-party controls absorb the coding-tool segment (Claude apps gateway; Copilot and Cursor enterprise budgets; OpenAI's, which is unverified) | High | High | Aim at multi-vendor and agent traffic, caps with a stated, tested overshoot bound, and cost that matches the invoice. The Claude apps gateway has no pooled cap but does take contracted rates; Copilot has pooled cost-centre budgets for its own tool only |
| Gartner, as reported by Kong (a vendor that sells an MCP gateway), lists MCP gateway support as mandatory, so an LLM-only gateway may be filtered out of shortlists | Medium | High | Decided 2026-11-16: Garmr is the spend-control gateway that sits beside an MCP gateway; MCP stays at milestone 17 (see Open Questions: MCP position); revisit when identity (milestone 6) lands |
| Standalone gateway projects are being acquired or shut (Portkey and Helicone per a competitor's blog, TensorZero per byteiota), so buyers ask what happens to Garmr | Medium | Medium | The open-source commitments, a second maintainer organisation, and release engineering that lets others ship it |
| Provider prices change or the pricing source breaks | High | Medium | Store prices with versions; use last-known prices as a fallback; allow manual overrides |
| Overshoot under the soft cap upsets FinOps users | Medium | Medium | Hard cap is the default; publish the soft cap's overshoot; teams can only tighten |
| One org's hard-cap admissions take turns on its counters (about 320/s at a 1 ms round trip), however many instances run | Medium | High | Per-org ceiling fixed in 5a (one-statement reservation, or leases); multi-instance leases in milestone 7; soft cap for very large orgs |
| Clients go around the gateway (personal subscriptions, a tool's Vertex AI or Bedrock mode, direct API keys) | High | High | Document managed settings that pin Garmr; recommend that the provider's API keys are held only by Garmr, plus egress rules |
| Agent fleets exceed one org's admission throughput | Medium | High | Measure in 2a Task 13; batch settlements, shard the org counter or use the soft cap; leases in milestone 7 |
| Learning Rust slows delivery | High | Medium | Keep the MVP narrow; Anthropic only |
| Solo-maintainer bandwidth | High | Medium | Narrow scope; recruit contributors after the OSS release |
| Single maintainer: a stall or departure leaves users without fixes or releases | High | High | Release engineering in 4b (semver, changelog, signed images, SBOM, `SECURITY.md`, CI) and documentation, so others can run and ship Garmr |
| Inference prices fall faster than expected, so dollar caps matter less to buyers (the interviewee expects a steep fall, 32:17 and 54:25) | Medium | Medium | Token budgets and rate limits hold whatever the price; attribution, audit and model governance still sell; the same interview expects volume to rise and large organisations to care more as spend grows |

---
*Status: DRAFT. Milestones 1 to 4 are complete (milestone 4 on 2026-11-15, after the Anthropic smoke test; the OpenAI live pass waits for account credit, see "To check later"). The roadmap was re-prioritised on 2026-11-15 after persona reviews, and milestone 4b (first run and developer experience) is complete (2026-11-16, merged in #29; `.claude/plans/ai-gateway-m4b-first-run.plan.md`). Next: the v0.1.0 launch (`.claude/plans/launch-v0.1.0.plan.md`), then milestone 5a. Design decisions are in `docs/adr/`; milestone 4 is planned in `.claude/plans/ai-gateway-m4-openai-compatible.plan.md`.*
