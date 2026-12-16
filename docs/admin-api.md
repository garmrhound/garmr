# Admin API guide

How to run Garmr's control plane through the admin API, task by task, on the Docker Compose demo (`docker compose up -d --build`; see the README). Every route, body and error is in [`admin-api.openapi.yaml`](admin-api.openapi.yaml); the rules every call follows (the token, error types, paging, limits) are in [operations](operations.md#admin-api).

The examples use `curl` and `jq`, with the token in a header file so it stays out of your shell history and the process list (delete `~/.garmr-admin-header` when you are done):

```sh
A="http://127.0.0.1:8081/admin/v1"
umask 077   # the files below hold secrets: readable by you only
printf 'authorization: Bearer %s\n' "$GARMR_ADMIN_TOKEN" > ~/.garmr-admin-header
admin() { # METHOD PATH [JSON]
  curl -sS -X "$1" "$A$2" -H @"$HOME/.garmr-admin-header" \
    -H 'content-type: application/json' ${3:+-d "$3"}
}
```

## Use an admin key instead of the bootstrap token

The bootstrap token is one shared secret: rotating it needs a restart, and the audit log can't tell its users apart. Give each person or script their own admin key, and keep the bootstrap token for emergencies.

```sh
admin POST /admin-keys '{"name":"ci-pipeline"}' > admin-key.json   # umask 077 above
jq -r .secret admin-key.json   # sk-garmr-admin-…: shown this once
```

Only the bootstrap token can issue admin keys; an admin key gets `403 permission_error`, so a leaked key can't create another for itself. Use a key exactly like the bootstrap token (`authorization: Bearer sk-garmr-admin-…` in the header file): it can do everything else the bootstrap token can, including revoking any admin key, its own included. There are no other roles yet. Changes made with it are audited as `admin-key:<name>`. Names are unique, lowercase letters, digits, `.`, `_` and `-` (starting with a letter or digit), at most 100 characters, so no name can pass for another in the audit log. Add `"expires_at": "2027-01-01T00:00:00Z"` to make a key stop working at a set time; the expiry is fixed when the key is issued.

```sh
admin GET /admin-keys | jq '.data[] | {id, name, status, expires_at}'
admin POST "/admin-keys/<id>/revoke"   # refused from its next request
```

If a key leaks, anyone with another admin key (or the bootstrap token) can revoke it straight away. Revoking is final and takes effect from the key's next request: admin keys are checked against Postgres on every request, not cached. (A request already let in finishes, within the admin API's 10 s limit.) If a create response is lost, list the admin keys and revoke the stray one.

## Find what the seed made

