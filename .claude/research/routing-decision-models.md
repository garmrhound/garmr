# Small decision models for routing (research, 2026-11-16)

*Research note, 2026-11-16: small decision models for content-based routing (milestone 12's opt-in custom strategy, a placeholder; see the PRD's routing questions). Kept for when milestone 12 starts; the PRD wording it proposes is not applied. Line references such as `PRD:401` point at the PRD as it was on 2026-11-16 and drift. The field is two months old: re-survey before acting on it.*


## 1. Summary

- "JEV" is **Jev from TypeSafe AI** (typesafe.ai), its first "System One" decision model.
- "Google's Decision API" is the **Gemini Decisions API** (`gemini-decision-1`, launched 11 Nov 2026). It isn't on Vertex AI yet, so it needs an AI Studio key.
- Both are "decision models": typed answers with probabilities, input billed only, no LLM call. OpenAI, Microsoft and open-weight models (Cloudflare Clef, Laya) do the same, mostly in TypeSafe's `/v1/systemone` shape.
- The evidence is weak: nearly every latency and accuracy figure is vendor-reported, and no independent routing benchmark of a decision model exists.
- Keep content routing an opt-in router-slot callout with Garmr's own contract, falling back to the alias's default on any failure. Reserve names now; build at milestone 12.

## 2. TypeSafe's Jev and Google

**JEV (confidence: high).** TypeSafe's docs call Jev "TypeSafe's flagship model and the first System One model".

Public:
- `POST https://api.typesafe.ai/v1/systemone`, Bearer key, body `{model, state, questions}`. Types: `choice` (up to 255 options), `score` (2–10 levels), `noul` (yes/no), `box` (images). The response gives the resolved `model`, probabilities, confidence and `usage`.
- Pin `jev-1.14.0`; `jev-latest` moves. 64k tokens per request, 32k per question.
- $0.042 per 1M input tokens, output free; TypeSafe "can't prove it isn't subsidized".
- Hosted in the US only; no training on input; zero data retention for enterprise only.
- Documented weaknesses: first-option bias, accuracy falling as unrelated state grows, and "State is data, and Jev does not treat it as hostile by default."

Not public: size, architecture, rate-limit figures, calibration metrics, any independent accuracy or routing result. Vendor latency is 70–500 ms; LiteLLM measured p50 127 ms, p95 231 ms (jev-1.13.0, 80 cases).

**Google (confidence: high).** `POST https://generativelanguage.googleapis.com/v1beta/decisions`, `x-goog-api-key`: Jev's primitives with `input` for `state`, a 262,144-token context, text and media. $0.10 per 1M input tokens. Free-tier input is "used to improve our products"; paid is not. Vendor latency 150–250 ms. Google names model routing as a use. Weaker readings: Vertex AI Model Optimizer (status unknown; its doc URL redirects elsewhere) and Cloud API Gateway model routing (by model name only).

**A Jev test (not run).** A manual `python3 -I` script, synthetic prompts only: `GET /v1/models`, then `POST /v1/systemone` pinned to `jev-1.14.0` with one `choice` whose criteria describe the candidates. Record choice, confidence, tokens, returned `model`, p50/p95 from the Garmr host, agreement with 20–50 hand labels, and option-order sensitivity. Trigger 401, 400 `max_tokens_exceeded`, 422 and 429/529. 1,000 calls of 500 tokens cost about $0.021.

## 3. Comparison

