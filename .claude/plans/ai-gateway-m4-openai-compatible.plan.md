# Plan: Milestone 4: A second provider (OpenAI-compatible upstreams)

**Source PRD**: `.claude/prds/ai-gateway.prd.md`
**Selected Milestone**: 4. Second provider: OpenAI-compatible upstreams
**Complexity**: Large. This milestone introduces the provider layer, a second client endpoint, a second usage parser and a second price model, and touches the proxy, pricing, the snapshot, the ledger and metrics.
**Status**: COMPLETE (2026-11-15). Tasks 1–12 and 8b done; the Anthropic smoke test passed. The OpenAI live pass hasn't run yet: the account has no credit (see the PRD's "To check later").

## Summary

Garmr only talks to Anthropic. Milestone 4 adds providers that speak OpenAI's Chat Completions API, with the same budgets, headers, metrics and ledger as today:

- **The provider layer.** Providers become configuration (`[[providers]]`: slug, wire format, URL, auth, quirks, prices) in a registry. There is a closed `WireFormat` enum (Anthropic Messages, OpenAI Chat) rather than a trait.
- **A pass-through `POST /v1/chat/completions`.** OpenAI format comes in and goes out to an OpenAI-compatible upstream, routed by model name, with no translation. Errors come back in OpenAI's shape.
- **Exact metering of OpenAI responses**, streamed or not. Streamed usage is forced on. A stream with no usage is flagged uncertain and charged its estimate.
- **Prices per provider.** OpenAI gets a hand-maintained catalog, with service tiers and long-context rates as price dimensions. Self-hosted providers (vLLM, Ollama) take their rates from config, and an explicit $0 is allowed.
- **Launch set: OpenAI, vLLM and Ollama.** DeepSeek is next. Groq, Fireworks, Mistral, xAI, Together and Azure follow one at a time, each with its quirks handled and a live test (see "After milestone 4").

## Decisions (confirmed by the maintainer, 2026-11-06)

1. **`/v1/chat/completions` ships in milestone 4** as a same-format pass-through. Milestone 5 becomes cross-format translation only: OpenAI-format clients to Anthropic, and Anthropic-format clients to OpenAI-compatible providers.
2. **Streamed usage is forced on.** For a streamed request, Garmr sets `stream_options.include_usage: true`, overriding a client's `false`. The extra usage chunk (empty `choices`) passes through: the OpenAI SDKs handle it, and stripping it would mean rewriting the stream. A stream that ends without usage is `usage_uncertain` and charged its estimate. Each provider's config says whether to inject (`stream_usage = "inject" | "always_sent"`); Mistral, later, may need a third mode.
3. **Launch set: OpenAI, vLLM, Ollama.** DeepSeek is the next candidate.
4. **Bounded estimates.**
   - Output cap: `max_completion_tokens`, else `max_tokens`, else the model's maximum output.
   - Output is multiplied by `n`.
   - **Ollama ignores `max_completion_tokens`**, verified live: 53 tokens for a cap of 3. Ollama also generates without limit by default. So for providers with the `ollama` quirk, Garmr sends `max_tokens` (the client's cap, else the model's configured maximum) and removes `max_completion_tokens`.
5. **Self-hosted prices come from config.** Explicit $0 is allowed there, and token budgets still apply. **Changed from the earlier discussion:** because self-hosted rates are config, not price overrides, no migration is needed. Overrides keep their above-zero rule, and hosted catalogs still refuse $0.
6. **The tier and context length in the response are price dimensions.** OpenAI's reported `service_tier` (default, flex, priority/fast) and its long-context rates (over 272K input) are in the catalog. An unrecognised tier is unknown: the request is priced at the dearest rate the model has, flagged, and never counted as $0. The reservation always uses the dearest rates.

7. **Models no provider lists may be forwarded** (decided by the maintainer, 2026-11-15: "make this configurable with one configuration allowing for this behaviour"; "meter the real usage from response and save it analytics"; default "refuse"). `unlisted_models = "forward"` on one OpenAI Chat provider sends them there; the org's `on_unknown_model = "block"` still refuses what can't be priced. Such a request is held on token budgets only and recorded at $0, flagged `unpriced`, until PRD milestone 13 back-prices it. Task 8b. **Changed in Task 12 (security MEDIUM 2):** on a hosted provider it is now also held in dollars, at the catalog's dearest reachable rates, so a strict dollar budget gates it at admission; it still settles at $0 flagged `unpriced` (releasing the hold) unless the response prices it.

**Live check, 2026-11-06, Ollama 0.40.15 (`llama3.1`):**
- Usage appears in non-streamed responses, with `cached_tokens` inside `prompt_tokens`.
- A stream without `stream_options` has **no** usage.
- With it, a separate final chunk (`choices: []`, usage) arrives before `[DONE]`, after the `finish_reason` chunk.
- `max_completion_tokens` is ignored.
- `n=2` is silently ignored (one choice). Multiplying by `n` overestimates, which is safe.

## Design

### Modules

