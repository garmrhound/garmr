# ADR 0006: One model from several providers is named once, and clients reach a provider only through aliases the operator declares

- **Status:** Proposed. Accepted, or replaced, when milestone 8 adds a second provider for the same model (Claude on Vertex AI).
- **Date:** 2026-11-15
- **Milestone:** 4b (the names, reserved in the vocabulary freeze), 8 (the config and routing), 12 (routing strategies)

## Context

Today a model belongs to one provider per wire format: the config refuses a model listed by two providers, and every `POST /v1/messages` request goes to `anthropic`. Milestone 8 breaks that. The same Claude model will be served by Anthropic and by Vertex AI (a live probe on 2026-11-15 got `claude-opus-5-5` through Vertex's `rawPredict`, with Anthropic's own usage format; see the PRD's "To check later"), later by Bedrock, and each provider may price it differently.

Pricing is already per provider:
- each provider has its own catalog (`Catalogs`, one `PriceBook` per provider);
- org overrides are unique per `(org, provider, model, effective_from)`;
- settlement prices with the book captured at admission, so a request is billed by the provider that served it;
- the ledger and the metrics record the provider.

Budgets are dollars per org, team and member, whichever provider served. That is on purpose: a budget belongs to the client side.

What is missing is naming and routing. The same model has a different ID at each provider (`claude-haiku-5-5` at Anthropic; possibly `claude-haiku-5-5@<date>` on Vertex; `anthropic.claude-haiku-5-5-v1:0` on Bedrock). Clients need one name, and someone has to decide which provider serves it.

Model names can't carry the provider safely. Garmr already accepts `/`, `:` and `@` in model names, because real names use them (`google/gemini-2.5-flash`, `openai/gpt-oss-120b-maas`, `llama3.1:latest`, Vertex's `@version`). Garmr also has a provider called `openai`. So a rule that parses `provider/model` out of a name would guess. For `openai/gpt-oss-120b-maas`, it would have to choose between the model `gpt-oss-120b-maas` at `openai` and the whole name at Vertex. A wrong guess routes the request to another provider at another price.

## Decision

**A model has one canonical name.** It is the name clients send by default, a *model alias* in the PRD's glossary. Each provider's config maps it to that provider's own upstream ID. The ledger records the canonical name next to the name the client sent, so usage groups by model across providers. That is a new ledger column, added by an append-only migration in milestone 8.

**Every name a client can send is a string the operator configured.** Garmr never parses a provider out of a model name.
- The canonical name routes to the provider the operator chose for it.
- To let clients choose a provider, the operator declares a *pinned alias*: another exact name that goes to one provider only.

```
claude-haiku-5-5        → anthropic       (canonical: the operator's choice)
vertex/claude-haiku-5-5 → vertex-global   (pinned: declared on purpose)
```

A name that matches no alias is routed as today: a dated snapshot of a listed model, a name Ollama resolves to one, or the provider with `unlisted_models = "forward"` can still take it; anything else is a 404.

**A pinned alias never falls back to another provider.** If its provider is down, the request fails with a retryable 503 and a reason code. It is never sent quietly to a provider and price nobody chose.

**A provider location is a provider.** Vertex's `global` and regional endpoints can differ in price and quota (on 2026-11-15, `us-east5` had no quota and answered 429). Each is configured as its own provider slug, such as `vertex-global` and `vertex-us-east5`. The design gains no new concept.

**Each provider is priced by its own catalog.** Vertex prices come from Vertex's pricing page, never copied from Anthropic's. A pricing mode within a provider, such as on-demand or provisioned throughput (`traffic_type` in Vertex responses), is a price dimension.

**Routing is a strategy, and this is its first one.** From milestone 12, routing is built entirely on strategies (see the PRD). Choosing a provider for a canonical name is the built-in *static* strategy, and a pinned alias is a constraint no strategy may override. Later strategies (weighted, health-aware, cost-aware, fallback) choose among the providers a canonical name allows, never across a pin.

**Holds when several providers are possible.** When a strategy may send one request to more than one provider (fallback before the first byte), admission holds the estimate at the dearest price among the candidates. Settlement charges the provider that answered and releases the rest. One hold per request, however many attempts, keeps the hard cap and exactly-once settlement.

**Budgets stay client-side.** Org, team and member budgets count dollars and tokens whichever provider served. Limits on how much goes to one vendor (credits, committed spend) are a separate, open question: see the PRD's Open Questions.

## Consequences

- No parsing means no ambiguity. Routing is as explicit as the operator's config, and `/v1/models` lists exactly the aliases a caller may use.
- Operators write a few more lines of config to offer pinning. That trade keeps cost and data-residency choices with the operator.
- Who may use which alias is a matter for milestone 6's model allowlists, per org and team. Nothing new is needed for it.
- Milestone 8 changes `/v1/messages` from "always `anthropic`" to routing by model, as `/v1/chat/completions` already does.
- Milestone 4b reserves the names in the vocabulary freeze (Task 9): *model alias*, *canonical model*, *pinned alias* and *provider location*. Milestone 8 then adds them without renaming anything after the first public release.

## Alternatives considered

- **Parsing a provider prefix out of the model name (`vertex/claude-haiku-5-5`).** It works with every SDK, but it is ambiguous with names Garmr already accepts, and Garmr has a provider called `openai`. A wrong guess changes the price. Turned down.
- **A provider header (`x-garmr-provider`).** It is unambiguous, but many tools can't set custom headers, and it bypasses the operator unless a policy is added as well. Turned down. Pinned aliases give the same choice through the one field every client can set.
- **Only the operator's default, no pinning.** It is simplest, but it leaves no way to use credits, provisioned throughput or a required region from one team. Turned down. Pinning costs nothing unless an operator declares it.
- **Refusing a model listed by two providers, as today.** It can't serve the same model from Anthropic and Vertex at all. Turned down.