| Name | Kind | Decides | Inputs | Size / latency | Self-host | Licence / cost | Prompt leaves? | API shape | Evidence |
|---|---|---|---|---|---|---|---|---|---|
| Jev (TypeSafe) | Hosted | Typed questions | Text, images; 64k | ?; 70–500 ms | No | $0.042/1M input | Yes (US) | Decision | Vendor |
| Gemini Decision 1 | Hosted | Typed questions | Text, media; 262k | ?; 150–250 ms | No | $0.10/1M input | Yes | Decision | Vendor; 5 days old |
| OpenAI Decisions (`gpt-6-luna`) | Hosted | Typed questions | Text | ? | No | $0.10/1M input | Yes | Decision | Vendor guide |
| Microsoft-Decision-1 | Hosted, preview | Typed questions | Text | 9B base | No | $0.042/1M input | Stays in an Azure data zone | Decision | Launch post |
| Cloudflare Clef / Clef-flash | Open weights | Typed questions | Text, images; 64K | 27B / 9B; median 209 / 39 ms | Yes | Apache-2.0 | No | System One | Vendor |
| Laya | Open weights | Typed questions | Text; 512–8,192 tokens | 421M; 33–40 ms (T4) | Yes | Apache-2.0 | No | System One | Author; needs fine-tuning |
| vLLM Semantic Router | Open-source router | Model, reasoning | Text, signals | CPU p50 15.5 ms | Sidecar | Apache-2.0; a Gemma-terms tokenizer | No | Decision or proxy | RouterArena 10th |
| `switchyard-libsy` (NVIDIA) | Rust library, Beta | Model tier | Messages, tool results | No figures | In-process | Apache-2.0 | Only to a hosted judge | Host makes calls | Vendor |
| Arch-Router-1.5B | Restricted weights | Route policy | Routes, conversation | 1.5B; 51 ms (L40S) | Yes | Use in a business needs a DigitalOcean licence | No | Route name | Paper |

"?" means undisclosed. Latencies are vendor- or author-reported, except vLLM-SR's published record. Routers that call the model themselves (OpenRouter Auto, Azure, Bedrock) take the provider choice away from Garmr, so they don't fit.

## 4. The placeholder in Garmr

**The contract.** It runs only on an alias declared as a choice (such as `auto`), so the caller opts in by alias (PRD:401). It never runs on a pinned alias (ADR 0006:38) or a one-candidate alias. I recommend it also never runs on a canonical model's own name (ADR 0006:25). It gets the eligible candidates (description, the rates admission would hold, limits, tags; PRD:198), the default and the request facts without text. It returns one candidate with a reason and confidence, or "no opinion". An answer outside the set counts as no opinion (PRD:125). Built-in strategies then pick the provider (ADR 0006:44). An adapter outside the core speaks System One, Gemini or OpenAI.

**Admission and budgets.** Route runs before admit (PRD:84; docs/request-flow.md:331, :334), so admission prices the choice. When fallback is possible, it holds at the dearest candidate (ADR 0006:46). Unpriced candidates are refused at load unless `unlisted_models` allows them (PRD:192). Budgets are checked after route (PRD:112), so skip the call when the in-memory counters show a budget used up, and cap calls per instance. The decider's cost is a new ledger `kind` beside `reserve` and `settle` (migrations/0002_ledger.sql:107). Garmr prices it from the tokens the callout reports, never from a dollar figure the callout sends (CLAUDE.md:74).

**Failure and latency.** Garmr's targets are 5 ms and 20 ms p99 (PRD:47); hosted deciders claim 70–500 ms. ADR 0005:82 counts callout latency against the targets. Amend it so a router decision is its own metric, bounded by a required `timeout_ms` (ADR 0005:51). Any failure means the alias's default: `on_failure = "skip"` only (ADR 0005:52), flagged `callout_skipped`, with a per-instance circuit breaker and no retries.

**Privacy.** Logs and records never hold prompts (CLAUDE.md:81), and Garmr sends nothing to third parties (PRD:277). Text leaves only with `read_prompt` (ADR 0005:59) plus an audited opt-in per org, team or route. What leaves is the last user message, cut to a byte cap and extracted at each format's edge (CLAUDE.md:75). The facts parsers stay text-free (CLAUDE.md:50). `garmr check` and the banner say per alias whether text leaves. A prompt can steer Jev, but only within the candidate set.

**Auditability.** The 5a decision record (PRD:308) keeps the outcome (`chosen`, `no_opinion`, `timeout`, `error`, `invalid_answer`, `circuit_open`, `skipped_budget`, `skipped_cap`). It also keeps the choice, confidence, latency, bytes sent and the model label the decider returned, but never text. The offline `garmr check` (docs/operations.md:141) shows each branch's price and the worst-case hold. Ledger replay (PRD:400) can replay a recorded choice but can't decide again.

**Ephemeral mode.** It works, because a callout needs no database. Definitions sit in config, and assignments and opt-ins in the seed (PRD:315). The breaker and caps live in memory. The decision line goes to logs, metrics and the in-memory counters (PRD:220–224). Tests: a wiremock decider without Postgres, and a fake `/v1/systemone` in `scripts/stub-upstream.py`.

