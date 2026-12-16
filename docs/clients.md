# Connecting clients

Anything that speaks Anthropic's Messages API, or OpenAI's Chat Completions API, can use Garmr by changing two settings: the base URL (Garmr's) and the key (a Garmr key, `sk-garmr-…`, from the [admin API](admin-api.md#give-a-member-a-key)). Garmr accepts the key as `x-api-key` or `Authorization: Bearer`, and sends each provider's own key upstream itself. Anthropic clients use `/v1/messages`; OpenAI SDK clients use [`/v1/chat/completions`](#openai-sdk-clients).

Two kinds of client call Garmr, and they need different things:

| | Developer tools | Agents |
|---|---|---|
| Examples | Claude Code, IDE assistants that speak Anthropic's API | Agents on a managed platform or your own framework, using an Anthropic SDK |
| Who holds the key | A person: one key per member per team | A workload: register each agent as its own member, with its own key and budget |
| Traffic | Bursty, large contexts, heavy prompt caching | Sustained and parallel, long tool loops |
| A refused request | A person reads the message | The task stops; nobody is watching |
| The main risk | Developers going around Garmr | A runaway loop (use per-key or per-member rate limits and a daily budget as the brake) |

Claude Code facts below are from its documentation as of November 2026 ([LLM gateway](https://code.claude.com/docs/en/llm-gateway-connect.md), [authentication](https://code.claude.com/docs/en/authentication.md), [managed settings](https://code.claude.com/docs/en/managed-settings.md), [environment variables](https://code.claude.com/docs/en/env-vars.md)); check them against the version you deploy.

## Claude Code

For one developer, in the shell or in `~/.claude/settings.json`'s `env` block (never in a committed project `.claude/settings.json`):

```sh
export ANTHROPIC_BASE_URL=https://garmr.internal.example   # behind your TLS proxy
export ANTHROPIC_AUTH_TOKEN=sk-garmr-…                     # sent as Authorization: Bearer
unset ANTHROPIC_API_KEY   # an Anthropic key here would bypass Garmr's key
```

Never start Claude Code in a shell that also holds your organisation's Anthropic API key (say, the one you exported to run Garmr): only Garmr should hold it.

`ANTHROPIC_AUTH_TOKEN` is the one to use: `ANTHROPIC_API_KEY` works too (sent as `x-api-key`), but Claude Code asks once to approve it. A base URL alone isn't enough: a developer signed in with a claude.ai subscription stays on it, with its own billing, until a credential variable is set.

Instead of a key in the environment, `apiKeyHelper` names a command that prints it, for example from the OS keychain. Its output goes in both `Authorization` and `x-api-key` (Garmr accepts that, as they match), and is cached for 5 minutes (`CLAUDE_CODE_API_KEY_HELPER_TTL_MS`). It ranks below `ANTHROPIC_AUTH_TOKEN`, so set one or the other.

```json
{ "apiKeyHelper": "security find-generic-password -s garmr -w" }
```

(`security` is macOS's keychain tool; on Linux use your secret store's equivalent, such as `secret-tool lookup service garmr`.) A helper must print only the key: no banner, and never the key to a log.

### Keeping developers on Garmr

Budgets only count what goes through Garmr. A developer can go around it by signing in with a personal subscription, switching Claude Code to Bedrock or Vertex mode, or using their own Anthropic key. Garmr can't stop that; managed settings can, since no user or project setting overrides them. Deploy `managed-settings.json` (macOS `/Library/Application Support/ClaudeCode/`, Linux and WSL `/etc/claude-code/`, Windows `C:\Program Files\ClaudeCode\`) or the same keys through MDM:

```json
{
  "env": { "ANTHROPIC_BASE_URL": "https://garmr.internal.example" },
  "allowedProviders": ["customEndpoint"],
  "apiKeyHelper": "/usr/local/bin/garmr-key"
}
```

- `allowedProviders: ["customEndpoint"]` (Claude Code 2.1.285 or later) refuses sessions pointed anywhere but the pinned `ANTHROPIC_BASE_URL`: not Anthropic directly, not Bedrock, not a developer's own proxy.
- The key is per person, so it can't sit in managed settings: the helper reads each developer's own key (here a script around the keychain lookup above). Issue keys through the admin API and hand each over through a secret channel.
- Don't also set `forceLoginMethod` or `forceLoginOrgUUID`: with either in managed settings, Claude Code refuses gateway credentials at startup.
- Managed settings are a client-side control: someone with admin rights on their own machine can change them. The enforcement that holds is on the network: hold your Anthropic API keys only in Garmr, and block egress to `api.anthropic.com` (and to the cloud model endpoints you don't use) from developer machines. Claude Code's WebFetch safety check calls Anthropic directly; `skipWebFetchPreflight: true` turns it off. `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` stops telemetry, error reports and auto-updates (plan another way to update).

### What Claude Code sends, and what Garmr does with it

Garmr logs each path it doesn't serve as "no such route" (method and path; at most one line a second): `docker compose logs garmr | grep 'no such route'`.

| Request | Garmr |
|---|---|
| `POST /v1/messages?beta=true` | Proxied and metered. The query isn't forwarded (Garmr's upstream URL is fixed); betas travel in the `anthropic-beta` header, which is. |
| `POST /v1/messages/count_tokens` | `404`. Optional: Claude Code falls back to an estimate, so `/context` shows approximate counts. |
| `GET /v1/models` | Served (gateway key). With `anthropic-version`, as Claude Code sends it, the reply is Anthropic's list of the models `/v1/messages` serves (`anthropic`'s built-in catalog). So `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1` can be turned on. `limit`, `after_id` and `before_id` are ignored: one page, `has_more` false. See [listing models](#listing-models). |
| `HEAD /api/hello` | `404`; a connection warmer, harmless to refuse. Once per session. |

Seen in practice (November 2026): a session sends only `POST /v1/messages?beta=true` and `HEAD /api/hello`. Many of its requests are small non-streaming calls to the fast model (titles, summaries), besides the conversation itself.

`anthropic-version` and `anthropic-beta` are forwarded unchanged. A beta that changes prices is priced from the response's usage; one Garmr can't price is charged its reservation, never zero.

### Troubleshooting

- **"Credit balance too low" from Claude Code, while other requests on the same Anthropic key work.** Claude Code marks its requests with `anthropic-beta: claude-code-20250219`, and Anthropic can refuse those for an account that accepts the same request without the header. The cause is the Anthropic account, not Garmr, which forwards betas unchanged and counts nothing for a refused request. In one case an org's existing balance was accepted for plain API calls but not for Claude Code traffic, and buying credits fixed it. Otherwise check the organisation's and workspace's limits in the Console, or ask Anthropic support with the `request-id` from the response.
- **`/status` shows a claude.ai subscription, not the base URL.** No credential variable is set, so Claude Code is using your login and bypassing Garmr: set `ANTHROPIC_AUTH_TOKEN`.

## Anthropic SDKs

```python
import anthropic

client = anthropic.Anthropic(
    base_url="https://garmr.internal.example",
    api_key="sk-garmr-…",  # the gateway key, never an Anthropic key
)
```

The TypeScript, Java, Go and other SDKs take the same two settings (`baseURL`/`base_url` and the API key, or the `ANTHROPIC_BASE_URL` and `ANTHROPIC_API_KEY` environment variables). On `/v1/messages`, Garmr's errors use Anthropic's error shape, so SDKs handle them as usual (for `/v1/chat/completions`, see [OpenAI SDK clients](#openai-sdk-clients)):

- **403 `permission_error`**: a budget is used up (the message names it), or the model has no price under `on_unpriced_model = block`. Sent with `x-should-retry: false`, so SDKs don't retry it.
- **500 `api_error`** ("the request's cost cannot be estimated"): the estimate can't be priced. The same request would fail the same way, so `x-should-retry: false`.
- **503 `api_error`**: Garmr is busy or Postgres is unreachable. Sent with `x-should-retry: true` and `retry-after: 1`.
- **401 `authentication_error`**: the key is unknown, revoked or expired.

Anthropic's SDKs read `x-should-retry` before the status code. Other errors (502, 504 and the rest) carry neither header, so the client's own defaults apply. Every error also names its cause in `error.garmr.reason` and `x-garmr-reason` (see [reason codes](#reason-codes)).

## OpenAI SDK clients

Point `base_url` at Garmr's `/v1` and use a gateway key. The model name picks the provider: it must be a model a `[[providers]]` entry of format `openai_chat` lists, or a dated snapshot of one of the OpenAI catalog's models (`gpt-6-luna-2026-11-01`). An unlisted model is a `404`, unless one provider forwards unlisted models ([operations](operations.md#models-no-provider-lists)). The model name is also the upstream's model name, so a self-hosted server needs its own name here.

```python
from openai import OpenAI

client = OpenAI(
    base_url="https://garmr.internal.example/v1",
    api_key="sk-garmr-…",  # the gateway key, not an OpenAI key
)
reply = client.chat.completions.create(
    model="gpt-6-luna",
    messages=[{"role": "user", "content": "Hello"}],
    max_completion_tokens=256,
)
```

```sh
curl https://garmr.internal.example/v1/chat/completions \
  -H "Authorization: Bearer sk-garmr-…" \
  -H "content-type: application/json" \
  -d '{"model": "gpt-6-luna", "max_completion_tokens": 256,
       "messages": [{"role": "user", "content": "Hello"}]}'
```

**Streaming.** Garmr sets `stream_options.include_usage` on every streamed request to a provider whose `stream_usage` is `inject` (the default; `always_sent` providers report usage unasked and get the stream unchanged), even when the client sent `false`, so the stream always ends with one more chunk before `[DONE]`: `"choices": []` and the `usage` object. The SDKs handle it, but code that reads `choices[0]` from every chunk must skip the empty one:

```python
stream = client.chat.completions.create(
    model="gpt-6-luna",
    messages=[{"role": "user", "content": "Hello"}],
    stream=True,
)
for chunk in stream:
    if not chunk.choices:  # the final usage chunk
        continue
    print(chunk.choices[0].delta.content or "", end="")
```

A stream that ends without that chunk is charged its estimate, and its record is marked uncertain. Garmr doesn't change anything else in the body except `max_tokens`, which it sends for self-hosted providers in place of `max_completion_tokens`, and `model`, which it sets to the target's model when the request names a model alias (see [Listing models](#listing-models) and the [README](../README.md#api-surface)).

**Errors.** Errors on this route use OpenAI's shape, `{"error": {"message", "type", "param", "code"}}`, whatever the status, plus Garmr's `garmr` object (see [reason codes](#reason-codes)):

| Situation | Status | `type` / `code` | Notes |
|---|---|---|---|
| Missing, unknown or revoked key | 401 | `invalid_request_error` / `invalid_api_key` | |
| Model no provider lists (or a Claude model) | 404 | `invalid_request_error` / `model_not_found` | `param`: `model` |
| Field Garmr can't price or bound (`audio`, `web_search_options`, `prediction`, `n` out of range, a repeated or odd-case field) | 400 | `invalid_request_error` | `param` names the field (`null` for a repeated field: the message says it repeats) |
| Budget used up | 403 | `insufficient_quota` / `insufficient_quota` | `x-should-retry: false` |
| Model Garmr can't price, under `on_unpriced_model = block` | 403 | `invalid_request_error` / `model_not_priced` | `param`: `model`; `x-should-retry: false` |
| Body over 32 MiB | 413 | `invalid_request_error` / `request_too_large` | |
| Body not received within the deadline (60 s by default) | 408 | `invalid_request_error` / `request_timeout` | |
| Budget store or large-body slots busy | 503 | `server_error` | `x-should-retry: true`, `retry-after: 1` |
| Provider unreachable, timed out, or its key rejected (401/403) | 502 or 504 | `server_error` | the provider's key is never named |
| Hosted provider's own error (OpenAI) | as sent | as sent | passed through |
| Self-hosted provider's error (vLLM, Ollama) | as sent | `upstream_error` / `rate_limit_exceeded`, `client_error` or `server_error` | the provider's text is never shown |

## Other SDKs and tools

Each takes the same two settings: Garmr's address and a gateway key. Anthropic-format clients take Garmr's root address (except the Vercel AI SDK, which adds only `/messages` and so takes `/v1`); OpenAI-format clients take `/v1`. The names below were checked against each project's documentation on 2026-11-16. `http://127.0.0.1:8080` is the local quick start: use your TLS address in a deployment.

**TypeScript**, with the official SDKs (`@anthropic-ai/sdk`, `openai`):

```ts
import Anthropic from "@anthropic-ai/sdk";
import OpenAI from "openai";

const anthropic = new Anthropic({ baseURL: "http://127.0.0.1:8080", apiKey: "sk-garmr-…" });
const openai = new OpenAI({ baseURL: "http://127.0.0.1:8080/v1", apiKey: "sk-garmr-…" });
```

Both SDKs, in Python and TypeScript, also read the address and key from the environment: `ANTHROPIC_BASE_URL` and `ANTHROPIC_API_KEY`, or `OPENAI_BASE_URL` and `OPENAI_API_KEY`.

**Vercel AI SDK** (`@ai-sdk/anthropic`, `@ai-sdk/openai`). Its Anthropic provider's default address ends in `/v1`, so Garmr's must too. Its OpenAI provider uses the Responses API by default, which Garmr doesn't serve: use `.chat()` for Chat Completions.

```ts
import { createAnthropic } from "@ai-sdk/anthropic";
import { createOpenAI } from "@ai-sdk/openai";

const anthropic = createAnthropic({ baseURL: "http://127.0.0.1:8080/v1", apiKey: "sk-garmr-…" });
const openai = createOpenAI({ baseURL: "http://127.0.0.1:8080/v1", apiKey: "sk-garmr-…" });

const claude = anthropic("claude-sonnet-5-5");
const gpt = openai.chat("gpt-6-luna"); // not openai("…"), which uses the Responses API
```

**LangChain** (Python, `langchain-anthropic`, `langchain-openai`). `ChatOpenAI` switches to the Responses API when you use OpenAI's built-in tools or the `reasoning` parameter, or set `use_responses_api=True`; Garmr serves only Chat Completions.

```python
from langchain_anthropic import ChatAnthropic
from langchain_openai import ChatOpenAI

claude = ChatAnthropic(model="claude-sonnet-5-5", base_url="http://127.0.0.1:8080", api_key="sk-garmr-…")
gpt = ChatOpenAI(model="gpt-6-luna", base_url="http://127.0.0.1:8080/v1", api_key="sk-garmr-…")
```

**OpenAI Agents SDK** (Python, `openai-agents`). It uses the Responses API by default: switch it to Chat Completions. Its tracing uploads to OpenAI with the client's key, which is a gateway key here, so turn tracing off (or give it an OpenAI key of its own with `set_tracing_export_api_key`).

```python
from agents import AsyncOpenAI, set_default_openai_api, set_default_openai_client, set_tracing_disabled

set_default_openai_client(AsyncOpenAI(base_url="http://127.0.0.1:8080/v1", api_key="sk-garmr-…"))
set_default_openai_api("chat_completions")
set_tracing_disabled(True)
```

<a id="codex"></a>**Codex** (OpenAI's coding agent, CLI and IDE extension). Codex speaks only OpenAI's Responses API: it no longer offers Chat Completions for a custom provider, so it can't be pointed at Garmr today; it gets a `404`. Garmr serves the Responses API from milestone 8's second slice. Meanwhile, Claude Code (Anthropic's Messages API) and clients that can use Chat Completions route through Garmr, as the entries above describe.

**Claude Agent SDK** (`claude-agent-sdk`, `@anthropic-ai/claude-agent-sdk`). It runs Claude Code underneath, so it takes [Claude Code's variables](#claude-code), from the environment or from the options' `env`:

```python
from claude_agent_sdk import ClaudeAgentOptions

options = ClaudeAgentOptions(env={
    "ANTHROPIC_BASE_URL": "http://127.0.0.1:8080",
    "ANTHROPIC_AUTH_TOKEN": "sk-garmr-…",
})
```

**Cursor** (not tested with Garmr). In Cursor's settings, under Models, enter the gateway key as the OpenAI API key and override the OpenAI base URL with Garmr's `/v1` address. Cursor's documentation says requests with your own key are routed through Cursor's servers, so Garmr must be reachable from the internet, behind TLS: a Garmr on a private network or `127.0.0.1` won't work (see [what doesn't work yet](#what-doesnt-work-yet)). Your own key works only for chat models; Tab completion keeps Cursor's models, and its traffic doesn't pass through Garmr.

## Listing models

`GET /v1/models` takes a gateway key, like every `/v1` route. The shape follows the client:

- **With an `anthropic-version` header** (every Anthropic SDK sends one), the body is Anthropic's list: `data` entries with `type: "model"`, `id`, `display_name` and `created_at`, plus `has_more` (always `false`), `first_id` and `last_id`. It lists the models `/v1/messages` serves, which are the `anthropic` provider's catalog models, and none when `anthropic` isn't configured. Errors are in Anthropic's shape.
- **Without that header**, the body is OpenAI's list: `object: "list"`, each entry with `id`, `object: "model"`, `created: 0` and `owned_by` set to the provider's slug. It lists every model `/v1/chat/completions` routes by name: each OpenAI Chat provider's configured and catalog models. Errors are in OpenAI's shape (`401 invalid_api_key`).

Release dates are unknown, so `created` is `0` and `created_at` is `1970-01-01T00:00:00Z`. Only listed names appear, and the operator's model aliases, each `owned_by` the provider of its first target. A provider with `unlisted_models = "forward"` shows only its listed models, though it also accepts any other valid name. Dated snapshots (`<model>-YYYY-MM-DD`) and Ollama spellings also route but are not listed. Everything comes in one page: `limit`, `after_id` and `before_id` are ignored, and `GET /v1/models/{id}` is not served (`404`).

The list comes from configuration alone: no provider is called, nothing is recorded or held, and no base URL or key appears.

A model name is a name a provider lists, or a model alias the operator set in `[aliases]` (for example `chat = ["ollama:llama3.1:latest", "openai:gpt-6-luna"]`). A request naming an alias goes to its first target, with `model` set to that target's model: the response, the cost headers and the usage record are those of a request for the target, and `garmr check` lists each alias with its targets in order. Alias names are matched exactly. The usage log line's `alias` field and the route's decision record name the alias each request used. A pre-flight estimate of an alias names and prices its first target's model, as the real request does. An alias with several targets holds the dearest of their reservations (so the `x-garmr-budget-remaining-*` headers and the estimate's `hold` count that much while the request runs), and its cost is settled at the prices of the target that answered. A body over 1 MiB naming an alias is always re-written to set `model`, so it takes one of the large-body slots (a `gateway_busy` 503 when all are in use) even at a hosted provider, whose body would otherwise pass through unchanged. If a target can't be reached, or answers `401`, `403`, `429` or a `5xx`, before anything has been sent back, the next target is tried, under the same hold; the client sees only the answer of the target that served it, and the usage record, the cost headers and the settlement are that target's. Any other status, or any byte of a body, is the answer: nothing else is tried. A target that takes the request and then times out before answering is not retried elsewhere, since it may have generated tokens: the client gets the `504` it would get without an alias, charged at the estimate. When the last target can't be reached, or answers `429` or a `5xx`, the client gets a retryable `503` with reason `alias_unavailable`, at $0, never that provider's answer; so does a pinned alias (one target) whose provider fails that way, since it never goes to another provider ([ADR 0006](adr/0006-one-model-many-providers.md)). Its `retry-after` is the provider's when it sent one in whole seconds from 1 to 3600, else 1. A last target that answers `401` or `403` refused the operator's key: that is the `502` `upstream_unavailable` it is without an alias, since retrying can't fix it. No metric counts these `503`s yet; the request metrics count them by status. Any other status from a pinned alias's provider (a `400`, say) is the answer, as it is without an alias. The send's decision records name each attempt (`fell_back`, with the reason and the provider's status, then the one that answered, or `failed` with the last failure's reason and status). There is no backoff yet: every request tries the first target again, even while it answers `429` with a `retry-after`, and a target that can't be reached adds up to its connect timeout to each request. Per-provider cooldowns and an overall deadline for the attempts come with milestone 12's health-aware routing. Aliases serve `/v1/chat/completions` only until milestone 8 (see the [glossary](glossary.md)).

## Reason codes

Every error Garmr writes, on any route and in either shape, names its cause twice: in an `x-garmr-reason` header and in a `garmr` object inside `error`. `code` and `type` keep the values above, so code that already branches on them keeps working. SDKs ignore the extra field.

```json
{"type": "error",
 "error": {"type": "permission_error",
           "message": "daily budget exhausted for this team",
           "garmr": {"reason": "budget_exhausted",
                     "request_id": "req_garmr_3f2a…",
                     "resets_at": "2026-11-16T00:00:00Z"}}}
```

- `reason` is one of the codes below. Codes are stable: one is never renamed or reused for another cause, and new causes get new codes. Branch on `reason`, not on `message`.
- `request_id` is the same as the `x-garmr-request-id` header. Quote it to your admin: every log line for the request carries it.
- `resets_at` appears on budget refusals only. It is the start, in UTC (RFC 3339), of the next period of the budget that refused: the next midnight for a daily budget, the next Monday for a weekly one, the first of the next month for a monthly one. Under strict enforcement a smaller request may fit before then. A budget an admin raises takes effect sooner.
- `callout` and `callout_reason` appear on the three `callout_*` refusals only: the name the operator gave the check in its config, and (on a denial) the check's own code. Both come from the operator, never from your request.
- Nothing in the object or the message comes from your request.

| `reason` | Status | What it means | What to do next |
|---|---|---|---|
| `missing_api_key` | 401 | No gateway key was sent. | Send it as `x-api-key` or `Authorization: Bearer`. |
| `invalid_api_key` | 401 | The key is unknown, revoked or expired. | Get a new key from your admin. Don't retry. |
| `unknown_route` | 404 | Garmr doesn't serve that path. | Check the base URL. See [what doesn't work yet](#what-doesnt-work-yet). |
| `invalid_request` | 400 | The body is malformed, or uses something Garmr refuses. | Fix the request. Retrying it unchanged fails the same way. |
| `invalid_field` | 400 | One field is invalid. OpenAI's `param` names it. | Fix or drop that field. |
| `model_not_found` | 404 | No provider on this route serves the model. | Use a model the gateway lists, on the route for its format. |
| `request_too_large` | 413 | The body is over 32 MiB. | Send less: smaller files, or fewer of them. |
| `request_timeout` | 408 | The whole body didn't arrive within the gateway's deadline (60 s by default, `server.body_deadline_ms`). | Retry on a faster link, or send less. |
| `upstream_unavailable` | 502 | The provider couldn't be reached, redirected, or refused the operator's key. | Retry later with back-off. If it persists, tell your admin. |
| `upstream_timeout` | 504 | The provider didn't answer in time. | Retry with back-off, or ask for less output. |
| `upstream_error` | as sent | A self-hosted provider answered with an error, and Garmr replaced its body. | Back off by `retry-after` and `x-ratelimit-*` if sent, else as for the status. |
| `auth_unavailable` | 503 | The key store couldn't be consulted. | Retry after `retry-after` (1 s). |
| `budget_exhausted` | 403 | A budget is used up, or this request's estimate doesn't fit it. The message says whose. | Don't retry before `resets_at`. Ask your admin to raise the budget, or send a smaller request. |
| `budget_unavailable` | 503 | The budget store is unreachable or behind. | Retry after `retry-after` (1 s). |
| `gateway_busy` | 503 | Too many large bodies are being read at once. | Retry after `retry-after` (1 s). |
| `model_not_priced` | 403 | The model has no price, and the policy refuses unpriced models. | Use a priced model, or ask your admin to price this one. Don't retry. |
| `provider_not_priced` | 403 | The model's provider has no prices at all. | Ask your admin to configure its prices. Don't retry. |
| `cost_not_estimable` | 500 | The request's cost can't be estimated (a catalog problem). | Tell your admin. Retrying fails the same way. |
| `internal_error` | 500 | Something else went wrong inside Garmr. | Retry once. If it persists, tell your admin, with the `request_id`. |
| `alias_unavailable` | 503 | The model is an alias, and its last target (a pinned alias's only one) couldn't be reached or answered `429` or a `5xx` before answering anything else. Nothing was charged. | Retry after `retry-after` (the provider's, else 1 s). If it persists, tell your admin. |
| `callout_denied` | 403 | A policy check the operator runs (a callout) denied the request. `error.garmr.callout` names the check, and `error.garmr.callout_reason` is its code (`invalid_reason` when the check's answer was malformed). | Don't retry unchanged. Ask your admin what the check and its code mean. |
| `callout_unavailable` | 503 | A policy check the operator runs (a callout) couldn't give an answer, and the operator set it to refuse when that happens. `error.garmr.callout` names it. | Retry after `retry-after` (1 s). If it persists, tell your admin. |
| `callout_request_too_large` | 413 | Your request's text is over the 1 MiB a policy check (a callout) may be sent. `error.garmr.callout` names the check. | Send less text. Retrying it unchanged fails the same way. |
| `rate_limited` | 429 | A request-rate or token-rate limit (per key, member, team, or provider ceiling) was exceeded. | Retry after `retry-after` (seconds). |
| `end_user_not_allowed` | 403 | Your key isn't trusted to name an end user (`x-garmr-end-user`). | Leave the header out, or ask your admin for a trusted key. Retrying it unchanged fails the same way. |

A hosted provider's own error (OpenAI's, Anthropic's) is passed through as the provider sent it, so it has no `garmr` object and no `x-garmr-reason` header. That absence tells you the error came from the provider, not from Garmr.

## Seeing what is left

Every admitted response, on either route, carries the tightest of your own and your team's budgets, in dollars and in tokens:

| Header | Example | Meaning |
|---|---|---|
| `x-garmr-budget-remaining-usd` | `41.25` | Dollars left. Decimal, with at least two places, and exact to a millionth (`41.250001`). |
| `x-garmr-budget-remaining-usd-for` | `member/daily` | Whose budget that is (`key`, `member` or `team`) and its period. |
| `x-garmr-budget-remaining-tokens` | `1200000` | Tokens left of the tightest token budget. |
| `x-garmr-budget-remaining-tokens-for` | `team/weekly` | Whose token budget that is, and its period. |
| `x-garmr-budget-over-limit` | `true` | An `alert` policy let this request past one of your own or your team's budgets. |

A measure that no budget limits has no header. The headers are on streamed responses and on upstream errors after admission, and they are set by Garmr only: an upstream response can't set them.

They are estimates made at admission. Under `strict` the request's own hold is already taken off, so the figure errs low. Settlement corrects the spend afterwards, and a response only shows the figure as it stood when the request was admitted.

A budget refusal (403) carries only `x-garmr-budget-exhausted: team/daily` (or `member/…`, or `key/…` for a budget on the key you sent), naming the team, member or key budget that is used up. It carries nothing for the organisation's budget, and no remaining amounts.

**A gateway in ephemeral mode** (no database: a local trial) adds `x-garmr-store: ephemeral` to every response, errors and 404s included. Its spend lives in memory and is lost on restart, so the figures above start again from the full budget. A durable gateway sends no such header.

**The organisation's budget is never shown.** Not its value, and not as the tightest budget. So you can see money left and still get a 403 that says "daily budget exhausted for this organization". The refusal names the organisation; ask your admin about its budget.

### What a request cost

Every response from `/v1/messages` and `/v1/chat/completions` (past authentication) says what the request counts against your budgets:

| Header | Example | Meaning |
|---|---|---|
| `x-garmr-cost-usd` | `0.004215` | Dollars, always six decimal places, never negative. |
| `x-garmr-cost-basis` | `settled` | What the figure is: `settled`, `estimate` or `unpriced`. |

- **A non-streamed answer** carries its settled cost (`settled`): the amount the ledger records. Garmr reads the whole JSON body (up to 8 MiB) before sending the headers, then sends it once, with a `content-length`. A non-streaming client waits for the whole body anyway.
- **A stream**, and a JSON body over 8 MiB, carries the admission estimate (`estimate`): its headers leave before its usage is known. Settlement counts the real usage later (never less than the estimate if the usage isn't known for sure). Read the stream's own usage, or `GET /garmr/v1/budget`, for the settled figure.
- **A refusal or any other error Garmr writes** carries what it settles at: `0.000000` (`settled`) when nothing was sent upstream, and the estimate when the request was delivered but no answer came back (a timeout), since tokens may have been spent. A provider's error status costs `0.000000`.
- **A forwarded model nothing prices** (`unlisted_models = "forward"`) carries `0.000000` with `unpriced`: its tokens are counted, its dollars wait for back-pricing.

Only Garmr sets these headers: an upstream's own `x-garmr-cost-*` headers are dropped. They are a convenience for agents and scripts. The ledger stays the record.

The same budgets are on `GET /garmr/v1/budget`, with your gateway key. It holds nothing, so under strict enforcement it can show more than the last response's headers, which also subtract that request's own hold:

```sh
curl -s http://127.0.0.1:8080/garmr/v1/budget -H "x-api-key: sk-garmr-…"
```

```json
{
  "as_of": "2026-11-06T10:00:00Z",
  "budgets": [
    { "scope": "member", "period": "daily", "limit_usd": "5.00",
      "remaining_usd": "4.10", "limit_tokens": null, "remaining_tokens": null },
    { "scope": "team", "period": "monthly", "limit_usd": "1000.00",
      "remaining_usd": "412.75", "limit_tokens": null, "remaining_tokens": null }
  ],
  "tightest": {
    "usd": { "scope": "member", "period": "daily", "remaining_usd": "4.10" },
    "tokens": null
  }
}
```

(The figures above are an example.) `budgets` lists your own and your team's budgets, in the order admission applies them, with your key's own line (`"scope": "key"`) when the key you sent has a budget of its own. `null` means no limit. `tightest` is the budget with the least left, per measure, and is `null` when no budget limits that measure. The endpoint holds nothing and writes nothing.

`as_of` is when the spend behind the answer was read:

- While the gateway's copy of every gateway's spend is fresh (the spend resync, `database.spend_resync_interval_ms`, one second by default), the answer comes from that copy, with no database read, and `as_of` is when the copy's read began. Other gateways' spend since then is not in it; this gateway's own is.
- While the store is down or recovering, the answer comes from the gateway's memory, and `as_of` is when its last resync read began, however long ago (or the time of the answer if none has run since the gateway started). Again only this gateway's own spend since then is in it. (With no resync since the gateway started, the copy is the one it loaded at startup, though `as_of` says now.)
- Otherwise (the store is up and the copy stale) the gateway reads Postgres, and `as_of` is the time of the answer.
- In ephemeral mode memory is the record, and `as_of` is the time of the answer.

Only reads that go to Postgres are limited: at most four run at once on one gateway, and a fifth gets a 503 with `x-should-retry: true` and `retry-after: 1`, so retry it after a second. Just after midnight UTC a copy read before midnight has none of the new day's spend, so a daily budget can show more left than it has until the next resync.

**The read is advisory.** Admission is what enforces a budget: a request can still be refused (or, under `alert`, flagged) with room showing here, since others spend at the same moment. Poll it; there is no push.

**It is stable.** `GET /garmr/v1/budget` is versioned by its path: within `v1`, fields are only added, never removed, renamed or given a new meaning, and the ones above keep their types (money as decimal-dollar strings, `null` for no limit). A change that breaks that comes as `v2`, beside `v1`.

### What a request would cost, before sending it

Post the body you would send to `/v1/messages` to `POST /garmr/v1/estimate/messages`, or the one you would send to `/v1/chat/completions` to `POST /garmr/v1/estimate/chat/completions`, with your gateway key. Garmr reads and routes it exactly as it would the real request, works out its estimate and what it would hold, and judges it against your budgets now. It holds nothing, sends nothing to any provider and records nothing:

```sh
curl -s http://127.0.0.1:8080/garmr/v1/estimate/messages -H "x-api-key: sk-garmr-…" \
  -H "content-type: application/json" \
  -d '{"model": "claude-haiku-5-5", "max_tokens": 1000, "messages": [{"role": "user", "content": "hi"}]}'
```

```json
{
  "admitted": true,
  "provider": "anthropic",
  "model": "claude-haiku-5-5",
  "estimate": { "input_tokens": 41, "output_tokens": 1000,
                "cost_usd": "0.005041", "basis": "estimate" },
  "hold": { "usd": "0.005041", "tokens": 1041 },
  "over_limit": false,
  "budgets": [
    { "scope": "member", "period": "daily", "limit_usd": "5.00",
      "remaining_usd": "4.094959", "limit_tokens": null, "remaining_tokens": null }
  ],
  "tightest": {
    "usd": { "scope": "member", "period": "daily", "remaining_usd": "4.094959" },
    "tokens": null
  },
  "refusal": null
}
```

(The figures above are an example.)

- `estimate` is what the request's own `x-garmr-cost-usd` would say on a stream (`basis` `estimate`, or `unpriced` for a forwarded model nothing prices, whose `cost_usd` is `0.00` while its tokens are still held). `hold` is what admission would hold against your budgets: the estimate under `strict`, nothing under `loose`.
- `budgets` and `tightest` are what the request's `x-garmr-budget-*` headers would show: your own and your team's budgets with the hold taken off. Never the organisation's.
- `over_limit` is `true` when an `alert` policy would let it past one of your own or your team's budgets (never the organisation's), as `x-garmr-budget-over-limit` would say.
- **Refused** is still a 200: `admitted` is `false`, `budgets` is empty (a refusal's headers show no amounts), and `refusal` has the `reason` code, `message` and, for a budget, `resets_at` (or for a rate limit, `retry_after_secs`) the request itself would get. An unpriced model under `on_unpriced_model = "block"` is refused with no `estimate` or `hold`. A `policy` callout denial likewise answers 200 with `admitted: false`, `estimate: null`, `hold: null`, and `refusal.callout` / `refusal.callout_reason`.
- **Errors** are the real route's: a bad body is a 400, a projection over 1 MiB for a callout is a 413 (`callout_request_too_large`), and a model no provider serves is a 404, in Anthropic's shape on `/garmr/v1/estimate/messages` and OpenAI's on `/garmr/v1/estimate/chat/completions`. A busy or unavailable budget store, or a failed callout under `on_failure = "deny"` (`callout_unavailable`), is a 503 with `x-should-retry: true`; reads that need Postgres share the budget read's limit of four at once.

**It is advisory**, like the budget read: the real request is admitted afresh, so others' spend in between can change the answer. Under `strict` it judges by the same spend the budget read uses (the resync's copy while it is fresh), not the locked counters admission holds against. With `two_zone_strict` on, both count this gateway's own unsettled holds, as the headers do, but neither judges the budget claims other gateways hold, which a real request near the cap is judged against, so near a cap it can call admitted what the real request finds refused. It doesn't judge the settlement backlog or a full outage buffer either, so a request it calls admitted can still get a retryable 503. A refusal by the organisation's budget says so, as the real 403 does: since an estimate costs nothing, a member can learn roughly how much of the organisation's budget is left by asking repeatedly with different `max_tokens`. Estimate calls preview active rate limits without counting against them (and return `admitted: false` with `refusal.reason = "rate_limited"` and `refusal.retry_after_secs` if the real request would be refused now). Each estimate is counted in `garmr_estimates_total{outcome}` (`admitted`, `refused`, `failed`), never as a request, spend or a refusal. It is stable within `v1`, as the budget read is.

## Agents

- **One identity per agent.** Register each agent as a member in the team that owns it, with its own key and budget (`scope = member`), so its spend is counted and capped on its own. A daily cap is the brake on a runaway loop.
- **Decide what a spent budget does.** Under `on_budget_exhausted = block` the agent's next request gets a 403 and its task stops partway. `alert` lets it finish and flags the overrun (`x-garmr-budget-over-limit: true`). Handle 403 in the agent as final; don't retry it. An agent can read `x-garmr-budget-remaining-usd` on each response to stop before the cap, `x-garmr-cost-usd` for what each request cost (see [what a request cost](#what-a-request-cost)), or call `GET /garmr/v1/budget`.
- **Keep the key in a secret manager** and inject it at run time; never bake it into an image or a prompt.
- **Reach Garmr privately, behind TLS.** Garmr speaks plain HTTP; put a TLS-terminating proxy in front and keep both on a private network the agent runtime can reach.
- **Sizing:** agents keep many requests open at once. See [capacity](operations.md#capacity) and the [sizing example](operations.md#sizing-example).

An agent on a managed platform that calls Claude through the Anthropic SDK works as above. One that reaches Claude through its cloud's own model service (Vertex AI, Bedrock), with that cloud's credentials, doesn't go through Garmr: those providers come in milestone 8.

### Budgets per end user

An app that serves its own users through one gateway key can give each of them a budget. Ask your admin for a **trusted** key (`trusted = true` in the seed's `[[keys]]`, or `"trusted": true` when the admin API issues it; a key's trust is fixed when it is issued) and for an end-user plan on your org (a budget of scope `end_user_plan`). Then send the end user's own identifier on each request:

```sh
curl http://127.0.0.1:8080/v1/messages -H "x-api-key: sk-garmr-…" \
  -H "x-garmr-end-user: customer-4711" …
```

- The first request that names an end user creates its budget from the plan as it stands then; later requests naming the same end user, from any trusted key in your org, count against that budget, and against your key's, member's, team's and org's, as usual. A refusal says `x-garmr-budget-exhausted: end_user/daily` (or the period).
- The identifier is hashed (SHA-256) as it arrives and only the hash is stored or logged (`end_user_hash` on the usage line). It is never sent to the provider or a callout. It is asserted by your key, never verified: Garmr trusts it because it trusts the key (verified end users come with milestone 6a).
- At most 256 printable ASCII characters, no leading or trailing space, one header per request; anything else is a `400`. An untrusted key that sends the header gets `403` `end_user_not_allowed`.
- It needs a database: in ephemeral mode a seed with a trusted key or an end-user plan is refused at start.
- The estimate routes check the key's trust but don't judge an end user's budget.

## What doesn't work yet

- **Translation between the two formats** (milestone 8). An OpenAI-format client can't reach a Claude model on `/v1/chat/completions` (`404`), and an Anthropic-format client can't reach an OpenAI-compatible provider: `/v1/messages` always goes to Anthropic.
- **Providers beyond the launch set** (OpenAI, vLLM, Ollama). DeepSeek is next; the rest follow one at a time ([operations](operations.md#providers)).
- **Tools that send requests from their vendor's cloud**, not from the developer's machine: they can't reach a Garmr on a private network.
- **Claude through Vertex AI or Bedrock** (milestone 8).
- **Endpoints other than `POST /v1/messages`, `POST /v1/chat/completions`, `GET /v1/models`, `GET /garmr/v1/budget`, the two pre-flight estimates (`POST /garmr/v1/estimate/messages` and `/garmr/v1/estimate/chat/completions`) and the probes (`GET /healthz`, `GET /readyz`)**: token counting, a single model (`GET /v1/models/{id}`), the Responses API, embeddings, Message Batches and Files get `404`.
