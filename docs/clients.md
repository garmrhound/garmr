# Connecting clients

Anything that speaks Anthropic's Messages API can use Garmr by changing two settings: the base URL (Garmr's) and the key (a Garmr key, `sk-garmr-…`, from the [admin API](admin-api.md#give-a-developer-a-key)). Garmr accepts the key as `x-api-key` or `Authorization: Bearer`, and sends your real Anthropic key upstream itself.

Two kinds of client call Garmr, and they need different things:

| | Developer tools | Agents |
|---|---|---|
| Examples | Claude Code, IDE assistants that speak Anthropic's API | Agents on a managed platform or your own framework, using an Anthropic SDK |
| Who holds the key | A person: one key per developer per team | A workload: register each agent as its own developer, with its own key and budget |
| Traffic | Bursty, large contexts, heavy prompt caching | Sustained and parallel, long tool loops |
| A refused request | A person reads the message | The task stops; nobody is watching |
| The main risk | Developers going around Garmr | A runaway loop (no rate limiting yet: the budget is the brake) |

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
- The key is per developer, so it can't sit in managed settings: the helper reads each developer's own key (here a script around the keychain lookup above). Issue keys through the admin API and hand each over through a secret channel.
- Don't also set `forceLoginMethod` or `forceLoginOrgUUID`: with either in managed settings, Claude Code refuses gateway credentials at startup.
- Managed settings are a client-side control: someone with admin rights on their own machine can change them. The enforcement that holds is on the network: hold your Anthropic API keys only in Garmr, and block egress to `api.anthropic.com` (and to the cloud model endpoints you don't use) from developer machines. Claude Code's WebFetch safety check calls Anthropic directly; `skipWebFetchPreflight: true` turns it off. `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1` stops telemetry, error reports and auto-updates (plan another way to update).

### What Claude Code sends, and what Garmr does with it

Garmr logs each path it doesn't serve as "no such route" (method and path; at most one line a second): `docker compose logs garmr | grep 'no such route'`.

| Request | Garmr |
|---|---|
| `POST /v1/messages?beta=true` | Proxied and metered. The query isn't forwarded (Garmr's upstream URL is fixed); betas travel in the `anthropic-beta` header, which is. |
| `POST /v1/messages/count_tokens` | `404`. Optional: Claude Code falls back to an estimate, so `/context` shows approximate counts. |
| `GET /v1/models` | Only with `CLAUDE_CODE_ENABLE_GATEWAY_MODEL_DISCOVERY=1`; `404`, so leave it off. |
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

The TypeScript, Java, Go and other SDKs take the same two settings (`baseURL`/`base_url` and the API key, or the `ANTHROPIC_BASE_URL` and `ANTHROPIC_API_KEY` environment variables). Garmr's errors use Anthropic's error shape, so SDKs handle them as usual:

- **403 `permission_error`**: a budget is used up (the message names it), or the model has no price under `on_unknown_model = block`. SDKs don't retry it.
- **503 `api_error`**: Garmr is busy or Postgres is unreachable. SDKs retry it with backoff.
- **401 `authentication_error`**: the key is unknown, revoked or expired.

## Agents

- **One identity per agent.** Register each agent as a developer in the team that owns it, with its own key and budget (`scope = developer`), so its spend is counted and capped on its own. A daily cap is the brake on a runaway loop.
- **Decide what a spent budget does.** Under `on_budget_exhausted = block` the agent's next request gets a 403 and its task stops partway. `alert` lets it finish and flags the overrun (`over_limit`). Handle 403 in the agent as final; don't retry it.
- **Keep the key in a secret manager** and inject it at run time; never bake it into an image or a prompt.
- **Reach Garmr privately, behind TLS.** Garmr speaks plain HTTP; put a TLS-terminating proxy in front and keep both on a private network the agent runtime can reach.
- **Sizing:** agents keep many requests open at once. See [capacity](operations.md#capacity) and the [sizing example](operations.md#sizing-example).

An agent on a managed platform that calls Claude through the Anthropic SDK works as above. One that reaches Claude through its cloud's own model service (Vertex AI, Bedrock), with that cloud's credentials, doesn't go through Garmr: those providers come in milestone 6.

## What doesn't work yet

- **OpenAI-format clients** (Chat Completions): milestone 3b.
- **Tools that send requests from their vendor's cloud**, not from the developer's machine: they can't reach a Garmr on a private network.
- **Claude through Vertex AI or Bedrock**, and other providers: milestone 6.
- **Endpoints other than `POST /v1/messages`**: token counting, the model list, Message Batches and Files get `404`.
- **Remaining budget in responses**: milestone 3.