**In-process versus callout.** Callout first. Capabilities bind callouts, not linked code (PRD:120), and library extensions are unstable until 1.0 (PRD:131). In-process inference adds a C++ runtime (`ort`, `llama-cpp-2`). `switchyard-libsy` is the only Rust routing core found (MSRV 1.96.1, under Garmr's 1.98), but it is pre-1.0 and reads tool-result text. A library strategy can come later behind an off-by-default Cargo feature (PRD:139).

## 5. Proposed PRD wording (for the author's review)

Replace PRD:401 from "Candidates to evaluate:" onward:

- **Content-based strategy: a placeholder** (decided 2026-11-16), for the maintainers or the community. ADR 0007 (to be written) holds the contract.
- It runs only on an alias declared as a choice, such as `auto`. The loader refuses it on a pinned alias, a canonical model's own name or a one-candidate alias.
- It gets the eligible candidates with their rates, the default and the request facts without text. It gets prompt text (the last user message, cut to a byte cap) only with `read_prompt` and an audited opt-in per org, team or route. It returns one candidate from the set, or "no opinion".
- Route runs before admit, so admission prices the choice. The decider's cost is its own ledger line, priced from reported tokens.
- A timeout is required. Any failure means the alias's default, flagged `callout_skipped`. Decision latency is reported apart from the overhead targets.
- Candidates (checked 2026-11-16): TypeSafe AI's Jev, Google's Gemini Decisions API and OpenAI's Decisions API. Self-hosted: Cloudflare Clef, Laya and vLLM Semantic Router.

Append to milestone 5 (PRD:308): "5a: decision records hold a router callout's outcome, reason, confidence and latency, never request text. 5c: the router slot takes one callout before admit, `on_failure = "skip"` only; `[[extensions]]` gains `name` and `data_classification`."

Append to milestone 12 (PRD:315): "Its contract, failure rule, privacy opt-in and ledger line are reserved."

## 6. What to do now vs at milestone 12

Now:
- In 4b's vocabulary freeze, reserve the ledger kind `decision`, the outcome names, and `name` and `data_classification` on `[[extensions]]` (ADR 0005 has neither).
- Add two Open Questions. Does decision cost count against member budgets (I recommend yes) or as operator overhead? What is the projection's byte cap?

At milestone 12:
- Write ADR 0007, and amend ADR 0006 for multi-model aliases (agreed, PRD:401).
- Run the Jev test with the maintainer's key. Also run Gemini on the paid tier (about $0.02 for 100 calls of 2k tokens) and a free local baseline (Ollama 0.35+ or llama.cpp with Clef-flash or Laya).
- Re-survey first, because the field is two months old.

## 7. Sources

1. https://docs.typesafe.ai/concepts/system-one.md
2. https://docs.typesafe.ai/api
3. https://docs.typesafe.ai/models.md
4. https://docs.typesafe.ai/model-jaggedness.md
5. https://typesafe.ai/blog/introducing-system-one-models-and-jev
6. https://typesafe.ai/legal/privacy-policy
7. https://typesafe.ai/enterprise
9. https://docs.litellm.ai/docs/auto_router/benchmarks.md
10. https://blog.google/innovation-and-ai/technology/developers-tools/gemini-decisions-api/
11. https://aistudio.google.com/docs/decisions-api
12. https://aistudio.google.com/docs/pricing
13. https://docs.cloud.google.com/api-gateway/docs/model-routing-overview
14. https://developers.openai.com/api/docs/guides/decisions
15. https://techcommunity.microsoft.com/blog/azure-ai-foundry-blog/introducing-microsoft-decision-1-in-microsoft-foundry-for-decision-and-classific/4562742
16. https://developers.cloudflare.com/changelog/post/2026-10-01-clef-workers-ai/
17. https://huggingface.co/convaiinnovations/laya
18. https://github.com/ggml-org/llama.cpp/pull/29818
19. https://github.com/vllm-project/semantic-router/blob/main/src/model-runtime/docs/records/router-latency-cpu.md
20. https://huggingface.co/vllm-sr/Vela-2.0-0.3B
21. https://github.com/NVIDIA-NeMo/Switchyard
22. https://huggingface.co/katanemo/Arch-Router-1.5B/blob/main/LICENSE
23. https://github.com/RouteWorks/RouterArena