The demo seed has one org (`acme`), two teams (`payments`, `search`), a member (`alice`) in `payments`, budgets, a policy and a 10% price override. Lists are paged by ID (`?limit=` up to 500, `?after=` the previous page's `next_after`).

```sh
org=acme   # in a path, a slug works wherever an id does (see below)
membership=$(admin GET /teams/payments/memberships | jq -r '.data[0].id')
# Bodies still take ids (`team_id` in a budget, say):
team=$(admin GET "/orgs/$org/teams" | jq -r '.data[] | select(.slug == "payments") | .id')
admin GET "/orgs/$org/budgets" | jq '.data[] | {scope, period, limit_usd}'
```

Money goes in as dollar strings (`"12.50"`) and comes out twice: as integer micro-dollars (`limit_micros: 12500000`) and, beside it, as the same amount in dollars (`limit_usd: "12.50"`, exactly the micros ÷ 10⁶). Every `*_micros` field in a response has its `*_usd` twin, and the catalog has `rates_usd_per_mtok` beside `rates_micros_per_mtok`. The audit log's `before` and `after` are the stored rows, in micros only, with any name an earlier release stored shown as today's, so a row of any age reads the same.

### Naming things in a path

A path takes an id or a name, whichever you have:

| Path | Name |
|---|---|
| `/orgs/{id}` | the org's slug (unique) |
| `/teams/{id}` | the team's slug |
| `/members/{id}` | the member's slug |
| `/keys/{id}` | the key's label |
| `/admin-keys/{id}` | the admin key's name (unique) |
| `/memberships/{id}` | none: a membership is always its id |

- A segment in a UUID's hyphenated form (36 characters, any case) is always an id. Slugs can't take that form, and a key label or admin key name of that form is refused at creation (`keys_label_not_uuid`, `admin_keys_name_not_uuid`), so a name is never read as an id.
- A name nothing has is `404 not_found`.
- Team and member slugs are unique only in their org, and key labels only in their membership. A name more than one shares (`payments` in two orgs, say) is `409 ambiguous`: use the id.
- Ids in request bodies (`member_id`, `team_id`, `membership_id`) are still ids.

## Give a member a key

A key belongs to a membership: one member in one team. A member in two teams has two keys, and each request is charged to its key's team.

```sh
admin POST "/memberships/$membership/keys" '{"label":"laptop"}' > key.json   # umask 077 above
jq -r .key.id key.json   # keep this to revoke it later
jq -r .secret key.json   # sk-garmr-…: put it straight into your secret channel
```

The secret is in this response only (`Cache-Control: no-store`); Garmr keeps its SHA-256. Delete `key.json` once the key is handed over (`rm key.json`). Gateways accept the key within about a second. To register a key made elsewhere (`garmr keygen`), send `{"label": "…", "key_sha256": "…"}` instead.

If the response is lost, the key exists but nobody has its secret: list the membership's keys (`GET /memberships/{id}/keys`), revoke the stray one and issue another.

## Add people, teams and agents

```sh
team=$(admin POST "/orgs/$org/teams" '{"slug":"platform","name":"Platform"}' | jq -r .id)
member=$(admin POST "/orgs/$org/members" \
  '{"slug":"bob","display_name":"Bob","email":"bob@example.com"}' | jq -r .id)
membership=$(admin POST "/teams/$team/memberships" "{\"member_id\":\"$member\"}" | jq -r .id)
```

An agent is registered the same way: a member (say `invoice-agent`) with its own membership, key and budget, so it is counted and capped on its own. See [connecting clients](clients.md).

Slugs are lowercase letters, digits and inner hyphens, unique in their org (an org's slug is unique outright).

## Set budgets

A budget applies to one scope and one period, in dollars, tokens or both. Periods are `daily`, `weekly` (from Monday) and `monthly`, in UTC.

```sh
# The whole org, per month.
admin POST "/orgs/$org/budgets" '{"scope":"org","period":"monthly","limit_usd":"10000.00"}'
# One team's total, per month.
admin POST "/orgs/$org/budgets" \
  "{\"scope\":\"team\",\"team_id\":\"$team\",\"period\":\"monthly\",\"limit_usd\":\"2000.00\"}"
# Each member of the team, per day, for each measure their own daily budget leaves unset.
admin POST "/orgs/$org/budgets" \
  "{\"scope\":\"team_default_member\",\"team_id\":\"$team\",\"period\":\"daily\",\"limit_usd\":\"50.00\"}"
# One member (a membership), per day, in dollars and tokens.
admin POST "/orgs/$org/budgets" \
  "{\"scope\":\"member\",\"membership_id\":\"$membership\",\"period\":\"daily\",\"limit_usd\":\"100.00\",\"limit_tokens\":20000000}"
```

A request must fit every budget that applies to it: the org's, its team's, and its member's. A member's budget for a period is worked out one measure at a time: a measure (`limit_usd` or `limit_tokens`) their own budget sets wins, and a measure it leaves unset comes from the team default for that period. So with the two examples above, a member with only a 20,000,000-token daily budget of their own is still held to the default's $50 a day; to lift a default measure for one member, set that measure in their own budget. A disabled own budget hands both measures back to the default. Setting a budget again adds a new version from `effective_from` (default now); history is kept. To remove a limit, disable it: `POST /orgs/{id}/budgets/disable` with the same `scope`, target and `period`.

## Choose how budgets are enforced

```sh
admin POST "/orgs/$org/policies" '{"enforcement":"strict","on_budget_exhausted":"block","on_store_unavailable":"block"}'
# A team can only make its own settings stricter than the org's.
admin POST "/orgs/$org/policies" "{\"team_id\":\"$team\",\"enforcement\":\"strict\"}"
admin GET "/orgs/$org/policy"   # what the gateways enforce now
```

- `enforcement`: `strict` (the default) holds each request's estimated cost before sending, so spend stays within about 5% of a cap; `loose` refuses only once a budget is used up, which is faster but can overshoot by whatever is in flight.
- `on_budget_exhausted`: `block` (403) or `alert` (let it through, flagged `over_limit`).
- `on_store_unavailable`: `allow` (keep serving from memory during a Postgres outage) or `block` (503). Use `block` with more than one gateway instance.
- `on_unpriced_model`: what to do with a model Garmr can't price. `hold_estimate` (the default) holds the estimate at the catalog's dearest rates and settles at the real cost; `block` refuses with 403.

## Negotiated prices

```sh
# 15% off every Anthropic model, from now (the demo seed already set 10%).
admin POST "/orgs/$org/price-overrides" '{"discount_ppm":150000}'
admin GET /catalog | jq '.models[0]'   # the built-in prices it applies to
```

A discount is in parts per million (100000 = 10%). `rates_usd_per_mtok` replaces a model's rates outright instead, for Anthropic only.

For another provider, name it with `provider`. It must be one this gateway is configured with prices for (else `422 unknown_provider`, so a typo isn't stored and silently ignored). An `openai_chat` provider (OpenAI, or a self-hosted vLLM or Ollama) takes a discount only: its prices have tiers, cached input and long-context rates that the five rate fields can't express, so an override with rates is `422 rates_not_supported`.

```sh
admin POST "/orgs/$org/price-overrides" '{"provider":"openai","discount_ppm":100000}'
admin GET "/catalog?provider=openai" | jq '.models[0].tiers.default'
```

`GET /catalog` shows Anthropic's prices; `?provider=<slug>` shows any configured provider's, in its format (`format`: `anthropic_messages`, or `openai_chat` with rates by service tier and `source` `hosted` or `configured`).

## Watch spend

```sh
admin GET "/orgs/$org/spend" \
  | jq '.data[] | {subject_kind, today: (.periods[] | select(.period == "daily") | .spent_usd)}'
```

Spend is read from the counters in one consistent snapshot: for the org, each team and each membership, for the current day, week and month. The counters always equal the ledger. Bill from these numbers, not the gateway's logs.

## Revoke or expire a key

```sh
key_id=$(jq -r .key.id key.json)
admin PATCH "/keys/$key_id" '{"expires_at":"2026-12-31T23:59:59Z"}'  # stops working then
admin POST "/keys/$key_id/revoke"                                   # stops within about a second
```

`"expires_at": null` clears an expiry. Revoking is final: a revoked key can't be changed or brought back. People and teams aren't deleted: archive them (`PATCH /members/{id}` or `/teams/{id}` with `{"archived": true}`), which stops their keys too. Removing a membership (`DELETE /memberships/{id}`) revokes its keys, for good: adding the member back restores the membership and its spend, not the keys.

## Read the audit log

Every change, from the seed or this API, is one audit row: who made it (`changed_by`: `seed`, `bootstrap-admin`, or `admin-key:<name>`), the request ID from the response's `x-garmr-request-id`, and the row before and after (`before`, `after`).

```sh
admin GET "/audit?limit=20" | jq '.data[] | {at, changed_by, action, entity_kind, entity_id}'
```

## Renamed names

Earlier releases called a member a developer, and spelled some request fields, budget scopes and paths after that word (and a policy's unpriced-model setting after "unknown model"). The old spellings are still read until Garmr 1.0: a call that uses one is logged as a warning, a body that spells one name both ways is a `400`, and every response uses the new names. [Deprecations](deprecations.md) lists each old name, what replaces it and what keeps its old name on purpose.
