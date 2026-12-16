# Data model

Garmr keeps its control plane (who may call, and what they may spend) and its spend ledger in Postgres 15 or later. The schema lives in [`migrations/`](../migrations/), embedded in the binary and applied at startup. The design behind it is in [ADR 0002](adr/0002-spend-ledger-postgres.md) and [ADR 0003](adr/0003-control-plane-admin-api.md).

## Tables

These are the schema's own names: a member is a row of `developers`, and [the public names](#schema-names-and-public-names) are mapped below.

```mermaid
erDiagram
    orgs ||--o{ teams : has
    orgs ||--o{ developers : has
    teams ||--o{ memberships : "has members"
    developers ||--o{ memberships : "belongs via"
    memberships ||--o{ keys : holds
    orgs ||--o{ budgets : "versions of"
    orgs ||--o{ policies : "versions of"
    orgs ||--o{ price_overrides : "versions of"
    memberships ||--o{ ledger_entries : charged
    keys ||--o{ ledger_entries : "used by"
    price_overrides ||--o{ ledger_entries : "priced with"
    orgs ||--o{ allowlist_grants : grants
    teams |o--o{ allowlist_grants : "may name"
    developers |o--o{ allowlist_grants : "may name"
    keys |o--o{ allowlist_grants : "may name"

    orgs {
        uuid id PK
        slug slug UK
        name name
        timestamptz archived_at
    }
    teams {
        uuid id PK
        uuid org_id FK
        slug slug "unique per org"
    }
    developers {
        uuid id PK
        uuid org_id FK
        text email "optional"
    }
    memberships {
        uuid id PK
        uuid org_id FK
        uuid team_id FK
        uuid developer_id FK
        timestamptz removed_at
    }
    keys {
        uuid id PK
        uuid membership_id FK
        bytea key_sha256 UK "32 bytes, never the key"
        text status "active or revoked"
        timestamptz expires_at
    }
    budgets {
        uuid id PK
        text scope "org, team, team_default_developer, developer, key, end_user_plan, end_user"
        text period "daily, weekly, monthly"
        bigint limit_micros
        bigint limit_tokens
        timestamptz effective_from
    }
    policies {
        uuid id PK
        uuid team_id "null means org-wide"
        text on_store_unavailable
        text on_budget_exhausted
        text on_unknown_model
        text enforcement "strict or loose"
    }
    price_overrides {
        uuid id PK
        text provider "such as anthropic"
        text model "null means every model of the provider"
        bigint version UK
        bigint input_micros "and four more rates"
        int discount_ppm
    }
    ledger_entries {
        text request_id PK
        text kind PK "reserve or settle"
        text provider
        text enforcement "strict or loose"
        timestamptz started_at
        bigint amount_micros
        bigint tokens
        text upstream_request_id "settle only"
        jsonb usage_detail "settle only"
    }
    spend_counters {
        text subject_kind PK "org, team, membership, key, end_user"
        uuid subject_id PK
        text period PK
        date period_start PK
        bigint spent_micros
        bigint spent_tokens
    }
    admin_audit {
        bigint id PK
        text actor
        text action
        jsonb before
        jsonb after
    }
    admin_keys {
        uuid id PK
        name name UK
        bytea key_sha256 UK "32 bytes, never the key"
        text status "active or revoked"
        timestamptz expires_at
    }
    allowlist_grants {
        uuid id PK
        uuid org_id FK
        text principal_level "org, team, member or key"
        uuid team_id "team and key grants"
        uuid developer_id "member grants"
        uuid membership_id "key grants"
        uuid key_id "key grants"
        text target_domain "only mcp so far"
        slug server_slug
        text target_kind
        text target_name
        timestamptz revoked_at
    }
```

`admin_keys` stand apart: they are credentials for the admin API, not part of any org, and the gateway never reads them.