- **`src/provider/mod.rs`** (today's `provider.rs` grows):
  - `WireFormat { AnthropicMessages, OpenAiChat }`.
  - `Provider { slug, format, base_url, auth: UpstreamAuth, quirks: Quirks, prices: Arc<ProviderPrices>, client }`.
  - `UpstreamAuth { XApiKey(Secret), Bearer(Secret), None }`.
  - `Quirks { stream_usage, max_tokens_field }`.
  - `Providers`, the registry: `get(slug)` and `route(format, model)`.
- **`src/provider/anthropic/`**: today's Messages edge moves here (facts, SSE and JSON usage, header allowlists, request URL, request-id header), with no behaviour change.
- **`src/provider/openai/`**:
  - `facts.rs`: one streaming pass, as the Anthropic one. It reads model, `max_completion_tokens`/`max_tokens`, `n`, `stream`, `stream_options`, tool types, and content parts that pull input from outside the body (`image_url`, `input_audio`, `file`). Repeated fields are a 400.
  - `rewrite.rs`: the only change Garmr makes to a body (decisions 2 and 4).
  - `usage.rs`: JSON usage.
  - `sse.rs`: `chat.completion.chunk` events, the last non-null top-level `usage`, `[DONE]`, and error data events.
  - The header allowlists and the error body.
- **The proxy core stays shared.** Recorder, admission task, budget headers, metering body and retry headers. Only the edge calls dispatch on `WireFormat`.
- **`usage::Usage`** keeps the common counts: input (uncached), output, cache read, cache write. Format-specific fields move to `UsageDetail::{Anthropic{…today's tier, geo, speed, 5m/1h split, web}, OpenAi{reasoning, cache_write, audio, service_tier, long_context}}`. Pricing matches on the detail. The ledger writes the OpenAI detail to the existing `usage_detail` column.
- **Pricing per provider.**
  - `PriceBook` is per (org, provider); `OrgRules` holds a map by provider slug.
  - The snapshot loads every provider's overrides.
  - Overrides on OpenAI-format providers support `discount_ppm` only in milestone 4, since the rate-override columns are Anthropic-shaped. Rate overrides for them come later.

### Config

```toml
[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"      # *_FILE honoured; wrapped in Secret
catalog = "openai"                  # built-in catalog/openai.toml

[[providers]]
slug = "ollama"
format = "openai_chat"
base_url = "http://127.0.0.1:11434/v1"   # cleartext allowed on loopback only, as today
quirks = ["ollama"]                      # max_tokens rewrite and cap
[providers.models."llama3.1:latest"]
input_usd_per_mtok = "0"                 # explicit: free by policy
output_usd_per_mtok = "0"
context_window = 131072
max_output_tokens = 8192
```

- `[upstream]` stays as the `anthropic` provider, so existing configs keep working.
- Slugs are validated (`provider::is_valid`). A model name may belong to only one provider per wire format, checked at load.
- An unrouted model gets OpenAI's 404 `model_not_found`. It never falls back to another provider (fallback is milestone 10). Since Task 8b, one provider may take every unlisted name instead (`unlisted_models = "forward"`).
- A self-hosted model not listed in config is unknown, and follows `on_unknown_model`. Setting `default_model = { input_usd_per_mtok = "0", … }` makes every model on a provider free.

### `/v1/chat/completions` request flow

1. **Authenticate.** `require_identity` checks the gateway key as today (the OpenAI SDK sends Bearer). The 401 comes back in OpenAI's shape on this route.
2. **Parse the facts.** Route the model to a provider; an unknown model gets 404.
3. **Refuse what can't be priced or bounded yet**, with a 400 naming the field: `audio` output, `modalities` with audio, `web_search_options`, `prediction`. Image, file and audio input parts count as input from outside the body and reserve the whole context window, as Anthropic file inputs do.
4. **Admit.** The same `BudgetGate` runs, with an estimate of input bytes ÷ 3 plus the cap × `n`, at the dearest rates.
5. **Rewrite the body (`rewrite.rs`) on a copy.** Set `include_usage` on streams, and apply the output cap for every provider priced in its config (Task 6 review). Nothing else changes. The client's `OpenAI-Organization` and `OpenAI-Project` headers are never forwarded.
6. **Send** with the provider's auth. Requests forward `content-type` and `accept`. Responses return `content-type`, `x-request-id`, `retry-after`, `x-should-retry` and `x-ratelimit-*`. An upstream 401 or 403 becomes 502.
7. **Meter** the JSON or SSE response. Price by the model and tier in the response. Settle and record exactly once, as today. The budget headers apply.

## Progress (2026-11-06)

- **Task 1 done.**
  - `src/provider.rs` is now `src/provider/mod.rs`: `WireFormat`, `StreamUsage`, `Quirks` (`stream_usage`, `ollama_max_tokens`) and `UpstreamAuth`. `upstream.rs` holds `Upstream`, moved out of `proxy`: one client per provider (no redirects, no proxy), the fixed endpoint for its format (`v1/messages`, or `chat/completions` under a base URL ending in `/v1`), and the key as a sensitive header (`x-api-key`, or `Authorization: Bearer`). `is_cleartext_remote` moved with it. `registry.rs` holds `Provider` and `Providers` (`anthropic()`, `get`, `route`, `iter`).
  - `[[providers]]` is in `src/config/providers.rs`, with its tests in `providers_tests.rs` beside it. `Config.upstream` is still the Anthropic provider's `UpstreamConfig`, which now carries `format` and `auth`, and `Config.providers` holds the others. `ConfigError::MissingEnv` and `SecretFile` hold a `String`, because `api_key_env` names a variable at run time.
  - `AppState.providers: Arc<Providers>`. `AppState::new(keys, upstream, budget)` keeps its call shape (Anthropic alone), and `AppState::from_providers` is what `main` uses. `/v1/messages` sends to `providers.anthropic()`. `main` builds every provider right after loading the config, before Postgres, logs each one without its URL, and warns about cleartext as before.
  - Tests: 24 config, 6 registry, 9 upstream (7 of them moved from `proxy`), 2 in `provider`, and 2 integration tests in `tests/providers.rs`: `/v1/messages` reaches Anthropic and not Ollama, and the registry built from config text. A mutation check broke the cleartext, reserved-key, duplicate-model, set-twice and `invalid`-name rules one at a time, and a test failed each time. Integration tests changed only in the `Upstream` import path. Suite: 741 passed (705 before).
  - **Decisions the plan left open:**
    - The `anthropic` provider always exists. With neither `[upstream]` nor an `anthropic` entry, it takes today's defaults and needs `ANTHROPIC_API_KEY`, as before. An `anthropic` entry may set `api_key_env` (default `ANTHROPIC_API_KEY`), `base_url`, timeouts, `catalog = "anthropic"`, `stream_usage = "always_sent"` and `allow_cleartext`. It refuses `models`, the `ollama` quirk and `inject`.
    - Only `anthropic` may use `anthropic_messages`, and `anthropic` must use it. A second Messages provider would never be routed to, because `/v1/messages` doesn't route.
    - `route(AnthropicMessages, _)` is always `anthropic`, so unknown models still follow `on_unknown_model`, as today. The Anthropic catalog's models are therefore not in the route table. The rule "one provider per model per format" is checked across the `[providers.models]` tables. **Task 4** must extend it to catalog models when `catalog = "openai"` exists.
    - `catalog` must name a built-in catalog for the provider's format. Only `anthropic` exists, so `catalog = "openai"` is refused until Task 4.
    - Cleartext: `[[providers]]` refuses `http://` beyond loopback unless `allow_cleartext = true`, a new per-provider switch: none existed, and the Risks table says "unless explicitly allowed". `[upstream]` keeps today's startup warning, so existing configs load unchanged.
    - `api_key_env` must look like a variable name (`[A-Z_][A-Z0-9_]*`, up to 128 characters), so a key-shaped value is refused before any error names it. The error for a missing variable still names it, because operators need that. It may not name `DATABASE_URL`, `GARMR_ADMIN_TOKEN` or `GARMR_METRICS_TOKEN`, nor `ANTHROPIC_API_KEY` for a provider other than `anthropic`. Without `api_key_env`, an OpenAI Chat provider sends no auth header (Ollama, local vLLM).
    - Configured model names must pass `model_name::exact_label` unchanged and may not be `invalid`, because a malformed requested model is labelled `invalid` and must never route. Limits: both above 0, with `max_output_tokens` ≤ `context_window`. Prices are strings parsed by `Micros::parse_usd`. A provider with no models is allowed (it is never routed to), so Task 4's `default_model` design stays open.
    - Error text names entries as the seed does (`providers[1] (ollama)`, plus model names once they are valid labels), and never echoes a URL, key or bad value. The startup errors for a bad key or base URL now read `failed to set up the providers: provider <slug>: …` instead of naming `ANTHROPIC_API_KEY` or `upstream.base_url`.

- **Task 1 review fixes** (Rust and security reviews: no CRITICAL or HIGH):
  - `Providers::from_config` and `anthropic_only` refuse an Anthropic upstream in another format, and the registry re-checks slugs with `provider::is_valid`. `Provider::anthropic` and `Provider::new` are private to the registry. `anthropic_only` now returns a `Result`, so `AppState::new` does too, and its six call sites (tests, `auth.rs`) gained an `.expect`.
  - `api_key_env` may not end in `_FILE` (Garmr reads `<NAME>_FILE` itself, so the path would be sent as the key) or start with `GARMR_`, and no two providers may read the same variable. The `anthropic` provider counts as reading `ANTHROPIC_API_KEY` unless its entry names another.
  - A `[[providers]]` `base_url` may not carry a user name or password (`[upstream]` still may). `UpstreamConfig`'s `Debug` shows the URL with any userinfo as `***`.
  - Regression tests for `is_cleartext_remote`: IPv4-mapped loopback, `0.0.0.0`, `[::]`, `localhost.` and userinfo tricks count as remote; an uppercase scheme or host as loopback. `tests/example_config.rs` uncomments the `[[providers]]` example and parses it.
  - `main`'s Anthropic cleartext warning names "the anthropic provider's base URL". `docs/architecture.md` (module graph, table, class diagram) and the `docs/operations.md` startup sequence describe the registry.

- **Task 2 done** (refactor, no behaviour change).
  - `src/provider/anthropic/`: `facts.rs` (from `budget/facts.rs`), `sse.rs` and `wire.rs` (from `usage/`), `parse.rs` (the JSON and shared parsing from `usage/mod.rs`: `RawUsage`, `Merger`, `MAX_EVENT_BYTES`, and its tests), and `headers.rs` (from `proxy`: both allowlists, `anthropic-ratelimit-*`, `anthropic-beta`, the `request-id` rule and its three tests). Moved with `git mv`; only paths, `use` lines and visibility changed, except as below.
  - `usage` keeps the neutral types: `Usage`, `CacheWrites`, `MessageSummary`, `StreamSummary` and `StreamOutcome` (the last two moved up from `sse.rs`, as `metering`, `record` and `budget::settle` use them), `dimension.rs`, and `Usage`'s own four tests. `Dimension` is now `pub(crate)` for the parser. `budget` re-exports `FactsError`, `RequestFacts` and `ToolUses`, so their paths are unchanged; `budget::facts` as a module path is gone (nothing used it).
  - `proxy` matches on the provider's `WireFormat` once, after reading the body: `AnthropicMessages` goes on with the Anthropic facts, headers and request ID; `OpenAiChat` logs and returns `GatewayError::Internal` (unreachable: the registry refuses it for `anthropic`). `Meter::for_response` takes the format: `OpenAiChat` logs and is `Unmetered { uncertain: true }`, so it could never report 0.
  - **Decisions:**
    - `MessageSummary::from_json` became the free function `provider::anthropic::message_summary`, so the neutral type carries no Anthropic method. The function body is unchanged.
    - One new unit test (`metering`: an OpenAI Chat response is unmetered and uncertain). Suite: 750 passed, 5 ignored (749 before). Integration tests unchanged.
    - `cargo doc` with `-D warnings` passes: the two private intra-doc links at HEAD (`admin_api`'s `Actor`, `store`'s `ADMIN_LOCK_TIMEOUT`) are now plain code text.

- **Task 3 done** (refactor, no behaviour change for Anthropic).
  - `usage::Usage` is now the four common counts, `input_tokens`, `output_tokens`, `cache_write_tokens` (was `cache_creation_input_tokens`) and `cache_read_tokens` (was `cache_read_input_tokens`), plus `detail: UsageDetail`. `UsageDetail::Anthropic(AnthropicUsage)` holds the 5m/1h cache-write split, web search and fetch counts, tier, region and speed, with their old field names. `Usage::ANTHROPIC_ZERO` replaces `Usage::ZERO`; `Usage` no longer derives `Default` (a default would have to pick a format). `Usage::anthropic()` gives the detail; `cache_writes()` matches on it. The Anthropic parsers (`provider::anthropic::parse`'s `Merger`) build the Anthropic detail.
  - `PriceBook::price` matches on the detail (`price_anthropic`); `multipliers` and the server-tool counts read `AnthropicUsage`. `reservation` and `limits` are unchanged (they take the estimate, not usage).
  - `pricing::books`: `Catalogs` (each provider's base catalog, keyed by `Catalog::provider`; `From<&Arc<Catalog>>`, `From<Arc<Catalog>>`) and `PriceBooks` (one org's books by provider slug; `build(catalogs, overrides_by_provider)`, `get`, `providers`). `OrgRules.prices` is a `PriceBooks`; `OrgRules::unrestricted` still takes one book. `PriceBook::overrides()` is new (tests and the snapshot test read it).
  - The snapshot's override query no longer filters by provider: it reads every provider's rows with their `provider`, groups them per org and provider, and builds a book for each provider in `Catalogs`. `load_snapshot` and `Refresher::spawn` take `impl Into<Catalogs>`, so every `load_snapshot(&catalog)` caller (main, refresher, ~15 tests) compiles unchanged.
  - `AdmitRequest` gained `provider: &str` (the proxy passes `provider::ANTHROPIC` for `/v1/messages`). `PgBudgetGate::plan` takes `rules.prices.get(provider)`; `Admission.prices` is that book, so `Admission::provider()`, settlement and the ledger's `catalog_version` and `provider` columns are as before.
  - **Evidence of no change:** the usage log keeps its field names (`cache_creation_input_tokens = usage.cache_write_tokens`, and so on), and `record`'s test asserting every logged field passes unchanged in its expected JSON. The ledger writes the same columns from the same values (`batch::counts`, `tier`, `geo`, `speed` are now shared by `ledger.rs` and `batch.rs`); the `usage_detail` column stays `NULL` for Anthropic (nothing writes it yet; `ledger_entries_usage_detail_shape` is untouched). The schema, settle, outage, overshoot, metrics and usage-record tests pass with only the type moves. Suite: 757 passed, 5 ignored (750 before, plus 7 new).
  - New tests: `pricing::books` (4: separate books with only their own overrides; no book for a provider without a catalog even with overrides; no catalogs, no books; one catalog converts), `AllowAll` refuses a provider it has no book for, `budget_pg`: a provider without a book is refused and holds nothing (no ledger entry, no counter), and `control::snapshot`: anthropic and bedrock overrides (one via the admin service, one inserted directly) load into separate books when both have catalogs. A mutation check (the old `p.provider = 'anthropic'` filter; a gate falling back to the anthropic book) failed the new Postgres tests.
  - **Decisions:**
    - `UsageDetail::Anthropic` is a newtype variant over `AnthropicUsage`, not a struct variant, so the parser and tests can build and copy the detail as a value. Only one variant exists; Task 7 adds `OpenAi`, and every `match` (and the irrefutable `let` in the pricing test helper) will then need its arm.
    - The common cache-write count is the reported total; the 5m/1h split stays in the Anthropic detail, and `cache_writes()` keeps today's rule (the larger of the total and its breakdown, the remainder at 1 hour). The ledger's `web_search_requests`/`web_fetch_requests`, `service_tier`, `inference_geo` and `speed` come from the Anthropic detail and are `NULL` for any other format.
    - **A provider with no price book is refused** (`AdmitError::ModelNotPriced`, 403, `x-should-retry: false`) whatever `on_unknown_model` says, because with no catalog there is not even a dearest rate to reserve at. It is logged at `warn` with the slug. Unreachable today (`/v1/messages` only goes to `anthropic`); Task 4 gives every routed provider a book.
    - Overrides for a provider without a catalog are loaded but left out of every book (`PriceBooks::build`). The admin service already accepts any valid provider slug.
    - `main` still passes the one built-in catalog (`Catalogs::from(&catalog)`); the registry's only catalog is `anthropic`'s. **Task 4** builds `Catalogs` from the registry (`Provider::catalog()`) once `catalog = "openai"` and config prices exist. `AllowAll` and `tests/common/gate.rs`'s `FakeGate` keep one book; `AllowAll` refuses another provider.

- **Task 4 done** (2026-11-07).
  - **`catalog/openai.toml`**, from <https://developers.openai.com/api/docs/pricing.md> (the Standard, Flex, Fast and Ultrafast tables), the four model pages (`/api/docs/models/<id>.md`: limits and Chat Completions support), the Chat Completions reference (`service_tier`), and the Fast, Flex, Ultrafast and prompt-caching guides, all fetched on 2026-11-07 (URLs in the file). Models: the five GPT-6 flagship text models, GPT-6 Astra, GPT-6.1 Sol, GPT-6.1 Terra and GPT-6 Luna (the four the models page features) and GPT-6 Sol (added in the review: still listed and priced, though 6.1 Sol replaces it), all 1,050,000-token context and 128,000 max output. Tiers as the response reports them: `default`, `flex`, `priority` (Fast mode; the reference says the response shows `priority` for a request of `fast` or `priority`; a reported `fast` reads as `priority` too) on all four, and `ultrafast` on Astra and 6.1 Sol (the only ones the page prices). Each tier has input, cached input, the 30-minute cache write and output, plus long-context rates above 272,000 input tokens (the page: "Short context: ≤272K input tokens. Long context: >272K"). Rates are copied from the tables as given, not derived from the model pages' multipliers (they agree).
  - **Left out**, because the page doesn't price them for Chat Completions or a response can't show them: Batch (its own API); 12-hour cache writes (Responses API only, per the caching guide); the 10% regional-processing uplift (not in the response); `scale` (no per-token price: unknown, so dearest and flagged); and every other model (GPT-5.x and o3; Cyber, Rosalind and legal configurations; realtime, audio and image models). GPT-6 Luna's page also says Chat Completions supports function calling only with `reasoning_effort: "none"`; that is Task 5's concern.
  - **Types.** `usage::OpenAiServiceTier` (`Default`, `Flex`, `Priority`, `Ultrafast`, `Unknown`; `from_wire` maps `fast` to `Priority`) and `UsageDetail::OpenAi(OpenAiUsage { reasoning_tokens, audio_input_tokens, audio_output_tokens, service_tier })`, with `Usage::OPENAI_ZERO` and `Usage::openai()`. `pricing::Catalog` now holds `CatalogPrices::{Anthropic(AnthropicPrices), OpenAiChat(ChatPrices)}`; `Catalog::model` and `models_on` stay Anthropic-only, and `lists`, `model_ids`, `format`, `chat`, `built_in_named`, `from_openai_chat_toml`, `configured` and `for_provider` are new. `pricing::chat`: `ChatPrices`, `ChatModel`, `ChatTier`, `ChatRates`, `PriceSource::{Hosted, Configured}`, `ConfiguredPrice`. `Priced::Cost` gained `notes: PriceNotes { assumed_service_tier, configured_free }`; `Unpriced::AudioTokens` (`audio_tokens`) is new. Config: `ProviderConfig.default_model`, `[[providers]] default_model = { … }` (same fields as a model). Registry: `Provider::prices()` (an `Arc<Catalog>` under the provider's slug), `Providers::catalogs()`, `ProvidersError::Prices`.
  - **Tests**: 812 passed, 5 ignored after the review fixes (757 before Task 4): catalog validation (rate order, $0 refused in a hosted catalog, unknown or aliased tier names, missing default tier, long-context rules, unknown fields), each tier, Ultrafast, long context (and cached input counting toward it), cached and written input, reasoning not double counted, an unknown or missing tier at the dearest and flagged, audio unpriced, unknown models, the context window, format mismatch, discount-only overrides, self-hosted $0 and non-zero, `default_model`, a model with no price, the reservation at the dearest reachable tier and near the threshold, an unreachable tier priced exactly when reported, a named unlisted tier at the dearest listed one, `gpt-6-sol`'s published rates, an unlisted self-hosted response model never priced at a cheaper default, `configured_free` only on $0 rates, ignored overrides warned once, limits, settlement's `assumed_service_tier` flag, config (`catalog = "openai"`, `default_model`, catalog-model uniqueness, the $1,000 cap), and the registry (catalog routes, catalogs by slug, clashes). A mutation check (cheapest tier for the dearest, no audio check, no long context) failed tests each time.
  - **Decisions:**
    - **Unknown tier.** A missing, unknown or unlisted tier (including `ultrafast` on a model without it) is priced at the model's dearest rates, each rate the highest of any of its tiers, and `Priced::Cost` carries `PriceNotes::assumed_service_tier`. Settlement adds the ledger flag `assumed_service_tier` (no migration: flags are free-form words) and counts the priced amount as `completed`.
    - **Self-hosted $0.** Configured rates may be `"0"` (at most $1,000, checked in config). A charge whose applied input and output rates are $0 sets `PriceNotes::configured_free` (review fix: zero tokens on a paid model are $0 but not free); it is not a ledger flag.
    - **`default_model` never under-charges a listed model** (review fix, security MEDIUM 1). Settlement now calls `PriceBook::price_for(requested, response, …)`. In a configured book, an unlisted response model for a request naming a different listed model is priced at the dearer of the two models' rates and limits, flagged `assumed_model`; with no requested model and listed models, it is `UnknownModel` (charged its reservation). A request for an unlisted model still takes the default. Task 9 writes it to `usage_detail`. Configured rates ignore the tier (no flag), charge cached and written input at the input rate, and have no long-context rates. The book's version is `config`.
    - **Ultrafast is listed but not reachable** (review fix). Chat Completions accepts and reports only `auto`, `default`, `flex`, `scale`, `priority` and `fast`, so the `ultrafast` tables say `chat_completions = false`. The reservation and a missing or unknown tier use the dearest reachable tier (Fast, 2×; Ultrafast at 6× would hold $38.40 for an uncapped Astra request). A reported `ultrafast` is still priced exactly, and a named tier the model doesn't list is priced at its dearest listed tier, flagged. A default tier must be reachable.
    - **Rate overrides on an OpenAI Chat provider are ignored at load** (`PriceBook::new` leaves them out; discount-only overrides apply). The snapshot (`store::rules`) warns once per (org, provider, override version) per process, saying the whole override, discount included, is ignored (review fix: no repeat on every reload). Refusing them at load would break every snapshot reload over one admin row; refusing them in the admin API needs it to know each provider's format (a follow-up). An override with both rates and a discount is left out whole: the discount alone on catalog rates is a price nobody agreed to.
    - **A provider with a catalog takes no `models` or `default_model`** (prices come from one place). `catalog = "openai"` may be used under any slug (`Catalog::for_provider`), so books, overrides and the ledger are keyed by the provider's slug. Two providers on the same catalog clash on its models and are refused.
    - **Catalog models route.** The registry's route table now includes a provider's catalog models; uniqueness is checked across configured and catalog models, in config and again in the registry. `default_model` prices any model but routes none: how an unlisted model reaches a `default_model` provider is Task 8's choice.
    - `main` builds `Catalogs` from the registry (`Providers::catalogs`); the metrics sink and the admin catalog view still get Anthropic's catalog.
    - `catalog.rs`'s tests moved to `catalog_tests.rs` to keep the file under 800 lines; `chat.rs`'s are in `chat_tests.rs`.

- **Task 5 done** (2026-11-07; the security review follows).
  - **`src/provider/openai/facts.rs`**: `ChatFacts::parse`, one streaming serde pass over a Chat Completions body that keeps no prompt text (tests in `facts_tests.rs`). Fields: `model: Option<RequestedModel { exact, label }>`, `max_completion_tokens`, `max_tokens`, `n`, `stream`, `stream_options: StreamOptions::{Absent, Present { include_usage }}` (for Task 6), `client_tools`, `external_input`; `output_cap()` (`max_completion_tokens`, else `max_tokens`) and `reserved_cap()` (the larger of the two). `ChatFactsError` has static, client-safe messages that start with the field, `param()` for OpenAI's error `param` (Task 8), and maps to `GatewayError::BadRequest`. `src/provider/json.rs` holds the key type (`Name`) and the depth check, now shared with the Anthropic reader (moved, unchanged).
  - **The estimate**: `budget::estimate::estimate_chat` and `cost_chat`. Input is the Anthropic rule (now one helper, `prompt_tokens`; the Anthropic estimate is unchanged): bytes ÷ 3, at most the context window, or the whole window for external input, counted once. Output is the reserved cap, else the model's maximum output, at most that maximum, × `n`. No server tools. Limits and the reservation come from `PriceBook::limits` and `reservation` with the exact model name (dearest reachable tier).
  - `proxy::read_facts` takes the parser (`fn(&[u8]) -> Result<T, E>`), so Task 8 reuses its blocking-thread path for bodies over 1 MiB; tested with `ChatFacts::parse` at both sizes.
  - Tests: 25 facts, 12 estimate (OpenAI catalog and a configured book: listed, unknown, $0, a name with no exact form), 2 proxy. A mutation check (no `× n`; `output_cap` for `reserved_cap`; no upper bound on `n`; no audio-ID check; no repeat check) failed tests each time.
  - **Decisions:**
    - **The model.** `RequestedModel::exact` is the name as sent, kept only when it passes `model_name::exact_label` unchanged and isn't `invalid`: the only names a provider can list (config holds them to that rule). A longer or malformed name has no exact form, so Task 8's `route()` gets `None` and answers 404, and the estimate sizes it as unlisted; `label` (cut at 128 bytes) is for logs only. This closes the Task 8 follow-up's data side; the route still has to use `exact`. A missing or `null` model is `None` (Task 8: 404, or OpenAI's 400).
    - **Both caps sent**: `output_cap()` follows the plan's precedence (what the Ollama rewrite sends), but the estimate uses the larger, because a provider might honour either field.
    - **`n`**: 1 to 128 (OpenAI's own limit), `null` is 1; anything else is a 400.
    - **Strict types where a misread changes the bound**: a cap that isn't a positive integer, `stream` that isn't a boolean, and `stream_options` that isn't an object with a boolean `include_usage` are 400s. `null` means not sent everywhere.
    - **Tools**: only `function` and `custom` (a tool without a type counts as a function); any other type is a 400. Chat Completions has no server tools, so an unknown one could only be a provider extension Garmr can't bound.
    - **External input** is searched for in `messages` only, so a JSON schema property named `file` in `response_format` or a tool's parameters never reserves the window. Every `image_url` part counts, even a `data:` URL: image tokens don't follow the bytes. A message's non-null `audio` (an earlier audio response by ID) counts too.
    - **`service_tier` is not refused** (closes the Task 5 follow-up): the reservation already uses the dearest reachable tier, the response's tier decides the price (an unknown one at the dearest, flagged), and the upstream refuses values it doesn't take.
    - **Refusals** are 400s for any non-null `audio`, `web_search_options` or `prediction`, and `modalities` containing `audio` (as an element, or the bare string). Repeats of the read fields (`model`, both caps, `n`, `stream`, `stream_options`, `tools`, `audio`, `modalities`, `web_search_options`, `prediction`) are 400s; `messages` isn't tracked (both copies are scanned, and the bytes bound covers both).
    - GPT-6 Luna's "function calling only with `reasoning_effort: none`" is the upstream's rule to enforce; it doesn't change the bound.

- **Task 5 review fixes** (Rust and security reviews: no CRITICAL or HIGH):
  - **Odd-case keys (security MEDIUM 1).** Go upstreams (Ollama) match JSON keys case-insensitively, the last match winning, so `{"max_tokens":1,"MAX_TOKENS":4096,"N":128}` would reserve one token. `provider::json::is_lookalike(key, name)`: not equal, the same number of characters, each the same ASCII letter in any case or any non-ASCII character. That is wider than Unicode simple folding on purpose (the Kelvin sign and `ſ` fold to ASCII; any non-ASCII character is assumed to). A lookalike of a top-level field Garmr reads, of `stream_options.include_usage` or of a tool's `type` is a 400, `ChatFactsError::OddCaseField` (`request body spells a known field in another case`). Inside a message, a lookalike of `content`, `audio` or a part's `type` sets `external_input` instead (the conservative side, without refusing clients over their own content). Cost: a one-character key that is non-ASCII or `N` is refused, as it could be read as `n`.
  - **External input inverted (security MEDIUM 2).** `src/provider/openai/messages.rs` reads only a message's `content` and `audio`: a part is sized by its bytes only when its `type` is `text` or `refusal` (every copy, if repeated), or when it has no `type` and no field but `text`. Anything else (`video_url`, `audio_url`, `image_embeds`, `input_image`, a type Garmr doesn't know, a non-string type, a nested array) reserves the window. Tool calls are no longer searched (their `type` is `function`).
  - **Depth.** The visitors now recurse at most five levels (body, messages, message, content, part) and serde_json skips deeper values without recursing, so its limit can't be met: `ChatFactsError::TooDeep` is gone and deep nesting is accepted (tested at 100,000 levels). `json.rs` pins `is_too_deep`'s reliance on serde_json's wording with a test (security LOW 3); the Anthropic reader still uses it.
  - **Rust fixes:** `messages` is a tracked field (a repeat is a 400); `Top::read` is a short dispatch over `Field` with `field_of`, `read_cap` and `refuse_unless_null`; the Anthropic facts tests moved to `anthropic/facts_tests.rs` (`facts.rs` 529 lines); `output_cap` is `#[cfg(test)]` (Task 6 un-gates it for the Ollama rewrite); `ChatFactsError` has one message source (`message()`, behind a hand-written `Display`); the duplicated test case is gone; the scalar `visit_*` methods come from `scalar_visits!` and each visitor's boilerplate from `visited!` (`openai/visit.rs`). `openai/facts.rs` is 686 lines.
  - **Private fields (Rust LOW 9): done.** `ChatFacts` and `RequestedModel` fields are private with accessors, so `n` (1–128) and the caps (> 0) can't be built wrong: an `n` of 0 would reserve no output. The churn was small: the estimate tests now build facts by parsing JSON.
  - `.gitignore` ignores `*.swp` (an editor's swap file sat untracked in `src/provider/anthropic/`).
  - Tests: 851 → see the validation in the report; a mutation check (no top-level lookalike check; an untyped part with other fields as text; no odd-case `type` in parts; ASCII-only lookalikes) failed tests each time.

- **Task 6 done** (2026-11-08; the security review follows).
  - **`src/provider/openai/rewrite.rs`** (tests in `rewrite_tests.rs`): `ChatRewrite::for_provider(&ChatFacts, &Provider) -> Result<ChatRewrite, RewriteError>`, `is_noop()`, `apply(self, &Bytes).await` (a blocking thread above 1 MiB) and `apply_now(self, &Bytes)`, each returning `Bytes`. `RewriteError::{UnknownMaximum, NotParsedBody, Internal}`, static text. `Provider::max_output(model)` (listed model, else `default_model`; the registry now keeps `default_model`). `INLINE_PARSE_MAX_BYTES` moved from `proxy` to `provider`, shared by both. No route calls it yet (Task 8).
  - Tests: 33 (stream usage false→true, null, absent only when streamed, other keys kept in order, unstreamed untouched, `always_sent`; the Ollama cap from each cap, both (the larger), the model maximum, nulls, the clamp, equal to what the estimate held, `max_completion_tokens` removed; both at once; a table of varied bodies × quirks × stream for every other field, value bytes and key order; byte-for-byte messages; same-pointer `Bytes` on the fast path; a >1 MiB body; refused bodies; provider-sourced maximum against `PriceBook::limits`). A mutation check (`output_cap` for `reserved_cap`, no clamp, inject without `stream`, no re-checks, `include_usage` not set, `max_completion_tokens` kept, no unchanged-body path) failed tests each time.
  - **Decisions:**
    - **Key order without `preserve_order`.** serde_json's `raw_value` feature (no new crates) instead: the top level is deserialised into a `Vec` of (key, `&RawValue`) borrowed from the body, and only `stream_options` (a small sub-value) is read again. Values Garmr doesn't set are written back byte for byte (number spellings like `1E400` or `1.50`, escapes and inner whitespace too), repeats of unread fields are kept, and the 32 MiB `messages` never becomes a `Value` tree. `preserve_order` would have changed every `Value` map in the crate (and in dependencies, by feature unification), and would still re-format numbers and collapse repeats.
    - **The cap sent is `reserved_cap()`** (the larger of the two client caps), not `output_cap()`'s precedence from decision 4, so Ollama can never generate more than the reservation held per choice. `output_cap` stays test-only.
    - **Unknown maximum is an error, not impossible by construction**: `ChatRewrite::for_provider` returns `RewriteError::UnknownMaximum` for a config-priced provider when the model is neither listed nor covered by `default_model` (since the review fixes: any config-priced provider, and a catalog provider can no longer take the `ollama` quirk). The client cap alone is not used then, because it can't be clamped. Routing only reaches listed models today, so Task 8 maps it to a 500-class error.
    - **The dependency on the facts** is by type (`ChatRewrite` has private fields and is built only from `&ChatFacts`) and re-checked at apply time for the fields it writes, so a drifted facts parser can't let an odd-case copy through.
    - `stream_options: null` on a stream is replaced in place; a `max_tokens: null` is replaced in place; new fields are appended last. A client `stream_options` on an unstreamed request is left alone (the client's choice; Garmr adds nothing).
    - A no-op rewrite skips parsing and the blocking thread; a rewrite that finds nothing to change (e.g. `max_tokens` already the value, no `max_completion_tokens`) returns the original `Bytes`.

- **Task 6 review fixes** (Rust and security reviews: no CRITICAL or HIGH):
  - **Memory amplification (security MEDIUM).** `ChatFacts::parse` refuses more than `MAX_TOP_LEVEL_FIELDS` (256) top-level fields (`ChatFactsError::TooManyFields`, "request body has too many top-level fields", no `param`) and more than `MAX_STREAM_OPTIONS_FIELDS` (16) in `stream_options` (`StreamOptionsTooManyFields`, `param` `stream_options`). A 32 MiB body of `"a":0,` keys would otherwise build ~550 MB of entry lists per rewrite. `rewrite.rs` documents that it relies on this bound. Tests at each limit and one over.
  - **The cap for every config-priced provider (security MEDIUM).** The cap rewrite (`max_tokens` = `min(reserved_cap, max)`, else `max`; `max_completion_tokens` removed) now applies to every provider priced in its config (`Provider::is_config_priced`: no catalog), not only under the `ollama` quirk: a vLLM that doesn't enforce the configured maximum (and with no cap defaults to context − prompt) could otherwise generate more than was held. vLLM honours `max_tokens`. Catalog-priced (hosted) providers keep their caps untouched: they enforce their published limits. **The `ollama` quirk now adds nothing** beyond config pricing; it is kept as a marker (configs keep loading) and is refused alongside a `catalog`, where no cap would be written. Internally `ChatRewrite::new` takes `stream_usage` and a private `Limit::{Hosted, Configured(max)}`. Tests: a config-priced vLLM without the quirk gets the maximum and has caps clamped; a hosted provider's caps pass through (streamed: only `stream_options` added); the config refusal.
  - **Ollama native fields, verified live (security LOW 3).** Ollama 0.40.15 (`llama3.1:latest`, 2026-11-08): `max_tokens: 3` held at 3 completion tokens (`finish_reason: length`) with `options: {"num_predict": 60}` or a top-level `"num_predict": 60` also sent. Native fields don't override the cap on the OpenAI endpoint, so they pass through.
  - **Deep nesting (security LOW 5).** A 100,000-level value in a pass-through field survives a rewrite that changes both fields.
  - **Doc wording (Rust LOW 1).** Top-level keys are decoded and re-escaped canonically; values are verbatim (module doc, `docs/usage-accounting.md`, and a test with `m\u006fdel`).
  - **Rust LOW 2.** The unchanged-cap check compares `raw.get().parse::<u64>() == Ok(cap)`.

- **Task 7 done** (2026-11-08; the security review follows).
  - **`src/provider/openai/usage.rs`**: `chat_summary(body) -> MessageSummary`, lean serde structs over `Scalar` (only `model`, `service_tier`, and `usage`'s totals plus `cached_tokens`, `cache_write_tokens`, both `audio_tokens` and `reasoning_tokens`; choices and everything else are skipped). `RawChatUsage::read`, `service_tier`, `response_model`, `with_tier` are shared with the stream parser.
  - **`src/provider/openai/sse.rs`**: `ChatSseParser` (`feed`, `finish -> StreamSummary`), tests in `sse_tests.rs`.
  - **`src/provider/openai/headers.rs`**: `upstream_request_id` (`x-request-id`), `client_response_headers` and `upstream_request_headers` (the request allowlist was trivial, so it is done: `content-type`, `accept`, plus the operator's key). Not yet called: Task 8 wires them.
  - **Shared pieces, extracted from the Anthropic edge (no behaviour change; its tests pass unchanged):** `provider/sse.rs` (`SseFramer`, `Frame::{Data, Skipped}`, `MAX_EVENT_BYTES`, moved from `anthropic/parse.rs`), which `SseUsageParser` now uses with its relevant-event filter; `provider/headers.rs` (the request-ID rule and allowlist filter, used by both header modules); `Scalar` moved from `anthropic/wire.rs` to `provider/json.rs` (re-exported from `wire`), with `read_count`, the lenient count rule `Merger::count` now uses.
  - **`metering`**: `Meter::ChatSse(ChatSseParser)` and `Meter::Json { format, .. }` (`json_summary` dispatches on the format). The placeholder `OpenAiChat` arm and its `tracing::error!` are gone (closes half of the Task 2 follow-up; the `proxy::messages` arm stays until Task 8).
  - **Fixtures** (`tests/fixtures/`): `openai_chat_completion.json` and `openai_chat_stream.sse`, built from the Chat Completions reference fetched 2026-11-08 (the "Response example" values and the `chat.completion.chunk` example; the reference documents but doesn't print the final usage chunk, so it is the documented shape, `choices: []` plus `usage`, with the example's counts, and earlier chunks carry the documented `"usage": null`); `ollama_chat_completion.json`, `ollama_chat_stream_usage.sse`, `ollama_chat_stream_no_usage.sse`, captured live from Ollama 0.40.15 (`llama3.1:latest`) the same day. Ollama sends no `x-request-id` and puts a `timings` object beside `usage`.
  - Tests: 16 JSON, 21 SSE (each fixture under every two-way split and byte by byte; CRLF and bare CR), 3 headers, 4 framer, 1 `read_count`, 5 metering (a real JSON body and stream metered, no usage, oversized, meter choice). Suite: 951 passed, 5 ignored (902 before). A mutation check (cached only out of input; no contradiction check; reasoning added to output; no lower-report flag; a truncated stream not uncertain; data after `[DONE]` read; a missing total not flagged; an error event ignored) failed tests each time.
  - **Decisions:**
    - **The response model is `model_name::exact_label`**, not `label`, as on the Anthropic path: a cut name could match a cheaper model. A missing or invalid model is uncertain; a model that changes between chunks becomes `invalid` and is flagged (rather than "the last non-null"), as the Anthropic parser does.
    - **An unknown `service_tier` is not `usage_uncertain`**: the counts are sound, and pricing already charges the dearest reachable tier with `assumed_service_tier`. A tier that changes between chunks is `Unknown` and flagged (the report contradicts itself).
    - **Contradictions keep the reported counts**: cached + written above `prompt_tokens` gives input 0 with the cached and written counts as reported (never trimmed to fit), flagged. A detail above its total (reasoning or audio above `completion_tokens`, audio above `prompt_tokens`) is flagged too.
    - **Two usage reports**: each count takes the larger value (so "take the later" whenever it isn't lower), flagged if the later is lower in any count. Repeating usage that only grows (vLLM's continuous usage) is not flagged.
    - **Every non-`Completed` stream is uncertain** (no `[DONE]`, an `error` event), as are `[DONE]` without usage, an oversized event and an event that isn't JSON. Before `[DONE]` only: anything after it, oversized or not, is ignored.
    - **Other detail keys are ignored, not flagged** (unlike Anthropic's unknown billable keys): OpenAI's details (`text_tokens`, `image_tokens`, prediction tokens) are parts of the totals already counted. A repeated field Garmr reads, or a `usage`/details value of the wrong type, fails serde's parse of the body or chunk, which is uncertain.
    - **`content-encoding` is in the response allowlist** (the plan's list omitted it): the body passes through undecoded, as for Anthropic, so dropping it would corrupt a compressed body; metering already treats an encoded body as uncertain.

- **Task 7 review fixes** (Rust and security reviews: no CRITICAL or HIGH):
  - **`total_tokens` (security MEDIUM).** Now read. Present and unequal to prompt + completion is `usage_uncertain`; a larger total is also metered as output (priced at the output rate) and recorded in the new `OpenAiUsage::unreported_output_tokens` (Task 9 writes it to `usage_detail`). JSON and the stream's usage chunk alike.
  - **After `[DONE]` (security MEDIUM).** Frames are still parsed: a `usage` (merged by max), an error or an event that is oversized or not JSON is flagged; plain content stays ignored and unflagged. Decision: unreadable events after `[DONE]` are flagged too, since they could have carried usage.
  - **Huge counts (security LOW 3).** `read_count` reports a float ≥ 2^64 (saturated to `u64::MAX`) as inexact, so both formats flag it; Anthropic's tests pass unchanged, and each format has a test.
  - **Error-typed events (security LOW 4).** A chunk with top-level `"type": "error"` is an error, before (`Errored`) or after `[DONE]` (flagged).
  - **Rate-limit headers (security LOW 5).** `openai::headers::client_response_headers` returns at most 16 `x-ratelimit-*` headers, each at most 256 bytes; the rest are dropped silently. Anthropic's are unchanged. Repeated header values all come back (tested).
  - **CLAUDE.md (Rust LOW).** The `usage` row describes the OpenAI detail.
- **Task 8 done** (2026-11-15; the security review follows).
  - **The route.** `POST /v1/chat/completions` in `lib.rs`, beside `/v1/messages`, behind the same request-ID layer and 32 MiB body limit, with its own auth route layer (`auth::require_identity_openai`: the same rules through one body, `identify`, refusing in OpenAI's shape). The 404 text names the three served routes.
  - **The shared flow.** `src/proxy.rs` is now `src/proxy/mod.rs` (504 lines) plus `src/proxy/chat.rs`. Both handlers read the body and their format's facts, then run one core, `Exchange` (`recorder`, `admit`, `send`): `AdmissionTask` (now owning an `AdmitFacts` and the provider's slug), the send with the format's request allowlist and the provider's key, the 401/403/3xx → 502 mapping, `Meter::for_response(format, …)`, the format's response allowlist and request-ID header (three small `match`es on `WireFormat`), then the budget headers. The placeholder `OpenAiChat` arm in `messages` is gone: `/v1/messages` takes `providers.anthropic()` and never routes. `sent_upstream()` moved into `send`.
  - **Admission by format.** `budget::AdmitFacts::{Messages(RequestFacts), Chat(ChatFacts)}` replaces `AdmitRequest.facts: &RequestFacts`; `AdmitFacts::cost` dispatches to `estimate::cost` or `cost_chat`, and `model_label` gives the ledger its label. `PgBudgetGate`, `AllowAll` and the test `FakeGate` (now also `priced_by(…)`, refusing another provider) call it.
  - **Error shape.** `error::ErrorShape::{Anthropic, OpenAi}` and `GatewayError::into_response_as(shape)`; `IntoResponse` is the Anthropic shape, unchanged byte for byte (a test pins the bytes). The recorder carries the shape (`with_error_shape`), so every `fail` renders right. OpenAI's body is `provider::openai::error::body`. Mapping: 401 `invalid_request_error`/`invalid_api_key` (missing or invalid key); 400 `invalid_request_error` with `param` (new `GatewayError::InvalidField { message, param }`, from `ChatFactsError::param()`); 404 `invalid_request_error`/`model_not_found` with `param: model` (new `GatewayError::ModelNotFound`), and `unknown_url` for a route; 413 `request_too_large`; 403 budget `insufficient_quota`/`insufficient_quota`; 403 model not priced `invalid_request_error`/`model_not_priced`; 502, 503, 504 and 500 `server_error`. The retry headers are the same in both shapes.
  - **Routing.** `route(OpenAiChat, facts.model()?.exact()?)`: the exact name, never the label. Missing, malformed (no exact form, including names over 128 bytes), unlisted and Claude models are 404 `model_not_found`, before admission and with no ticket.
  - **Rewrite.** `ChatRewrite::for_provider` runs before admission and `apply` after it. A rewrite failure is `GatewayError::Internal` (500 `server_error`, logged with the provider and reason, never the body), written through the recorder before `sent_upstream`, so the record has the ticket, no upstream status and is certain: settlement is `not_sent`, 0, and a strict hold is released.
  - **Missing price book.** `AdmitError::NoPriceBook` (the client still sees model not priced: 403, `x-should-retry: false`), from `PgBudgetGate::plan`, `AllowAll` and `FakeGate`; `PgBudgetGate::admit` counts it as `Refusal::NoPriceBook`, `garmr_admission_refusals_total{reason="no_price_book"}` (`docs/operations.md`). `AllowAll` has no metrics to count into (tests only).
  - **`UsageRecord.provider`** (`Option<String>`, `UsageRecorder::with_provider`; `None` before routing), logged as `provider`. The ledger already writes `provider` from the admission's price book (`Admission::provider()`, since Task 3), so nothing changed there; Task 9 still owns `usage_detail` and the metrics label.
  - **`ChatFactsError::OddCaseField` carries the field it resembles** (`OddCaseField("max_tokens")`; `stream_options` for `include_usage`, `tools` for a tool's `type`), so the 400 names its `param`. Its message is unchanged.
  - Tests: `tests/chat_completions.rs` (13, wiremock and the scripted server): a JSON completion metered and recorded with its provider, request ID and budget headers; a stream metered and passed through byte for byte with its usage chunk; a stream arriving with `include_usage: true` (over a client's `false`) and `Content-Length` equal to the rewritten body; Ollama (config-priced) getting `max_tokens` from `max_completion_tokens`, no `max_completion_tokens` and no auth header, and the model maximum when uncapped; a budget refusal (403 `insufficient_quota`, `x-should-retry: false`, `x-garmr-budget-exhausted`); unknown, Claude, overlong, malformed and missing models (404 `model_not_found`, never admitted); odd-case keys, `n`, `web_search_options` (400 with `param`) and not JSON (no `param`); missing, unknown and Basic auth (401 `invalid_api_key`, no record); only the operator's Bearer key, `content-type` and `accept` upstream (no client `Authorization`, `x-api-key`, `OpenAI-Organization`, `OpenAI-Project` or cookie); an upstream `x-garmr-*` and `openai-organization` dropped, `x-ratelimit-*` kept; upstream 401 and 403 → 502 without the upstream text; the operator key in no response or log line (JSON logs at TRACE, the usage line included). Unit tests: the OpenAI body (fields, types and codes, retry headers), the Anthropic bytes, the OpenAI auth middleware, the recorder's shape and provider, routing by exact name, a rewrite failure releasing the hold (`budget_spend` is `not_sent`, 0), every `RewriteError` → `Internal`, and `NoPriceBook` from `AllowAll` and `PgBudgetGate` (`budget_pg`, with the metric). The Anthropic suite passes unchanged apart from `AdmitFacts` at the `AdmitRequest` call sites and `provider` in record literals. Suite: 985 passed, 5 ignored (963 before).
  - **Decisions:**
    - **`insufficient_quota` for budget refusals**, not `permission_error`: it is what OpenAI clients and tools read as "out of credit, don't retry", while `permission_error` reads as a key lacking access. The status stays 403 (OpenAI's own is 429, which the SDKs retry), with `x-should-retry: false`.
    - **A model only `default_model` would price routes nowhere** (closes the Task 4 follow-up): routing is by listed name only, so "no fallback" stays true and a typo can't reach a self-hosted provider. `default_model` still prices an unlisted *response* model, as Task 4 designed. An operator lists every model a provider serves.
    - **`UnknownMaximum` is refused before admission**, so a config gap holds nothing; it can't be reached from config today (listed models need `max_output_tokens`). `apply`'s failures (`NotParsedBody`, `Internal`) come after admission and release the hold as above; the test drives the post-admission step with a body the facts would have refused.
    - **Two auth middleware functions, not a route extension**: the shape is fixed per router, so no request-time lookup can pick the wrong one. Unknown routes keep Anthropic's 404 (no route, so no shape).
    - **`Content-Length`**: reqwest sets it from the `Bytes` sent; the client's is never in the allowlist. Tested against the received body.

- **Task 8 review fixes** (Rust and security reviews: no CRITICAL or HIGH):
  - **Rust LOW 1.** `anthropic_s_shape_is_unchanged_byte_for_byte` builds each case's own error twice and compares status, headers (retry headers included, a budget refusal among the cases) and bytes of `into_response_as(Anthropic)` with `into_response()`.
  - **Rust LOW 2.** `a_client_that_leaves_mid_stream_gets_one_record_and_its_hold_settled`: one record, `client_gone`, uncertain, settled `incomplete` at the estimate.
  - **Rust LOW 3.** Both handlers take `started_at` at entry and pass it to `Exchange::new` (with the request ID and identity, as `Caller`), so the period, price and latency run from arrival (the recorder's clock already started at entry on both).
  - **Rust LOW 4.** `UsageRecorder::fail`'s doc re-wrapped (and says "the provider", not Anthropic).
  - **Security LOW 1: large bodies bounded.** `proxy/large_body.rs`: `LargeBodies` (in `AppState`, `with_large_bodies` for tests), `MAX_CONCURRENT_LARGE_BODIES` = 8 permits across both routes for bodies over `INLINE_PARSE_MAX_BYTES`, covering the facts parse and the chat rewrite (the proxy now runs `ChatRewrite::apply_now` under it; `apply` stays for tests and documents that it is unbounded). **Decision: wait up to `LARGE_BODY_WAIT` (1 s), then a retryable 503** (`GatewayError::Busy`: `x-should-retry: true`, `retry-after: 1`; `api_error`/`server_error`). A short wait absorbs bursts (a 32 MiB parse takes well under a second), so honest clients rarely see it; the bound stops a flood from queueing requests that each hold a body. 8 rather than the CPU count keeps behaviour the same on every host. The permit moves into the blocking task, so a client that leaves can't free it early. On chat, a 503 after admission releases the hold (`not_sent`). Tests: wait-then-refuse (paused clock), small bodies need no permit, the permit outlives an aborted handler, `read_facts` busy, the rewrite busy releasing the hold.
  - `Exchange::send` was split (`post`, `relay`, `streamed`): `send` is 26 lines, `AdmissionTask::run` 42.
  - **Upstream error bodies: "pass hosted, replace self-hosted"** (decided by the maintainer, 2026-11-15). The rule is `Provider::passes_upstream_error_bodies()` (`!is_config_priced()`). A non-2xx answer that isn't 401/403/3xx (still 502): from a hosted provider (OpenAI, Anthropic) the body and allowlisted headers pass as before; from a self-hosted one (vLLM, Ollama) the status is kept, the upstream body is dropped unread (the connection closes; nothing buffered), and the client gets `provider::openai::error::upstream_error_body`: `type` `upstream_error`, `code` `rate_limit_exceeded` (429), `client_error` (other 4xx) or `server_error`, message "the upstream provider returned an error". Only `retry-after`, `x-ratelimit-*` and `x-request-id` (from the allowlisted set) are kept, plus `content-type: application/json`, on any status (a 503's `retry-after` helps too). Logged at warn with the status and slug; **no body text is logged**, not even an excerpt. Accounting unchanged: the same `Unmetered` meter wraps the static body, so the record and settlement (0, `upstream_error`) are as before. Tests: an Ollama 500 naming an internal host (static body, host nowhere in the response, settled 0 `upstream_error`), an Ollama 429 (`retry-after`, `x-ratelimit-*` kept, `server` dropped), an OpenAI 400 passed through byte for byte. A mutation (always pass) failed the two Ollama tests.
  - Chat test helpers moved to `tests/common/openai.rs`.

### Live check against Ollama (2026-11-15)

The gateway ran locally against Ollama 0.40.15 (`llama3.1:latest`, $0 in config, `max_output_tokens = 200`), with a seeded key and a daily budget of $1.00 and 10,000 tokens. Every check passed:

- `max_completion_tokens: 5` stopped at 5 tokens (`finish_reason: length`), because Garmr sent it as `max_tokens`.
- A stream sent with `include_usage: false` still ended with the usage chunk and `[DONE]`.
- With no cap, output stopped at 200, the configured maximum.
- The `x-garmr-budget-*` headers were present. `GET /garmr/v1/budget` and admin spend both showed 267 tokens, $0.
- The ledger had one reserve and one settle per request, with `provider = ollama`, catalog `config`, Ollama's real counts (cached tokens split out of input) and $0.
- Error cases:
  - a request too large for the budget got 403 `insufficient_quota` with `x-should-retry: false`;
  - an unknown model and a Claude model got 404 `model_not_found`;
  - an odd-case key got 400 with `param: max_tokens`;
  - a bad key got 401 `invalid_api_key`.
- When Ollama returned 404 for a model it doesn't have, the client got the 404 with Garmr's fixed body, and the log recorded the status and the provider only.

Found for later tasks:
- **Done in Task 9:** the metrics label Ollama models `model="other"`, because the model labels come only from the Anthropic catalog.
- (Task 11) `config/gateway.example.toml` still says requests to these providers "aren't served yet". **Done in Task 11:** the wording had already changed (it says OpenAI Chat providers serve `/v1/chat/completions`); checked, no change needed.
- (Minor, existing wording) A request too big for what is left is refused with "daily budget exhausted", even when the budget isn't used up.

- **Task 9 done** (2026-11-15; the reviews follow).
  - **`usage_detail`.** `src/store/detail.rs`: `usage_detail(usage, notes) -> Option<String>`, the one builder both writers call (`ledger::insert_settle` binds it as `$28::jsonb`, `batch::insert_settles` as a `text[]` column cast per row), so the rows are identical (tested). OpenAI Chat settles with usage write `{"reasoning_tokens", "audio_input_tokens", "audio_output_tokens"}` always, `service_tier` when reported (`OpenAiServiceTier::as_str`: `default`, `flex`, `priority`, `ultrafast`, `unknown`), `unreported_output_tokens` when non-zero, `"configured_free": true` and `"assumed_model": true` when set. Counts capped at `LEDGER_MAX`, as the columns. Anthropic settles keep `NULL`. `budget::settle::Settlement` gained `notes: PriceNotes` (the notes of whatever was priced, so a request counted at its estimate keeps them, as its flags do; `NONE` when nothing was priced).
  - **No migration.** `ledger_entries_usage_detail_shape` already allows any object up to 4096 bytes and the settle-only rule already holds; the largest detail is under 250 bytes (tested with `u64::MAX` counts). Its schema test (`tests/schema/strategy.rs`) is unchanged.
  - **Metrics.** `garmr_requests_total`, `garmr_spend_usd_micros_total` and `garmr_tokens_total` gained `provider` (labels written as `model`, `provider`, `status`, `team`, then `developer`). The latency histograms have no labels, so they are unchanged. `metrics::ModelLabels` (`labels.rs`) bounds both labels: the provider is a configured slug, `none` for a request never routed, otherwise `other`; the model is `model_name::exact_label` of the reported (else requested) model if that provider lists it, otherwise `other`. `main` builds it with `ModelLabels::from_providers(&providers)` (each provider's `model_names()`, now public: catalog IDs and configured models); `ModelLabels::from_catalog` serves one-catalog tests. `MetricsSink::new` takes `Arc<ModelLabels>` instead of the Anthropic catalog. The `MAX_SERIES` cap is unchanged; past it, team, model and developer become `other` and the provider (a few configured values) stays, so overflow is at most one series per provider and status.
  - **Admin catalog view.** `GET /admin/v1/catalog` takes `?provider=<slug>` (default `anthropic`), from every provider's `Catalogs` (`AdminState::new` takes `impl Into<Catalogs>`; `main` passes `providers.catalogs()`). The Anthropic shape is unchanged plus `format: "anthropic_messages"`; an OpenAI Chat catalog (`admin_api/catalog.rs`, moved out of `reads.rs`) shows `format: "openai_chat"`, `source` (`hosted` or `configured`), `version`, each model in force today with its tiers (`chat_completions`, rates, long-context rates) and `long_context_above`, and `default_model`. Unknown or unpriced: 404 `not_found`. Accessors in `pricing/chat_view.rs` (a child of `chat`, which is at 778 lines): `ChatPrices::models_on`, `default_model`, `ChatModel::{ids, effective_from, context_window, max_output, tiers}`.
  - **Admin refusal.** `POST /orgs/{id}/price-overrides` with `rates_usd_per_mtok` for an `openai_chat` provider (by its catalog's `format()`) is 422 `rates_not_supported`; discount-only is allowed. The load-time ignore-and-warn stays as the backstop (seed files and older rows).
  - **Tests:** 1021 passed, 5 ignored (995 before). `settle_pg/detail.rs` (a free Ollama row: provider, catalog `config`, exact detail with `configured_free`, Anthropic columns `NULL`; `assumed_model` with `unreported_output_tokens`; an Anthropic row keeps `NULL`; 21 identical settlements, one written alone and the rest in batches, equal but for ID and times), `store::detail` (6), `settle` (`configured_free` reaches the settlement, complete or not, and is never a flag), `metrics::labels` (4), registry (two providers, the cap keeping the provider, developers past the cap), sink (each provider's own list, an unconfigured provider, an unrouted request), `tests/chat_metrics.rs` (OpenAI and Ollama through the gateway, a 404 under `provider="none"`), `admin_api/providers.rs` (rates refused for hosted and self-hosted OpenAI Chat, discount allowed, Anthropic rates allowed, an unconfigured slug refused unechoed, the catalog view for all three and a 404). Mutation checks (batch writer without the detail; rates let through) failed tests.
  - **Decisions:**
    - **An override for a provider the gateway has no prices for is refused** (422 `unknown_provider`, the name not echoed). Such a row prices nothing (`PriceBooks::build` leaves it out), so storing it only hides a typo. Cost: during a rollout that adds a provider, the admin API of an instance on the old config refuses its overrides until it has the new config. The admin service and the seed still accept any valid slug (the seed is checked before the config is consulted; the load-time rules cover it).
    - **Stable types, 422:** `unknown_provider` and `rates_not_supported` join `invalid_reference` as 422s (the body is well formed; the gateway can't honour it). `docs/admin-api.openapi.yaml`'s error enum lists both.
    - **`provider="none"`** for an unrouted request (rather than `other`), like `status="none"`: it tells "no provider lists that model" from "a provider that isn't configured". A provider slugged `other` or `none` would be ambiguous, so config refuses both (review fix, below).
    - **The model label is the exact name** (`exact_label`), not `label`: a name over 128 bytes can't be counted as a listed 128-byte model.
    - **Anthropic series change identity** (`provider="anthropic"`): noted in `docs/operations.md` (metrics) and the README configuration section. The smoke test matches `{.*status="200".*}`, so it needs no change.
    - **Admin spend views are unchanged**: they read `spend_counters` by subject and period, with no provider.

- **Task 9 review fixes** (Rust and security reviews: no CRITICAL or HIGH):
  - **Reserved slugs (Rust MEDIUM).** `config/providers.rs` refuses the provider slugs `other` and `none` (`RESERVED_SLUGS`, built from `metrics::OTHER` and `metrics::UNROUTED`): "the slug is reserved: the metrics use `other` and `none` as provider labels". Test in `providers_tests.rs`.
  - **Catalog query hint (security LOW 2).** A malformed query on `GET /admin/v1/catalog` now says "use provider=<slug> or nothing" instead of the shared paging hint, never echoing the value (tested). Other routes keep the paging message.
  - **Rust LOW.** `NewOverrideBody.provider`'s doc: a provider configured with prices, defaulting to `anthropic`.

- **Task 10 done** (2026-11-15): `scripts/live-openai-compatible.sh`, manual, never part of `cargo test`. It starts the compose Postgres, builds the gateway and runs `target/debug/garmr` on spare ports (18080, 18081, 19464; it stops if any is taken) with a config it writes: one `ollama` provider (`openai_chat`, `quirks = ["ollama"]`), `${OLLAMA_MODEL:-llama3.1:latest}` at $0 with `max_output_tokens = 200`, and `garmr-live-not-installed:latest`, which Ollama lacks. Secrets: a throwaway admin token through `GARMR_ADMIN_TOKEN_FILE`, a dummy Anthropic key, `DATABASE_URL` overridable. It checks Ollama has the model first, seeds an org, team, developer, membership, key and a daily $1.00 / 10,000-token budget through the admin API, runs checks 1–8 (below), revokes the key, checks no key or token is in the log and that SIGTERM stops the gateway with 0. With `OPENAI_API_KEY` only, it adds `openai` (`catalog = "openai"`) and sends a plain and a streamed request to `${OPENAI_MODEL:-gpt-6-luna}` (the cheapest in `catalog/openai.toml`: $0.10 / $0.50 per Mtok), checking two `openai` settle rows above $0 and printing the cost; it says at the start whether that pass runs.
  - **Run** (2026-11-15, Ollama 0.40.16, `llama3.1:latest`, no `OPENAI_API_KEY`): PASS in 13 s.
    1. `max_completion_tokens: 5`: 5 completion tokens, `finish_reason: length`, `x-garmr-budget-remaining-tokens` and `x-garmr-request-id` present.
    2. Stream with `include_usage: false`: one usage chunk with `"choices": []` (24 tokens), then `[DONE]`.
    3. No cap: 200 completion tokens.
    4. `GET /garmr/v1/budget`: 9,724 left = 10,000 − 276, the sum of the three `total_tokens`; admin spend 276 tokens, 0 micros.
    5. Ledger: 3 `settle` rows, `provider = ollama`, `amount_micros = 0`, `outcome = completed`, each row's tokens equal to its response's `total_tokens` (matched by request ID), `usage_detail.configured_free = true`.
    6. Metrics: `garmr_requests_total{model="llama3.1:latest",provider="ollama",status="200",…} 3`; no `model="other"` for Ollama.
    7. `n: 128, max_tokens: 200`: 403 `insufficient_quota`, `x-should-retry: false`; an unknown model and `claude-haiku-5-5`: 404 `model_not_found`; `MAX_TOKENS`: 400, `param: max_tokens`; a bad key: 401 `invalid_api_key`.
    8. The not-installed model: 404 `upstream_error`, "the upstream provider returned an error", none of Ollama's text.
    - Revoked key: 401 a second later. No keys or tokens in the log; clean stop.
  - **No Garmr issue found.** One script fix during the run: macOS's bash 3.2 brace-expands a JSON body written inline inside a nested `"$( … "{a,b}" … )"`, splitting it into two curl calls (400 from the admin API). Every body now goes in a variable first. `smoke-test.sh` has the same pattern on its `POST /orgs` line, so under `/bin/bash` 3.2 it would fail there too (not changed here).
  - `shellcheck` is not installed on this machine, so it was not run; `bash -n` passes.

- **Task 8b done** (2026-11-15; the reviews follow): `unlisted_models = "refuse" | "forward"` (decided by the maintainer, 2026-11-15; see Decisions, 7).
  - **Config** (`config/providers.rs`, tests in `config/unlisted_tests.rs`): optional on `[[providers]]`, default `refuse` (`provider::UnlistedModels`). At most one provider may set `forward`: a second is refused naming the first ("unlisted_models = "forward" is already set on providers[0] (openai); only one provider may take unlisted models"). Any value on the `anthropic` entry is refused ("unlisted_models is for openai_chat providers; an unknown Claude model follows the org's on_unknown_model"). A config-priced provider needs `default_model` to forward.
  - **Routing** (`provider/registry.rs`, tests in `provider/forward_tests.rs`): `route(OpenAiChat, model)` tries the listed names first (unchanged), then `Providers::forward()`, only for a name that is a valid exact label (`is_exact_name`: the `exact_label` rule, not `invalid`), so an empty, malformed or over-long name is still a 404 even if a caller skipped `RequestedModel::exact`. A Claude-looking name is routed like any other unlisted name (documented). The registry refuses what the config refuses (two forwarders; config-priced with no `default_model`).
  - **Admission** (`budget::AdmitFacts::cost`): an OpenAI Chat model the book can't price (only a forwarded name gets there) is `Costed { unpriced: true, amount: $0 }` with the estimate unchanged: input bytes ÷ 3 (the context window for external input), output the cap, else the catalog's largest `max_output`, × `n` (the existing unlisted path of `cost_chat`, checked by test). `Admission::unpriced` carries it. Every gate takes it from `cost`: `PgBudgetGate` (strict holds the tokens and $0, so a token budget can refuse it and a dollar budget never moves; one already used up still refuses, as `Check::exceeds` treats any used-up budget), `AllowAll`, `FakeGate`, the outage path. `on_unknown_model = "block"` refuses it as before (`!model_listed`, before anything is held): 403 `model_not_priced`. Unknown Claude models keep their dearest-rate reservation.
  - **Settlement** (`budget::settle`, tests in `settle_unpriced_tests.rs`): an unpriced ticket, complete and certain, whose response nothing prices settles at the real tokens, $0, `completed`, flagged `unpriced` (plus the reason when it isn't the unknown model itself, e.g. `audio_tokens`); otherwise the fallback counts the larger of the estimated and known tokens at $0, flagged `unpriced` and `counted_estimate`. A response naming a priced model (an alias) is priced as usual (flagged `exceeded_estimate`). Never sent or an upstream error: 0 tokens, no `unpriced` flag (nothing to back-price). `PriceNotes::unpriced` (set only by settlement; `pricing::UNPRICED_FLAG`) puts the flag in `flags()` and `"unpriced": true` in `usage_detail` (`store::detail`, both writers). The requested and response models are already the `requested_model` and `response_model` columns, so they are not duplicated.
  - **Ledger row** (`tests/settle_pg/unpriced.rs`): reserve `amount_micros = 0`, `tokens` = the estimate; settle `amount_micros = 0`, `tokens` = real, `outcome = completed`, `flags = {unpriced}`, `provider = openai`, both model columns, `usage_detail = {"reasoning_tokens":0,"audio_input_tokens":0,"audio_output_tokens":0,"service_tier":"default","unpriced":true}`; the membership's counter `(0, real tokens)`.
  - **Metrics**: unchanged code: a forwarded name is no provider's listed model, so `model="other"` under the forwarding provider, spend 0, real tokens (tested in `tests/chat_unlisted.rs`).
  - **Body rewrite: decision.** A config-priced provider can forward only with a `default_model` (refused at load otherwise), so the cap rewrite always has a maximum: the default's `max_output_tokens`. The alternative, sending without a clamp and relying on the token hold, was rejected: Ollama generates without limit by default, so the real usage could pass the hold by any amount. The runtime `UnknownMaximum` 500 stays as the backstop. A hosted provider's body is unchanged.
  - **`default_model` on the forwarding provider** prices the forwarded model (the requested name is unlisted, so `model_for_response` takes the default), and caps it; such a request is priced like any other (`model_listed`, since `Catalog::lists` counts the default), so `on_unknown_model` doesn't apply. `default_model` on any other provider still routes nothing.
  - **Tests**: config (default `refuse`, explicit `refuse`, one `forward`, two refused, `anthropic` refused either way, config-priced without default refused, with default allowed, unknown value); routing (listed unchanged, unlisted and Claude-looking forwarded, none without a forwarder, invalid/empty/over-long never forwarded, registry refusals); admission cost (unpriced $0 with the catalog's largest output × `n`, a capped one, listed unchanged, unknown Claude still dearest); settlement (6); `usage_detail`; Postgres (`settle_pg/unpriced.rs`: the row and counters, `block` holding nothing, a token budget refusing under strict, a one-micro-dollar budget not stopping it); integration against a fake OpenAI (`tests/chat_unlisted.rs`: forwarded and settled at $0 with the body unchanged and the budget headers, 404 without a forwarder, 403 `model_not_priced` never sent, an uncertain stream at the token estimate, a forwarding vLLM's `default_model` pricing and capping, metrics labels).
  - **Live script**: with `OPENAI_API_KEY`, after the OpenAI pass the script restarts the gateway with `unlisted_models = "forward"` on `openai` (so the earlier 404 checks never reach OpenAI) and sends one request to `${OPENAI_UNLISTED_MODEL:-gpt-5.4-nano}` with `max_completion_tokens: 16`, checking a 200 and a settle row with the response's `total_tokens`, $0, `completed`, `unpriced` and `usage_detail.unpriced`. Not run against OpenAI here.
  - **Validation**: fmt, clippy (`-D warnings`), `cargo doc` (`-D warnings`) and `cargo deny` clean; 1056 passed, 5 ignored (1023 before); line coverage 96.90%; `scripts/live-openai-compatible.sh` without `OPENAI_API_KEY`: PASS in 23 s against Ollama 0.40.16.

- **Task 8b review fixes** (security: one HIGH, one MEDIUM, LOW 4; Rust: one MEDIUM, LOWs 1–3):
  - **Dated snapshots (security HIGH).** A client could send `gpt-6-astra-2026-11-01`: unlisted, so forwarded and held at $0, and settled at $0 if the response named the snapshot or no model, though OpenAI bills Astra's rate. Now `model_name::dated_base` (`<base>-YYYY-MM-DD`, a real calendar date; any other suffix such as `-pro` is not one) resolves to the listed base model in a hosted (catalog-priced) book: `ChatPrices::listed`, so `lists`, the limits, the reservation and `model_for_response` all see the listed model; and in routing (`Providers::route_chat`, only to a catalog-priced provider; a configured model has no snapshots). It routes as listed whether or not a provider forwards, under `refuse` too (before, a 404). The exact name stays the label and the upstream model. Tests: `model_name` (valid and invalid dates), `pricing/snapshot_tests.rs`, routing, and `tests/chat_unlisted.rs` (JSON and SSE priced above $0, a missing response model counted at Astra's estimate, `gpt-6-astra-pro` still forwarded unpriced).
  - **Forwarded, not `!model_listed` (Rust MEDIUM).** Routing returns `Routed { provider, forwarded }` (`forwarded` only when no provider lists the name or its snapshot base); `Exchange::admit` passes it into `AdmitRequest::forwarded`, and `AdmitRequest::cost` (now what every gate calls) sets `unpriced` only for a forwarded request the book can't price. `AdmitFacts::cost` is back to the dearest-rate reservation for every unlisted model. Test: Luna before its catalog entry's `effective_from`, not forwarded, is reserved above $0.
  - **The dollar-budget gap (security MEDIUM).** A startup warning names the forwarding provider and says its unpriced models count against token budgets only, pointing to `docs/operations.md`. New counter `garmr_unpriced_requests_total{provider}` (a bounded provider label), counted by `MetricsSink` when a settlement is `unpriced`; documented. **Deferred to milestone 13 (considered):** refusing forwarded requests from identities with dollar budgets only.
  - **Every $0 unpriced settle is flagged (security LOW 4, Rust LOW 2).** `settle::flag_unpriced` runs on the completed and fallback paths: on an unpriced ticket, any $0 settlement with tokens gets the `unpriced` flag and note (test: a cut-short alias reporting no tokens).
  - **No `exceeded_estimate` on an unpriced ticket (Rust LOW 1).** A $0 estimate makes it noise; no extra flag was needed (the requested and response model columns show the alias).
  - **README (Rust LOW 3).** "Not there yet" now says a dollar-only budget doesn't cap forwarded models until milestone 13.
  - **Validation**: fmt, clippy (`-D warnings`), `cargo doc` (`-D warnings`) and `cargo deny` clean; 1069 passed, 5 ignored; line coverage 96.91%; the live script without `OPENAI_API_KEY`: PASS in 19 s.

- **Task 11 done** (2026-11-15; docs only, no `.rs` files changed).
  - **`docs/operations.md`**: a new "Providers" section before "Models no provider lists": every field, OpenAI, Ollama and vLLM examples, quirks, provider keys, cleartext, self-hosted pricing, the upstream error-body rule, the metrics labels and the dashboard change, and the live check. The forwarding section stays the one full rule set; the README and usage accounting link to it.
  - **`docs/clients.md`**: "OpenAI SDK clients" (base URL with `/v1`, Python and curl, a streaming note on the empty-`choices` usage chunk, and a per-route error table). The Anthropic error bullets say they apply to `/v1/messages`. "What doesn't work yet" rewritten.
  - **`docs/usage-accounting.md`**: the pipeline diagram names both formats' meters. The settlement row for a forwarded model links to its section instead of restating it.
  - **`docs/architecture.md`**: system context shows the providers; the boundary table covers both routes and each provider's key; class diagram fields match `provider/` (`Upstream.auth`, `Provider`'s default model, prices and unlisted policy, `Providers.forward`); the `anthropic` module's edges.
  - **`docs/request-flow.md`** (the Anthropic participant names section 8's provider), **`docs/data-model.md`** (a stale "settle steps arrive in Task 10" sentence), **`docs/README.md`** (milestone 4).
  - **`README.md`**: status line; OpenAI setup points to the provider guide; the config table gets `[[providers]]` and the metrics paragraph moves out of the middle of the table; the env table gets provider keys; the usage record gets `provider` and provider-neutral wording (OpenAI's tier is in the ledger); security notes say each provider's key and cleartext rule; the API surface chat row is corrected and all 31 admin routes are listed (checked against `admin_api::table`); "Not there yet" drops the done or inaccurate bullets and adds translation, the launch set, the OpenAI pricing gaps, the bytes ÷ 3 limit and the Ollama cap; the roadmap has 4 nearly done, 5 as translation and 13 as back-pricing; the live-script paragraph covers the OpenAI and forwarded passes.
  - **`config/gateway.example.toml`**: OpenAI and vLLM examples beside Ollama, as field lists after a blank line. They are not a second `# [[providers]]` block: `tests/example_config.rs` uncomments every `# ` line after that exact line, so a second block would be parsed into the same run and fail its one-provider assertion. Its test passes.
  - **`CLAUDE.md`**: `lib` and `main` rows added (they were missing); the accounting sentence (`provider::anthropic` imports `usage`, `model_name` and the shared helpers; `provider` sits outside the chain); the provider-neutral bullet (two wire formats, the trait question closed); `cost.rs` and `chat_view.rs` in the pricing row; the `error` row.
  - **PRD**: milestone 4's row (outcome text matches what shipped; still `in-progress` until Task 12), and the footer status.
  - **Validation**: `cargo test` 1069 passed, 5 ignored (the example-config and OpenAPI route-table tests included); `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps` clean; every relative link and anchor in the edited Markdown resolves.
  - **Not verified here**: the Mermaid diagrams don't render on this machine (no Mermaid CLI; a cached `mermaid` package needs a DOM to parse). They were checked by reading them against the code.

### Live check against vLLM (2026-11-15)

The maintainer installed vLLM (`localhost:8000`). `scripts/live-openai-compatible.sh` gained `PROVIDER=ollama|vllm|all` (default `ollama`, unchanged), `VLLM_URL` (default `http://127.0.0.1:8000`), `VLLM_MODEL` (default the first id from `GET /v1/models`) and `VLLM_API_KEY` (only then `api_key_env = "VLLM_API_KEY"`, sent as a Bearer key, kept out of argv and checked absent from the log). The vLLM preflight reads `/version` and `/v1/models`; the config entry is slug `vllm`, `openai_chat`, `${VLLM_URL}/v1`, no `quirks`, `"0"` rates, `context_window` from `max_model_len`, `max_output_tokens = 200`, plus the same not-installed model. `all` runs vLLM, then Ollama (the OpenAI pass, if any, with Ollama only).

**Probes without Garmr** (the caller's): `max_tokens` and `max_completion_tokens` both honoured; no usage in a stream without `stream_options`, a final `choices: []` usage chunk with it; a request that isn't streamed but carries `stream_options` is **400**; `n: 2` returns two choices with `completion_tokens` summed across them; `prompt_tokens_details` and `completion_tokens_details` are `null`; with no cap the 0.5B model stops by itself (60 tokens); an unknown model's 404 says "The model `…` does not exist. Valid aliases: <every served model>" (`NotFoundError`). `ignore_eos: true` with `max_tokens: 200` gives exactly 200, `length`.

**Run** against vLLM 0.33.0 (Apple Silicon MLX backend, `vllm-metal`), `mlx-community/Qwen2.5-0.5B-Instruct-4bit`, `max_model_len` 32768, no `OPENAI_API_KEY`: PASS in 6 s (also with a dummy `VLLM_API_KEY`: PASS). Every check:

- `max_completion_tokens: 5` stopped at 5 tokens (`finish_reason: length`), sent as `max_tokens`; budget and request ID headers present.
- A stream sent with `include_usage: false` ended with the single usage chunk (`choices: []`) and `[DONE]`.
- No cap: with `ignore_eos: true` (a vLLM sampling field Garmr passes through) the model can't stop early, and without a cap vLLM would generate up to its context. It stopped at exactly 200 tokens, `length`: the request arrived with `max_tokens = 200`. The upstream body isn't visible to the script; this is the exact proof instead.
- vLLM only: `"stream": false` got 200 with usage, so the rewrite added no `stream_options`. `n: 2, max_tokens: 3` got 2 choices and 6 completion tokens, and the ledger row holds the response's `total_tokens`.
- `GET /garmr/v1/budget` and admin spend both counted the five requests' 423 tokens at $0.
- Five settle rows: `provider = vllm`, $0, `completed`, `configured_free`, tokens as reported. Garmr parsed the `null` details fields without complaint.
- Metrics: `garmr_requests_total{model="mlx-community/Qwen2.5-0.5B-Instruct-4bit",provider="vllm",status="200",…} 5`, with no `model="other"`.
- Refusals: too big for the budget 403 `insufficient_quota` with `x-should-retry: false`; an unknown and a Claude model 404 `model_not_found`; `MAX_TOKENS` 400 `param: max_tokens`; a bad key 401 `invalid_api_key`.
- The configured model vLLM lacks: 404 `upstream_error` with Garmr's fixed body; none of "not found", `NotFoundError`, "does not exist", "Valid aliases" or the served model's id reached the client.
- Revoked key 401 a second later; no key or token in the log; SIGTERM exit 0.
- Ollama (`PROVIDER=ollama`, the default, Ollama 0.40.16): PASS, unchanged (273 tokens, three settle rows).

**Found (not a Garmr bug):** in the first `all` run (Ollama first), vLLM answered the first request with 500 and exited: `RuntimeError: [METAL] Command buffer execution failed: Insufficient Memory (kIOGPUCommandBufferCallbackErrorOutOfMemory)`. Ollama kept `llama3.1:latest` in GPU memory for five minutes after its run (22 GB at a 131072 context). Garmr passed the 500 on as `upstream_error`, `server_error`, as designed. The script now runs vLLM first under `all`, and the vLLM preflight warns when Ollama holds a model (`ollama stop <model>`). Documented in `docs/operations.md`.

### Task 12: milestone-wide review (2026-11-15)

The Rust and security reviews of the whole milestone found nothing CRITICAL or HIGH. Fixed, tests first:

- **URL schemes in Ollama names (security MEDIUM, from the review of these fixes).** Ollama 0.40.16 also ignores a leading `<scheme>://`: `https://registry.ollama.ai/library/llama3.1`, `HTTP://…:latest` and even `ftp://…` were served as `llama3.1:latest`, verified live. `NameMatch::Ollama` now strips any scheme (a letter, then letters, digits, `+`, `-` or `.`) before the registry and library prefixes. Over-matching is the safe side: `https://llama3.1`, which Ollama refuses, is priced as the listed model and fails upstream at $0. The tests cover all three spellings, in routing and in pricing.
- **Ollama aliases (security MEDIUM 1).** Verified live by the maintainer on Ollama 0.40.16: `llama3.1`, `LLAMA3.1:latest`, `Llama3.1`, `library/llama3.1:latest` and `registry.ollama.ai/library/llama3.1:latest` all serve the same model as `llama3.1:latest`, and Ollama echoes the requested name. On a config-priced provider with `unlisted_models = "forward"` and a cheap `default_model`, a client got a listed model at the default's rates and cap.
  - `model_name::NameMatch { Exact, Ollama }`, with one canonical-key function (`key`, `same`): ASCII lowercase; a leading `registry.ollama.ai/`, then `library/`, stripped (only when something is left); `:latest` added when the last path segment has no tag, so a registry port is not a tag. It sits in `model_name`, a leaf both `pricing` and `provider` already use.
  - `Quirks::ollama_max_tokens` is renamed `ollama_names`, with `Quirks::name_match()`. The config key is still `quirks = ["ollama"]`.
  - Pricing: `ChatPrices` carries its `NameMatch` (`Catalog::configured` takes it; hosted catalogs are `Exact`). `ChatPrices::listed` compares keys, so the reservation, `limits`, `lists`, and settlement through `model_for_response` (the requested and the response model) all see the listed model. `check_unique_ids` refuses two listed names that are one Ollama model ("two listed names are the same model").
  - Routing: `Providers` keeps an `ollama` map (key → provider) for quirked providers; `route_chat` tries exact, then dated snapshot, then the Ollama key, then forwarding, all after the exact-name check. Two quirked providers listing the same key are refused ("a model belongs to another provider"). An exact name on another provider wins.
  - The cap: `Provider::model` and `max_output` match the same way, so the rewrite caps an alias at the listed model's `max_output_tokens`.
  - The exact requested name stays the label and goes upstream unchanged (the rewrite never touches `model`).
  - Startup: `Provider::default_undercuts_listed` (forwarding, config-priced, a default cheaper on input or output than any listed model); `main` logs a `warn!` saying misspellings of listed models would be charged the default.
  - **vLLM probe** (vLLM 0.33.0, `mlx-community/Qwen2.5-0.5B-Instruct-4bit`, `max_tokens: 1`, free): the exact name 200; `MLX-COMMUNITY/qwen2.5-0.5b-instruct-4bit`, `mlx-community/qwen2.5-0.5b-instruct-4bit`, `Qwen2.5-0.5B-Instruct-4bit`, `…:latest`, `hf.co/…`, a leading space and a trailing `/` all 404. **vLLM matches exactly**, so it gets no rule (`NameMatch::Exact`, documented).
  - Tests: `model_name` (every alias shares one key; tags, namespaces, other hosts and ports stay apart; exact keys), `pricing/ollama_tests.rs` (each alias priced, reserved and limited as the listed model, echoed or not; a different name takes the default; exact matching leaves aliases to the default; two names for one model refused), `provider/ollama_tests.rs` (each alias routes, not forwarded, with the listed cap, `Provider::model` and the price book's model agreeing; a different name still forwarded at the default's cap; no quirk, exact; an exact name elsewhere wins; two quirked providers refused; the startup-warning condition, and not for a default as dear as every listed model or a provider that doesn't forward). The registry test that expected `LLAMA3.1:latest` to route nowhere now expects Ollama.
  - **Decision:** the metrics model label stays the exact listed name only, so an alias is `model="other"` under its provider (accepted: bounded, and the ledger has the exact name).
- **Hosted forwards held in dollars (security MEDIUM 2).** A forwarded request on a catalog-priced provider was held at $0, though settlement prices it when the response names a listed model or a dated snapshot, so a strict dollar budget wasn't enforced at admission. `AdmitRequest::cost` no longer zeroes the amount: `Costed::amount` is the dearest-reachable-rate reservation (the book's `reservation(None, …)` for a name it doesn't list), which a strict hold takes with the tokens. New `Costed::estimated_cost()` is $0 for an unpriced request, and every gate (`PgBudgetGate`, `AllowAll`, `FakeGate`) puts that in `Admission::estimated_cost`, so settlement is unchanged: priced if the response prices, else $0 flagged `unpriced`, and `final − held` releases the dollar hold. Config-priced forwarders still price by `default_model` (never unpriced). Tests: unit (the hold equals the unforwarded reservation, counted at $0), `settle_pg/unpriced.rs` (the reserve row and counters hold dollars, the $0 settle releases them; a one-micro-dollar budget now refuses it, replacing the test that it didn't; a response naming `gpt-6-luna` settles at Luna's price, $0.0006, unflagged), `tests/chat_unlisted.rs` (the ticket holds dollars, `estimated_cost` $0). Docs: README, `docs/operations.md`, `docs/usage-accounting.md`, the example config and the startup warning say a dollar budget gates each such request but doesn't accumulate its spend until back-priced.
- **Content type (security LOW 5).** `/v1/chat/completions` always sends `content-type: application/json` upstream and never forwards the client's (`openai::headers`): the facts parse the body as JSON whatever it is labelled. `/v1/messages` still forwards the client's `content-type` (unchanged). Tests: unit (text/plain, two values, none → one `application/json`) and integration (a `text/plain` client).
- **Docs only (security LOW 3, 4).** `docs/operations.md` gains "Fields Garmr doesn't read" (unknown top-level fields pass through to self-hosted servers; vLLM's `best_of` or beam search can multiply compute while usage counts returned tokens; accepted for self-hosted) and a note that hosted error bodies (an OpenAI `429`) can name the operator's organisation.
- **`/v1/messages` large bodies (Rust MEDIUM 1). Accepted change to `/v1/messages`:** bodies over 1 MiB on `/v1/messages` share the 8-permit `LargeBodies` pool (wait 1 s, then a retryable 503), where milestone 3 spawned one unbounded blocking task each. It bounds memory under a flood. The README's "Large bodies" bullet says so.
- **`pricing` ↔ `provider` cycle (Rust MEDIUM 2).** Documented beside the `config` ↔ `provider` one in CLAUDE.md and `docs/architecture.md` (diagram edge added). **Decision: not moved** into a leaf module: `WireFormat` carries its endpoint path and default stream-usage mode, provider concerns, and moving it and `is_valid` would only relocate the edge.
- **File sizes (Rust MEDIUM 3).** `pricing/chat.rs` (794) split first: the catalog file format (`from_toml`, the raw serde types and their validation) moved to `pricing/chat_file.rs` (221); `chat.rs` is 616 with the new rules. `provider/registry.rs` would have reached 873, so its tests moved to `registry_tests.rs` (547 left). `provider/openai/facts.rs` is unchanged at 725.
- **Rust LOW 1.** `Provider::passes_upstream_error_bodies`' doc is plain rationale.
- **Rust LOW 2.** `Catalog::lists` documents that a `default_model` makes every name listed, so `on_unknown_model = "block"` never applies to such a provider.
- **Rust LOW 3.** CLAUDE.md's `record` row: `/v1/messages` sets `provider = anthropic` before reading the body; `None` before routing is `/v1/chat/completions`.

**Validation** (2026-11-15): fmt, clippy (`-D warnings`), `cargo doc` (`-D warnings`) and `cargo deny` clean; `cargo test` 1086 passed, 5 ignored (1069 before; the loose `settle_pg` tests didn't flake); line coverage 96.91%; `scripts/check-diagrams.sh` 28 of 28 render; `PROVIDER=all scripts/live-openai-compatible.sh` without `OPENAI_API_KEY`: vLLM 0.33.0 PASS in 20 s, Ollama PASS in 14 s (275 tokens, three settle rows), and vLLM still up afterwards. The Anthropic smoke test (`scripts/smoke-test.sh`, paid) was not run.

### Anthropic smoke test (2026-11-15, run by the maintainer)

`scripts/smoke-test.sh` against the real Anthropic API (`claude-haiku-5-5`) passed every check:
- the non-streamed and streamed requests (200; 8 events);
- `x-garmr-budget-remaining-usd: 0.999983`;
- a reserve and a settle for both, 18 micro-USD spent;
- "my budget" at $0.999982;
- 24 metric families (23 before; the new one is `garmr_unpriced_requests_total`);
- a bad key and a revoked key both 401;
- a clean shutdown, 2 usage records, and no keys or tokens in the log.

`/v1/messages` is unchanged after Tasks 2, 3, 8 and 12. Anthropic's response now carries fields added since milestone 3 (`output_tokens_details.thinking_tokens`, `stop_details`, `diagnostics`). They pass through, and metering is unaffected.

### Live check against OpenRouter (2026-11-15)

OpenAI's own API couldn't be tested: the account returns `credit_balance_exhausted`, and GitHub Models was retired on 2026-07-30. So `scripts/live-openai-compatible.sh` gained `PROVIDER=openrouter`, a free hosted OpenAI-format API. It was run with the maintainer's free key against `nvidia/nemotron-3.5-lightning:free`; OpenRouter no longer lists a free gpt-oss model. Garmr treated it as config-priced at $0.

Every check passed against a real hosted service over TLS:
- the cap held (5 tokens or fewer);
- a stream sent with `include_usage: false` ended with one usage chunk, then `[DONE]`;
- with no cap, the request arrived with `max_tokens = 200`;
- budget and spend showed 307 tokens at $0;
- 3 settle rows, `provider = openrouter`, `configured_free`;
- metrics labelled `provider="openrouter"` with the model name;
- every refusal behaved as expected;
- for a model OpenRouter doesn't have, the client got a 400 `upstream_error` with Garmr's fixed body and none of OpenRouter's text;
- the revoked key got a 401, and no key appeared in the log.

The first run failed. Its first request had no budget header, because the script created the budget after the key and sent the request before the budget reached the gateway's snapshot. Garmr was right: no budget applied yet. The script now waits until `GET /garmr/v1/budget` shows the budget, and both OpenRouter and Ollama pass after the change. Still not tested live: OpenAI's own API and price catalog, which wait for account credit.

## Review follow-ups

- **Deferred (Rust LOW 9):** `AppState::new` should take `Upstream` by value, not an `Arc` it unwraps with `unwrap_or_clone`. Do it the next time its test call sites change for another reason.
- **Accepted (Rust LOW 6):** some `pub` items in `provider` (`Provider::quirks`, `catalog`, `model`, `Quirks`, `ModelConfig`) have no caller until Tasks 4–6.
- **Done in Task 8:** `route()` must get the raw requested model name, never `model_name::label()`. `label()` cuts at 128 bytes, so a longer name could match a configured 128-byte name while the full name goes upstream. A name that isn't a valid label should get the 404.
- **Done in Task 8:** `/v1/chat/completions` needs its own request-header allowlist; today's (`anthropic-version`, `anthropic-beta`) is Anthropic's. Written in Task 7 (`provider::openai::headers`); the route must use it.
- **Done in Task 8 (security LOW, Task 2):** remove the placeholder `OpenAiChat` arm in `proxy::messages`. The `Meter::for_response` arm is done in Task 7 (the real meter).
- **Done in Task 8 (Task 7):** take the request ID with `provider::openai::headers::upstream_request_id` and filter with its `upstream_request_headers` and `client_response_headers`.
- **Done in Task 8 (Task 3 reviews, LOW; `AdmitError::NoPriceBook`, `no_price_book`):** a request refused because its provider has no price book (`store/gate.rs` `plan`, `AllowAll`) logs a warning but isn't counted in `outage.refused` or the metrics. Add a refusal reason for it when a second provider is routed.
- **Done in Task 4:** "one provider per model per format" covers catalog models; `main` builds `Catalogs` from the registry.
- **Done in Task 8 (Task 4; it routes nowhere, see Task 8's decisions):** decide how a model no provider lists reaches a provider with `default_model` (today it routes nowhere), and keep "no fallback" true.
- **Done in Task 9 (Task 4):** write `PriceNotes::configured_free` (and the reported tier) to `usage_detail`; give metrics and the admin catalog view every provider's catalog, not just Anthropic's.
- **Done in Task 9 (Task 4 reviews; 422 `rates_not_supported`):** refuse rate overrides for `openai_chat` providers in the admin API (it needs each provider's format); the gateway still ignores older ones, discount included, with a warning once per org and version.
- **Done in Task 9 (security LOW 3):** write `configured_free` to the ledger (`usage_detail`) before a `default_model` $0 ships to users, so a configured zero is distinguishable from a computed one.
- **Done in Task 7 (parser contract, security note):** uncached input = `prompt_tokens` − `cached_tokens` − `cache_write_tokens`, saturating, never underflowing (a contradiction sets `usage_uncertain`); `service_tier` read from the response only, never the request; a reported `fast` read as `priority` (`OpenAiServiceTier::from_wire`).
- **Done in Task 5:** a client-sent `service_tier` is passed through, not refused (see Task 5's decisions).
- **Done in Task 6 (Task 5 review):** the rewrite must never leave an odd-case variant of a field it sets (`STREAM_OPTIONS`, `Include_Usage`, `MAX_TOKENS`) that a case-insensitive upstream could read over the injected one. Task 5's facts already refuse every such spelling with a 400 before admission, so the rewrite may rely on there being none; keep that dependency if either side changes. Closed: `ChatRewrite` is only built from `ChatFacts`, and `apply_now` re-checks the fields it sets (repeat or `is_lookalike` spelling of `stream_options`, `include_usage`, `max_tokens`, `max_completion_tokens` → `RewriteError::NotParsedBody`), with a test that the facts refuse each spelling.
- **Done in Task 8 (Task 6 review, security LOW 4):** the rewritten body changes length: the proxy must set `Content-Length` from the body it sends and never forward the client's.
- **Later (Task 6 review, security LOW 3):** re-check that Ollama's native `num_predict` (top-level or in `options`) still doesn't override `max_tokens` on each Ollama upgrade, and confirm the same for any llama.cpp-style provider (`n_predict`) before enabling one.
- **Done in Task 8 (Task 6; `UnknownMaximum` is refused before admission, see its decisions):** call `ChatRewrite::for_provider(&facts, provider)` after admission and `apply(&body).await`; map `RewriteError::UnknownMaximum` (a routed Ollama model with no `max_output_tokens`: config gap) and `NotParsedBody`/`Internal` to a 500-class error that releases the hold, never to a 400 with body text.
- **Known limit (Task 5 review, security LOW 4):** bytes ÷ 3 can under-count dense input (CJK, base64 inside text). Accepted for now: the clamp to the context window bounds it, and settlement charges the real usage (only strict mode's overshoot widens). Revisit with a per-script estimate if overshoot shows up.
- **Done in Task 8 (Task 5):** route by `ChatFacts::model.exact` (never `label`), parse with `proxy::read_facts(&body, ChatFacts::parse)`, and render `ChatFactsError` with its `param()` in OpenAI's error shape.
- **Deferred (Task 9 security LOW 1):** the seed file and the admin service (`admin::create_price_override`) still accept rate overrides for OpenAI Chat providers; only the admin API refuses them. The snapshot ignores such rows with a warning, which is conservative: the full catalog price applies and spend is never undercounted. Refuse them at seed apply once the seed can see the configured catalogs.
- **Later (Task 4):** the 10% regional-processing uplift isn't in the response; a per-provider multiplier for regional base URLs (Risks table).
- **Done in Task 12 (security MEDIUM 1):** Ollama aliases of a listed model route, price and cap as that model (`NameMatch::Ollama`); vLLM matches exactly (probed). A startup warning names a forwarding provider whose default undercuts a listed model.
- **Done in Task 12 (security MEDIUM 2):** a hosted forward is held at the dearest reachable rates; it still settles at $0 `unpriced` until milestone 13.
- **Done in Task 12 (security LOW 5):** `content-type: application/json` always, on `/v1/chat/completions` only.
- **Done in Task 12 (security LOW 3, 4; docs):** pass-through extras on self-hosted servers, and hosted error bodies naming the operator's organisation.
- **Accepted in Task 12 (Rust MEDIUM 1):** `/v1/messages` large bodies share the 8-permit pool (a change from milestone 3, to bound memory).
- **Accepted in Task 12 (Rust MEDIUM 2):** the `pricing` ↔ `provider` import cycle, documented; not moved to a leaf.
- **Done in Task 12 (Rust MEDIUM 3, LOW 1–3):** the `chat.rs` split (and `registry.rs`'s tests moved out), the comment, the `lists` doc, the `record` row.
- **Accepted (Task 12):** an Ollama alias is `model="other"` in the metrics (the ledger keeps the exact name).
- **Still open (Task 8b, unchanged):** back-pricing unpriced settles, and refusing forwarded requests from dollar-only identities, are milestone 13.

## Patterns to Mirror

| Category | Source | Pattern |
|---|---|---|
| Streaming body facts | `src/provider/anthropic/facts.rs` `RequestFacts::parse` | One serde pass keeping no values; repeated fields are 400s |
| Incremental SSE usage | `src/provider/anthropic/sse.rs` | Monotonic counts; an `error` event or a missing end means uncertain |
| Header allowlists | `src/proxy.rs:54-72` | Allowlists both ways; Garmr headers added after the upstream filter |
| Status mapping | `src/proxy.rs:360-370` | An upstream 401/403 becomes 502 (it means the operator key is wrong) |
| Catalog validation | `src/pricing/catalog.rs:259-380` | Validate at load; refuse what can't be priced; numbers from the pricing page |
| Secrets from env | `src/config.rs` `secret()` and `optional_secret()` | `<NAME>_FILE`, trimmed, `Secret` with redacted `Debug` |
| Retry and budget headers | `src/error.rs` `retry_headers`, `src/budget/headers.rs` | Same headers on the new endpoint |
| Fake upstreams | `tests/budget_headers.rs` (wiremock), `tests/common` `scripted_upstream` | No real API in tests |

## Files to Change

| File | Action | Why |
|---|---|---|
| `src/provider.rs` → `src/provider/mod.rs` | UPDATE | `WireFormat`, `Provider`, `Providers`, `UpstreamAuth`, `Quirks` |
| `src/provider/anthropic/*` | CREATE (moved) | Today's facts, usage, SSE and allowlists, unchanged |
| `src/provider/openai/{facts,rewrite,usage,sse,headers,error}.rs` | CREATE | The OpenAI Chat edge |
| `src/usage/mod.rs` | UPDATE | Common `Usage` plus `UsageDetail` |
| `src/pricing/{mod,catalog}.rs`, `catalog/openai.toml` | UPDATE/CREATE | Per-provider catalogs; tiers and long context; self-hosted rates from config |
| `src/budget/{estimate,rules}.rs`, `src/store/{rules,snapshot}.rs` | UPDATE | Estimates by format; price books by provider |
| `src/proxy.rs`, `src/lib.rs` | UPDATE | Shared core; `/v1/chat/completions`; `AppState.providers` |
| `src/error.rs`, `src/auth.rs` | UPDATE | OpenAI error shape by route |
| `src/record.rs`, `src/store/ledger.rs`, `src/metrics/{registry,sink}.rs` | UPDATE | `provider` on records; `usage_detail`; a `provider` label |
| `src/config.rs`, `src/config_tests.rs`, `src/main.rs` | UPDATE | `[[providers]]`; `[upstream]` alias |
| `tests/openai_*.rs`, `tests/common/openai.rs` | CREATE | Fake OpenAI (JSON and scripted SSE), routing, budgets, errors |
| `scripts/live-openai-compatible.sh` | CREATE | Manual live check: Ollama or vLLM (local, free) and OpenAI (needs a key) |
| `docs/*`, `README.md`, `CLAUDE.md`, PRD | UPDATE | Providers, the new endpoint, quirks, pricing, gaps |

## Tasks

Each task is test-first (RED, then GREEN) with Arrange-Act-Assert tests. 🔒 marks a task that also gets the `security-reviewer` pass. Tasks 1 to 3 are refactors with **no behaviour change**: the whole suite must stay green before and after, untouched except for paths.

### Task 1: The provider registry and `[[providers]]` config 🔒
- **Action**: `Provider` and `Providers`; the `[[providers]]` config with `[upstream]` as the `anthropic` alias; per-provider key env vars (`Secret`, `*_FILE`); slug and model uniqueness; cleartext allowed only on loopback (reuse `is_cleartext_remote`). `AppState` holds `Arc<Providers>`, and the Anthropic path looks up `anthropic`.
- **Mirror**: `config` `[admin]` and `[metrics]`; `proxy::Upstream`.
- **Validate**: config tests (alias, duplicate slug, duplicate model, bad slug, missing key env, remote cleartext refused, unknown field); the full suite unchanged.

### Task 2: Move the Anthropic edge under `provider/anthropic` (refactor)
- **Action**: move facts, usage parsing, allowlists and URL building there. The proxy core dispatches on `WireFormat` with one arm.
- **Validate**: the full suite unchanged; `cargo doc` links fixed; CLAUDE.md module map updated.

### Task 3: Common usage and per-provider price books (refactor)
- **Action**: `Usage` plus `UsageDetail::Anthropic`. `PriceBook` per provider; `OrgRules` maps price books by provider; the snapshot loads all providers' overrides; `Admission` carries the provider's book.
- **Validate**: the full suite unchanged; Postgres tests that overrides of two providers load into separate books.

### Task 4: The OpenAI catalog and self-hosted prices
- **Action**:
  - Write `catalog/openai.toml` from <https://developers.openai.com/api/docs/pricing.md> on the day, never from memory, with its date. Each model has input, cached input, 30m cache write, output, max output tokens and context window. Tier multipliers are keyed by the reported `service_tier` (flex = 0.5×, priority/fast per model), plus a long-context threshold and multipliers. The launch set covers the current main models only.
  - Catalog validation for this shape: rates above $0, cache read ≤ input ≤ cache write.
  - Self-hosted per-model and default rates in config, where explicit `"0"` is allowed. A `configured_free` flag reaches the ledger's `usage_detail`.
- **Validate**: catalog unit tests (bad order, $0 refused in a hosted catalog, unknown tier); pricing tests for each tier, long context, cache write, reasoning (inside `completion_tokens`), an unknown tier priced at the dearest and flagged; self-hosted $0 and non-zero; the reservation at the dearest rates.

### Task 5: OpenAI request facts and the estimate 🔒
- **Action**: `provider::openai::facts`: the cap precedence, `n`, stream and `stream_options`, tool types (function tools are client-side and add no rounds), external-input parts, and the refusals in the request flow above. `estimate` by format.
- **Mirror**: `provider::anthropic::facts`.
- **Validate**: unit tests for each field and refusal; repeated `model` or `max_tokens` gives 400; `n` multiplies the reserved output; no cap reserves the model's maximum output; an image part reserves the context window; a body that isn't JSON gives 400 in OpenAI's shape.

### Task 6: The body rewrite 🔒
- **Action**: `rewrite.rs` parses the body once (on a blocking thread when it's large, as `read_facts` does) and changes only:
  - `stream_options.include_usage = true` when `stream` is true and the provider's `stream_usage = "inject"`;
  - for the `ollama` quirk (since the Task 6 review: every provider priced in its config), `max_tokens` = the client's cap, else the configured maximum, and `max_completion_tokens` removed.

  Everything else is passed through as parsed. `stream_options` is never added to a non-streamed request (vLLM rejects that with 400).
- **Validate**: property-style tests that every other field survives unchanged; `include_usage: false` from the client becomes `true`; a non-streamed request gets no `stream_options`; the Ollama cap is set and `max_completion_tokens` removed; the body size limit still applies first.

### Task 7: OpenAI response metering 🔒
- **Action**:
  - JSON: `usage.prompt_tokens`, `completion_tokens`, `prompt_tokens_details.{cached_tokens, cache_write_tokens, audio_tokens}`, `completion_tokens_details.{reasoning_tokens, audio_tokens}`, plus `model` and `service_tier`. Input uncached = prompt − cached − cache write. Reasoning is inside `completion_tokens` for these providers: never add it twice.
  - SSE: take the last non-null top-level `usage` before `[DONE]`. An `error` data event after a 200, a missing usage chunk, or a stream cut short is `usage_uncertain`. The request ID comes from `x-request-id`.
  - Non-zero audio tokens are Unpriced, flagged and never $0.
- **Mirror**: `provider/anthropic/sse.rs` and `parse.rs`, `metering.rs`.
- **Validate**: unit tests on captured shapes (OpenAI's documented examples and the live Ollama stream above); a stream without a usage chunk is uncertain; a cut-off stream is uncertain; usage split across chunks takes only the last; a cached subset is priced at the cached rate; an error event mid-stream is handled.

### Task 8: `POST /v1/chat/completions` 🔒
- **Action**:
  - The route, with errors in OpenAI's shape (`{"error":{"message","type","param","code"}}`), keeping the retry headers. Auth failures on this route come back in OpenAI's shape too.
  - Admission, the budget headers and the recorder as on `/v1/messages`.
  - Provider auth: Bearer, or none for self-hosted.
  - Header allowlists. Upstream 401/403 becomes 502.
  - `UsageRecord.provider`.
- **Validate**: integration tests against a fake OpenAI: a 200 JSON response metered; a stream metered and the usage chunk passed through; budget refusal gets 403 in OpenAI's shape with `x-should-retry: false`; an unknown model gets 404 `model_not_found`; a Claude model on this route gets 404 (translation is milestone 5); a client `OpenAI-Organization` header is not forwarded; an upstream `x-garmr-*` header is dropped; the operator key never appears in a log or the response.

### Task 8b: Models no provider lists (`unlisted_models`) 🔒
- **Action**: `unlisted_models = "refuse" | "forward"` on `openai_chat` providers (default `refuse`; at most one `forward`; never `anthropic`). Route a valid unlisted name to the forwarding provider. The org's `on_unknown_model = "block"` still refuses what nothing prices. Otherwise hold the token estimate and $0, meter the response, and settle the real tokens at $0, flagged `unpriced` with `usage_detail.unpriced`, for back-pricing in PRD milestone 13. A forwarding provider's `default_model` prices and caps what it forwards.
- **Validate**: config, routing, admission, settlement, `usage_detail`, Postgres and fake-OpenAI tests; the live script's optional OpenAI step.

### Task 9: Ledger, records and metrics
- **Action**: the ledger writes `provider` and the OpenAI `usage_detail`. Metrics get a `provider` label on requests, spend and tokens, bounded by config. The model label is bounded by that provider's catalog or config, else `other`. The admin spend views are unchanged (spend is provider-neutral).
- **Validate**: a Postgres test that an OpenAI settle row has the provider and detail; metrics tests with two providers; the `usage_detail` shape constraint is satisfied.

### Task 10: Live checks (manual)
- **Action**: `scripts/live-openai-compatible.sh` runs the gateway with an Ollama provider pointed at the local Ollama. It checks a normal request, a stream, the budget headers, the ledger, the Ollama cap and a scrape, and is free. With `OPENAI_API_KEY` set, it repeats the run against OpenAI on a small model, at a cost of a few tokens.
- **Validate**: the maintainer runs it; results are recorded here, as the smoke test's were. vLLM is covered by fake-server tests built from its source and docs, and **done** (2026-11-15): live against vLLM 0.33.0 with `PROVIDER=vllm` (see "Live check against vLLM").

### Task 11: Docs
- **Action**:
  - Clients: OpenAI SDK clients point `base_url` at Garmr's `/v1` and use their gateway key.
  - Operations: `[[providers]]`, quirks, self-hosted pricing, keys.
  - Usage accounting: OpenAI usage and pricing rules.
  - Request flow and architecture diagrams.
  - README: API surface, roadmap, known gaps (the launch set only; overrides on OpenAI providers are discount-only).
  - CLAUDE.md: the module map and the provider-neutral rule (the trait question is closed: an enum).
  - PRD rows.
- **Validate**: every route is in the README table; docs mention no provider outside the launch set as supported.

### Task 12: Review and checkpoint
- **Action**: `/rust-review` and `security-reviewer` in parallel. Security focuses on: routing by a client-chosen model name; the body rewrite; per-provider keys and auth headers; cleartext to self-hosted servers; header allowlists; the error shape; metrics labels. Fix CRITICAL and HIGH, and record deferrals here. Then the full validation and the smoke test (Anthropic unchanged).

## Validation

```bash
docker compose up -d --wait postgres
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check
ANTHROPIC_API_KEY=... scripts/smoke-test.sh          # Anthropic unchanged
scripts/live-openai-compatible.sh                    # local Ollama (PROVIDER=vllm or all for vLLM); add OPENAI_API_KEY=... for OpenAI
```

## Risks

| Risk | Likelihood | Mitigation |
|---|---|---|
| A provider's usage is misread and spend is undercounted | Medium | Per-provider parsers from documented shapes and live captures; anything missing or unknown is uncertain or Unpriced, never $0; the reservation is at the dearest rates |
| The client-chosen model routes somewhere unintended | Low | Routes only to configured providers by exact model name; uniqueness checked at load; no fallback; the URL never comes from the request |
| The body rewrite changes something the client relied on | Medium | Rewrites only two fields; tests check every other field survives |
| Tiers or context length the response doesn't fully report (OpenAI project-default Fast, regional hosts +10%) | Medium | The reservation at the dearest rates; the response tier decides the price; a per-provider multiplier for regional hosts; documented |
| Refactors (Tasks 1–3) break the Anthropic path | Medium | No behaviour change, the full suite green before and after, then the smoke test |
| Catalog numbers go stale | High | Dated catalog, from the pricing page only; reconciliation (milestone 6) checks against the provider's own reports |
| Self-hosted servers on cleartext beyond loopback | Low | Refused, as today, unless explicitly allowed |

## Acceptance

- [ ] OpenAI, vLLM and Ollama reachable through `/v1/chat/completions` with budgets, headers, metrics and ledger as for Anthropic
- [ ] Streams always metered: usage forced on; missing usage is uncertain and charged its estimate
- [ ] Ollama cap enforced (verified live)
- [ ] Self-hosted $0 only when configured; hosted catalogs refuse $0; unknown tier or model never $0
- [ ] Anthropic behaviour unchanged (suite and smoke test)
- [ ] Coverage ≥ 80%; `cargo deny` passes
- [ ] Docs, README, CLAUDE.md, PRD updated; reviews done; CRITICAL and HIGH fixed

## After milestone 4

Each further OpenAI-compatible provider is a small follow-up: a catalog, its quirks, tests from its documented shapes, and a live check.

| Provider | Quirk to handle |
|---|---|
| DeepSeek (next) | `prompt_cache_hit_tokens`; peak and off-peak prices by wall clock (price at peak) |
| Groq | `x_groq.usage` in streams |
| Fireworks | Usage on by default but can be turned off; priority tier not reported |
| Mistral | No `stream_options`; usage on the final chunk |
| xAI | Reasoning outside `completion_tokens`; the cap doesn't bound reasoning |
| Together | The cached field moves between models; streamed usage undocumented |
| Azure | Deployment-based pricing not in the response |

Gemini waits for Vertex (milestone 8).
