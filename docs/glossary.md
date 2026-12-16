# Glossary

The words Garmr uses in its config, its API, its logs and these docs. Where an older release (or the database) says something else, the entry says so; [deprecations](deprecations.md) lists every old name that is still read.

## Who and what is limited

- **org**: the company. One org per deployment, so every request shares the org's counters. Budgets, policies and price overrides are set on it.
- **team**: a group inside an org. A team's budget caps its members' total, and its policy can only tighten the org's.
- **member**: a person or an agent that holds keys. Slugs name it in the config, the seed file and the admin API. Earlier releases called a member a developer, and the database still does: a member is a row of the `developers` table ([data model](data-model.md#schema-names-and-public-names)).
- **membership**: a member's place in one team. A key and a member's own budget attach to a membership, not to the member, so a member in two teams has a key and a budget per team. Removing a membership revokes its keys. A membership is not renamed (`membership_id`, `[[memberships]]`, `/memberships/{id}`).
- **key**: a credential. A *gateway key* (`sk-garmr-…`) belongs to a membership and is what a client sends to Garmr. An *admin key* (`sk-garmr-admin-…`) opens the admin API. A *provider key* is the one Garmr sends to a provider; clients never see it. Garmr stores only the SHA-256 of the first two.
- **budget**: a dollar limit, a token limit or both, for one period (daily, weekly or monthly, in UTC) at one scope: the `org`, a `team`, a `member` (one membership), a `key` (one gateway key, inside its member's budget, so a member can give each tool its own key and see spend by tool) or the `team_default_member` (every member of the team, for each measure, dollars or tokens, that their own budget for that period leaves unset). A request must fit every budget that applies to it.
- **end user**: someone an app serves through one gateway key, named per request by a *trusted key* with the `x-garmr-end-user` header (milestone 5b). Asserted by the key, never verified (that comes with milestone 6a's tokens); stored and logged only as the SHA-256 of what was sent. On first sight it gets its own budget (scope `end_user`) copied from the org's **end-user plan** (scope `end_user_plan`).
- **trusted key**: a gateway key allowed to name an end user (`trusted`, fixed when the key is issued). Any other key that names one is refused with `end_user_not_allowed`.
- **enforcement**: how a budget is checked before a request is sent, per org (a team can only tighten it). `strict` holds the request's estimate first, so spend stays near the cap; `loose` holds nothing and refuses only a budget that is already used up, so it can overshoot by what is in flight. The PRD and the README call them the **hard cap** (`strict`) and the **soft cap** (`loose`). The config, the API, the logs and the metrics keep the names `strict` and `loose`.
- **policy**: an org's rules for the cases a budget doesn't cover: `enforcement`, `on_budget_exhausted`, `on_store_unavailable` (an outage) and `on_unpriced_model`. Setting one again adds a new version; a team can have its own.
- **pre-flight cost** (an **estimate** read): what a request would be estimated at and hold, and whether it would be admitted now, asked of `POST /garmr/v1/estimate/messages` or `/garmr/v1/estimate/chat/completions` with the body the client would send. It holds, sends and records nothing, and is advisory: the real request is admitted afresh.

## Where requests go and what they cost

- **provider**: one upstream a request can go to: a slug, a wire format (`anthropic_messages` or `openai_chat`), a base URL and, usually, a key. Each is a `[[providers]]` entry in the config, or the `anthropic` provider that `ANTHROPIC_API_KEY` alone configures. A provider is configuration, not code.
- **unlisted**: a model no provider lists. A request for one is a `404` and is never sent, unless one `openai_chat` provider sets `unlisted_models = "forward"`. A question about routing.
- **unpriced**: a model nothing prices. The org's `on_unpriced_model` decides: `hold_estimate` (the default) holds the estimate at the catalog's dearest rates and settles at the real cost, or at $0 flagged `unpriced` when nothing ever prices it; `block` refuses with `403 model_not_priced`. A question about pricing: a model can be listed and unpriced, or unlisted and still priced (a dated snapshot of a listed model).
- **request kind**: what kind of request finished, as the usage log line's `kind` field shows it. Today every request is a `model_call` (`/v1/messages` or `/v1/chat/completions`); milestone 17's MCP gateway adds `tool_call`. Each finished request is one completed event of its kind, which metrics, the log line and the ledger each receive once.
- **model alias**: a name the operator configures for clients to send, in the config's `[aliases]` table, mapped to one to four targets, each `<provider slug>:<model>` that provider lists (`openai_chat` providers, so `/v1/chat/completions`, until milestone 8). A request naming it goes to its first target with `model` set to the target's, and is held, priced, recorded and settled as a request for that model. Trying the next target when one fails before the first byte comes later in milestone 5a. The name is matched exactly and may not be one a provider lists.
- **pinned alias**: an alias with one target, which never falls back to another provider. An alias with several targets tries the next when one fails before the first byte. A pinned alias whose provider can't be reached, or answers `429` or a `5xx`, fails with a retryable `503`, reason `alias_unavailable`, as does an alias whose every target failed that way.
- **extension**: operator code added as an `[[extensions]]` entry, with the capabilities it is granted. Milestone 5c ([ADR 0005](adr/0005-extensions-config.md)) opens the `policy` slot, for callouts; other slots are refused, naming the milestone that opens them.
- **callout**: an extension that runs as the operator's own HTTP service. Garmr sends it one `garmr-callout/v1` request per request, before any budget hold and before anything goes upstream, and it answers allow or deny ([callouts](callouts.md)). Milestone 5c.
- **`unknown_model`**: the ledger's name for a response model the price book doesn't list, with no `default_model` to price it. It is a stored value, so it keeps its name; it is not the old name of `unpriced`, and no input takes it.

## Reserved for milestone 8

[ADR 0006](adr/0006-one-model-many-providers.md) fixed four names, so milestone 8 adds them without renaming anything after the first public release. Two are configurable since milestone 5a (model alias and pinned alias, above); nothing reads or accepts these two yet.

- **canonical model**: one model however many providers serve it, named once (reserved, not configurable before milestone 8).
- **provider location**: one provider slug per location, such as `vertex-global` and `vertex-us-east5`, since locations can differ in price and quota. It adds no new concept (reserved, not configurable before milestone 8).

Until then a model name is exactly a name a provider lists.