`allowlist_grants` (migration 0009) are the allowlist: one row per grant of a target to an org, team, member or key (`principal_level`, with only that level's id columns set), and `created_at`, `created_by`, `revoked_at`, `revoked_by`. A grant is revoked, never deleted or edited, and stays revoked; at most one active grant exists per principal and target (`allowlist_grants_active_unique`). The only target domain the schema accepts so far is `mcp` (milestone 17, whose code is compiled only with a build feature that is off by default, so a default build never reads or writes the table); milestone 6a is to add model allowlists to the same table. Every insert or revocation sends the control-plane change notice. Constraints: `allowlist_grants_pkey`, the foreign keys `allowlist_grants_org_fk`, `_team_fk`, `_developer_fk`, `_membership_fk` and `_key_fk` (each carrying the org or membership, as every link does), `allowlist_grants_principal_level_known`, `allowlist_grants_principal_matches_level`, `allowlist_grants_target_domain_known`, `allowlist_grants_server_slug_not_sentinel`, `allowlist_grants_target_kind_known`, `allowlist_grants_target_name_bounded`, `allowlist_grants_mcp_target_shape`, `allowlist_grants_revoked_pair`, `allowlist_grants_revoked_after_created`; indexes `allowlist_grants_active_unique`, `allowlist_grants_by_org_active`.

Migration 0014 (milestone 5b, slice 2) adds key budgets: `budgets.key_id` and the scope `key` (with `team_id` and `membership_id` also set, and the key of that membership, `budgets_key_fk`), and the `spend_counters` and `budget_claims` subject kind `key`, so each request counts against twelve counters (org, team, membership and key, each daily, weekly and monthly). A key budget sits inside its member's: it is checked first, so it refuses before the member's.

Migration 0015 (milestone 5b, slice 3) adds end users: `keys.trusted` (whether a key may name an end user; fixed when the key is issued) and the table `end_users`, one row per org and end user a trusted key named (`external_id_hash`, the SHA-256 of what was sent, never the identifier itself; `asserted`, always true until milestone 6a verifies end users; `first_seen_at`), never updated or deleted (`end_users_no_update`, `end_users_no_delete`, `end_users_no_truncate`). Budgets gain the scopes `end_user_plan` (the org's template, no ids) and `end_user` (one end user's own, `end_user_id`, linked within the org by `budgets_end_user_fk`), and `spend_counters` and `budget_claims` the subject kind `end_user`, so a request naming an end user counts against fifteen counters. On an end user's first request the gateway writes its row and a copy of each plan period in force, in one transaction (`created_by` `end_user_plan`); a burst of first requests waits on `end_users_org_hash_unique` and makes one of each. Constraints: `end_users_hash_len`, `end_users_asserted_only`, `end_users_org_hash_unique`, `end_users_org_id_unique`.

Migration 0010 added a `tool_calls` measure (`budgets.limit_tool_calls`, `spend_counters.spent_tool_calls`, `budget_claims.claim_tool_calls`, `ledger_entries.tool_calls`) and migration 0011 drops all four again, with their constraints, restoring `budgets_enabled_has_limit` and `budget_claims_something_claimed` to their earlier definitions; so the schema has no `tool_calls` column. Before dropping them, 0011 disables any enabled budget that capped only tool calls (it turns `budgets_no_update` off for that one statement, in the migration's transaction) and deletes any claim on tool calls alone.

`gateway_heartbeats` stand apart too: one row per running gateway (`gateway_id`, a new id each start; `started_at`; `last_seen`, on Postgres's clock), written by each gateway's spend resync about once a second and deleted after a week unseen. Two-zone strict admission (milestone 5a, [ADR 0007](adr/0007-admission-from-memory.md)) reads them to count the live gateways when `[database] two_zone_strict` is on. Constraints: `gateway_heartbeats_pkey`, `gateway_heartbeats_seen_after_start`, `gateway_heartbeats_live_for_positive`.

`budget_claims` belong to them: one row per gateway and budget (a spend counter: `subject_kind`, `subject_id`, `period`, `period_start`), with `claim_micros` and `claim_tokens` (`NULL` for a measure the budget didn't cap when the claim was written) and `written_at`. Under the hard cap with `[database] two_zone_strict` on (off by default), a gateway admits from memory for a budget only within its claim ([ADR 0007](adr/0007-admission-from-memory.md), Decision 3). A claim is written, renewed or shrunk in one transaction that creates and locks the counter and checks counter + every other live claim + the new claim against the cap. A claim counts while its gateway's heartbeat is within that heartbeat's own window (`gateway_heartbeats.live_for_ms`, written by each resync; a heartbeat without one, from a gateway that predates claims, takes no part), on Postgres's clock. A dead gateway's claims are deleted by the next claim on the budget, all of them when its lapsed heartbeat is written again, and with the heartbeat row. A hard-cap admission through Postgres counts every live claim on its twelve counters beside their spend, in one statement inside its reservation transaction after the counters are locked, and deletes the dead ones there (a live claim unbounded in a measure the budget now caps refuses with a retryable 503 until renewed). Claims are written, renewed and released by each gateway's spend resync while `two_zone_strict` is on (`store::two_zone`, through `store::claims`); with it off, nothing writes them. Constraints: `budget_claims_pkey`, `budget_claims_gateway_fkey` (on delete cascade), `budget_claims_micros_not_negative`, `budget_claims_tokens_not_negative`, `budget_claims_something_claimed`, and from migration 0012 `budget_claims_subject_kind_known` and `budget_claims_period_known` (the counters' own subject kinds and periods); index `budget_claims_by_counter`.

`request_decisions` stand apart as well (milestone 5a slice 5): one best-effort row per request (`request_id`, the gateway's `req_garmr_` ID; `recorded_at`, on Postgres's clock; `decisions`, a JSON array with one element per phase: phase, outcome, provider slug, reason code, upstream status, alias name and time, never request or response text) for the admin lookup `GET /admin/v1/requests/{id}`. Rows are written after the request ends by a writer of their own, never in the ledger's transaction, and deleted after `[database] decision_retention_days` (default 0, which stores no new rows and deletes none: storing is opt-in; so rows already stored stay until a gateway with retention above 0 expires them or an operator runs `TRUNCATE request_decisions`). A row can be missing (dropped under back-pressure or on a failed write, not written by the end of a graceful shutdown's deadline (the writer flushes what is queued beside the ledger's flush, and drops and counts what it can't), lost to a crash or a killed process, expired, from a gateway in ephemeral mode, or lost in a database crash: the writer gathers up to 50 ms of requests into one insert and commits without waiting for the WAL flush, so its rows never slow the ledger's), so no row never means no request. Constraints: `request_decisions_pkey`, `request_decisions_id_shape`, `request_decisions_is_array`, `request_decisions_bounded`; index `request_decisions_by_age` (btree: rows are deleted all the time, so their pages don't stay in time order).

- **The team charged is the key's team.** A key belongs to a membership (one member in one team), so a member in two teams has a key per team and a member budget per team.
- **Every link carries the org.** Foreign keys such as `memberships (org_id, team_id) → teams (org_id, id)` make a cross-org link impossible: a membership, budget, policy or ledger entry always points at rows of a single org.
- **Limits are separate from spend.** `budgets` hold limits; `spend_counters` hold what was spent, keyed by subject and period, never by budget version. A new limit never resets spend.
- **Versions, not edits.** A budget, policy or price override is changed by inserting a row with a later `effective_from`. The one in force at an instant is the latest at or before it.
- **Money** is integer micro-USD (`Micros`), rates are micro-USD per million tokens, and discounts are parts per million.
- **Keyed by provider as well as model.** More providers come later (Bedrock, Vertex AI, open models), and the same model has different IDs and prices on each. A price override names its provider, and every ledger entry names the provider that served it. The common usage columns fit every provider; anything provider-specific beyond them goes in a settle's `usage_detail` (a small JSON object), not in new columns. OpenAI Chat settles write their reasoning and audio counts, the reported tier and the pricing notes there (the keys are in [usage accounting](usage-accounting.md#what-a-settle-entry-records-beyond-the-counts)); Anthropic settles leave it `NULL`. The constraint checks only the shape (an object under 4 KiB), so a new key needs no migration.
- **Garmr enforces budgets; providers bill.** Amounts here are what Garmr counts against budgets.

## Schema names and public names

The schema keeps the names it was created with: migrations are append-only, so a name is never changed. The config, the admin API, the logs and these docs use the words of the vocabulary freeze (milestone 4b; see the [glossary](glossary.md)). The admin service maps between them at the edge: it writes the schema's words, the API shows the public ones, and `GET /admin/v1/audit` translates stored audit rows when it reads them, whatever their age. A member is a row of `developers`.

| Schema (stored) | Public name | Notes |
|---|---|---|
| table `developers` | member | the ERD above shows the table |
| `memberships.developer_id` | `member_id` | in the admin API's bodies and responses |
| `budgets.scope` value `developer` | scope `member` | `budgets_scope_known` |
| `budgets.scope` value `team_default_developer` | scope `team_default_member` | `budgets_scope_known` |
| `rate_limits.scope` value `developer` | scope `member` | `rate_limits_scope_known` |
| column `policies.on_unknown_model` | `on_unpriced_model` | `policies_on_unknown_model_known` |
| `policies.on_unknown_model` value `charge_reservation` | `hold_estimate` | the value `block` keeps its name |
| `admin_audit.entity_kind` value `developer` | `member` | shown translated |
| `admin_audit.action` values `developer.create`, `developer.update` | `member.create`, `member.update` | shown translated |
| column `admin_audit.actor` (domain `garmr_actor`) | `changed_by` | the entry's key in `GET /admin/v1/audit`; the values are shown as stored. "Actor" is kept for the request's actor type |
| keys and values inside `admin_audit` documents: `developer_id`, `on_unknown_model`, `charge_reservation`, a budget's `scope` | the public names above | shown translated |
| constraints `developers_slug_unique`, `developers_email_format`, `developers_org_fk`, `memberships_developer_fk` | not renamed | named in the admin API's `409` and `422` text, the one place a schema word reaches a response |
| `ledger_entries.flags` value `unknown_model` | not renamed | a response model the price book doesn't list; the public word for the case is "unpriced" |

[Deprecations](deprecations.md) lists the old input names that are still read.

## A request in the ledger

How a request is admitted depends on its `enforcement` policy: the org's (default strict), unless the team asks for stricter. A team can only tighten: the org cap is enforced under the org's own policies, and a team's budgets (and its requests' strategy) under the stricter of the org's and the team's settings.

```mermaid
sequenceDiagram
    participant G as Gateway
    participant L as ledger_entries
    participant C as spend_counters
    alt strict (default)
        G->>C: lock the 12 counters (org, team, membership, key × day, week, month), in key order
        G->>G: refuse (403) if the estimate doesn't fit a limit
        G->>C: add the estimate to all 12
        G->>L: insert reserve (request_id, started_at, amount held, provider, strict)
    else loose
        G->>C: read the 12 counters
        G->>G: refuse (403) only if a limit is already used up
    end
    Note over G: request runs
    alt strict
        G->>L: insert settle (same ids, start, provider and strategy, final amount, usage)
        G->>C: add final − held to the same 12 counters
    else loose
        G->>L: insert reserve (amount 0) and settle together
        G->>C: add final to the same 12 counters
    end
    opt strict, no settle within 72 hours (a crash, a lost settlement)
        G->>L: hold reaper: insert settle at the reserve's amount, outcome and flag hold_expired
        Note over C: counters unchanged: final − held is 0
    end
```

Both inserts are idempotent: `(request_id, kind)` is the primary key, so a replayed reserve or settle is ignored and its counter change skipped. Spend counts against the periods the request **started** in. A strict hold stays at its estimate until settlement, when the difference is applied; a loose request's reserve is 0, and its settle adds the real amount.

A strict hold that never gets its settle (the gateway crashed between the two, or its settlement was lost and logged) is closed by the hold reaper (`store::reaper`) once it is 72 hours old: a settle at the reserve's amount and tokens, outcome and flag `hold_expired`, so every strict reserve it reads ends with exactly one settle. The counters already hold the estimate, so nothing moves. The reaper reads the ledger by insert time through the BRIN index `ledger_entries_at_brin`, the one index not built by a migration: the reaper builds it concurrently at runtime, so no rollout deadlocks on it (see [operations](operations.md#expired-holds)).

## Rules the database enforces

These hold whoever writes: the gateway, the admin API, the seed or someone in `psql`. They guard against bugs and mistakes, not against the tables' owner, who can drop a trigger; restricted grants for the runtime role are the next layer (a plan follow-up).

| Rule | Enforced by | Error |
|---|---|---|
| No row is ever deleted or truncated, in the control tables (`orgs`, `teams`, `developers`, `memberships`, `keys`, `budgets`, `policies`, `price_overrides`, `admin_keys`, `allowlist_grants`), the ledger, the counters and the audit log | `BEFORE DELETE` / `BEFORE TRUNCATE` triggers on those tables (not on `gateway_heartbeats`, `budget_claims` or `request_decisions`, whose rows are deleted by design) | `GR001` |
| The ledger, audit log, budgets, policies and price overrides are never updated | `BEFORE UPDATE` triggers | `GR001` |
| Orgs, teams, members, memberships, keys and admin keys change only in listed columns (names, `archived_at`, `removed_at`, key `status`/`expires_at`/`revoked_at`, admin key `status`/`revoked_at` only) | `garmr_allow_changes_to(...)` allow-list triggers | `GR001` |
| A revoked key or admin key stays revoked | `keys_stay_revoked`, `admin_keys_stay_revoked` | `GR001` |
| A spend counter keeps its subject and period | `spend_counters_keep_identity` (`UPDATE OF`, so the hot path never fires it) | `GR001` |
| No cross-org or cross-team links | Composite foreign keys | 23503 |
| A settle matches its reserve (same org, team, membership, key, start time and strategy; the provider may differ since migration 0008, as an alias that fell back is settled by the provider that answered) | `ledger_entries_settle_matches_reserve` trigger | 23503 |
| A provider is a lowercase slug | `price_overrides_provider_format`, `ledger_entries_provider_format` | 23514 |
| An override version starts once per provider and model | `price_overrides_one_version_per_provider_start` | 23505 |
| A strategy is `strict` or `loose`; the provider's request ID is short and plain; usage details are one small object; both only on a settle | `policies_enforcement_known`, `ledger_entries_enforcement_known`, `ledger_entries_upstream_request_id_format`, `ledger_entries_usage_detail_shape`, `ledger_entries_settle_only_fields` | 23514 |
| A key hash is 32 bytes and unique | `keys_sha256_length`, `keys_sha256_unique`, `admin_keys_sha256_length`, `admin_keys_sha256_unique` | 23514, 23505 |
| An admin key's name is unique and a plain identifier (lowercase letters, digits, `.`, `_`, `-`; at most 100), so the `admin-key:<name>` it is audited under can't pass for another; its revoke time matches its status; it expires after it was made | `admin_keys_name_unique`, `admin_keys_name_format`, `admin_keys_revoked_at_matches_status`, `admin_keys_expiry_after_creation` | 23505, 23514 |
| A budget's target matches its scope | `budgets_target_matches_scope` | 23514 |
| A key budget names a key of its own membership (migration 0014) | `budgets_key_fk` | 23503 |
| Amounts, token counts and limits are 0 to 10^15; spend never goes negative | Range CHECKs | 23514 |
| Weekly counters start on a Monday, monthly ones on the 1st | `spend_counters_period_start_aligned` | 23514 |
| Names, labels and the audit log's callers are safe to display: no control, invisible, bidi or line-separator characters, no edge spaces | `garmr_is_display_text()` | 23514 |
| Audit documents never contain a key hash and stay under 16 KiB | `admin_audit_no_key_hashes`, `admin_audit_documents_size` | 23514 |

`GR001` is `store::FORBIDDEN_CHANGE_SQLSTATE`. Every constraint is named, so an error says which rule refused.

## Change notices

A statement-level trigger on each control table runs `pg_notify('garmr_control', <table name>)`. Postgres delivers it only when the transaction commits, and folds repeats in one transaction into one. Each gateway listens and reloads its in-memory snapshot of keys, budgets, policies and overrides, so authentication never reads the database. Notices are lost while a listener is disconnected, so the gateway also reloads on reconnect and on a timer. The ledger, counters and audit log never notify: they are written on the request path. Admin keys never notify either: only the admin API reads them, straight from Postgres on each request, so a revoked admin key is refused on its next use.

## Changing the control plane

Every change goes through the admin service (`src/admin/`): the admin API and the seed file both call it. Each change runs in one transaction (a savepoint inside a caller's transaction) and writes exactly one `admin_audit` row in it, built from an explicit list of fields, so the audit log can never hold a key hash. The service refuses to create anything under an archived org, team or member or a removed membership, or to restore anything under an archived org. Removing a membership revokes its keys in the same change; adding the member back restores the same membership (its spend carries on), not its keys. A membership holds at most 100 active keys. A key's label and an admin key's name may not be a hyphenated UUID (`keys_label_not_uuid`, `admin_keys_name_not_uuid`, a 400 `invalid_request` from the admin API), so the admin API can read a path segment in that form as an id and anything else as a name; slugs already can't take that form (`garmr_slug_format`). These two are the service's rules, not the schema's: a row written in `psql` can still have such a label, and is then reachable by id only. Version writes (budgets, policies, price overrides) run one at a time per org, and a version without an explicit start begins at the moment it is written.

The seed file ([`config/seed.example.toml`](../config/seed.example.toml)) is checked in full before anything is written, then applied in one transaction, recorded as changed by `seed`, only while the database has no orgs. An advisory lock makes gateways that start together seed once.

## Changing the schema

Migrations are append-only and expand-only (see [`migrations/README.md`](../migrations/README.md)): a new migration only adds tables, nullable or defaulted columns and indexes, or swaps a named constraint for a looser one. Never edit a committed migration.
