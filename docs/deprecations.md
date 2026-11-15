# Deprecations

Milestone 4b froze Garmr's vocabulary before 1.0: a person or an agent that holds keys is a **member** (earlier releases said "developer"), a model nothing prices is **unpriced** (earlier: "unknown"), and a policy that holds the estimate says `hold_estimate` (earlier: `charge_reservation`). The admin audit log's `actor` is `changed_by`, so "actor" stays free for the request's actor type. The [glossary](glossary.md) defines the words.

Every renamed name that Garmr reads as input still works until **Garmr 1.0**, in its old spelling, and says so. Output never uses an old name. This page is where the docs name the old ones; the schema in [data-model.md](data-model.md), the [ADRs](adr/README.md) and the PRD also keep the words of their day.

## Old names still read

| Old name | Use instead | Where | How it warns | Removed |
|---|---|---|---|---|
| `GATEWAY_CONFIG` | `GARMR_CONFIG` | environment variable | a warning at startup; `garmr check` lists it | Garmr 1.0 |
| `[upstream]` | a `[[providers]]` entry with `slug = "anthropic"` | config file | a warning once at load, even for an empty `[upstream]` table; `garmr check` lists it | Garmr 1.0 |
| `[metrics] per_developer` | `[metrics] per_member` | config file | a warning once at load; `garmr check` lists it | Garmr 1.0 |
| `[[developers]]` | `[[members]]` | seed file | a warning once at load; `garmr check` lists it | Garmr 1.0 |
| `developer = "…"` in `[[memberships]]`, `[[keys]]` and `[[budgets]]` | `member = "…"` | seed file | a warning once at load; `garmr check` lists it | Garmr 1.0 |
| `scope = "developer"` | `scope = "member"` | seed file; admin API budget bodies | seed: once at load. Admin API: a logged warning per call | Garmr 1.0 |
| `scope = "team_default_developer"` | `scope = "team_default_member"` | seed file; admin API budget bodies | as `scope = "developer"` | Garmr 1.0 |
| `on_unknown_model` | `on_unpriced_model` | seed file `[[policies]]`; admin API policy bodies | seed: once at load. Admin API: a logged warning per call | Garmr 1.0 |
| `charge_reservation` | `hold_estimate` | the value of the policy above, in the seed file and the admin API | as `on_unknown_model` | Garmr 1.0 |
| `/admin/v1/orgs/{id}/developers` (`GET`, `POST`) | `/admin/v1/orgs/{id}/members` | admin API path | a logged warning per call, and `Deprecation` and `Link` response headers | Garmr 1.0 |
| `/admin/v1/developers/{id}` (`PATCH`) | `/admin/v1/members/{id}` | admin API path | as the path above | Garmr 1.0 |
| `developer_id` | `member_id` | admin API body of `POST /teams/{id}/memberships` | a logged warning per call | Garmr 1.0 |

`ANTHROPIC_API_KEY` alone, with no `[upstream]` table, is not deprecated: it configures the `anthropic` provider with its defaults, and never warns.

### How a notice reads

- **Config and seed files.** One line per old name, each once however often the file uses it: `<old name> is deprecated: use <new name> (the old name is read until Garmr 1.0)`. `garmr serve` logs it as a warning when it loads the file (a seed file on every start, even when the database is already seeded and the seed is skipped), and `garmr check` prints it under its warnings. The log line has the old and the new spelling as the fields `deprecated` and `replacement`.
- **Admin API.** Every call that uses an old name logs one warning with the same two fields and the call's `request_id`. It never holds a value from the request: not the path's name or id, not the query, not the body. A call that got no further than the login (a missing or wrong token, `401`) logs no deprecation warning (the login's own rate-limited rejection line is unchanged).
- **Admin API paths** also answer with two headers, on every status the handler returns (a `2xx` and a `4xx` alike), but never on the `401` from the login:
  - `Deprecation: @1794787200`, the day the aliases were introduced (2026-11-16) as an [RFC 9745](https://www.rfc-editor.org/rfc/rfc9745) date.
  - `Link: </admin/v1/orgs/acme/members>; rel="successor-version"`, the request's own path on the new route. It is sent only when every character of that path is one RFC 3986 allows in a path (a letter, a digit, ``-._~!$&'()*+,;=:@/`` or a `%` and two hex digits); a path with a raw `"`, `|`, `\` or a non-ASCII character, or a `%` that isn't followed by two hex digits, gets the `Deprecation` header and no `Link`.

  There is no `Sunset` header: Garmr 1.0 has no date. The canonical routes send neither header. The [OpenAPI spec](admin-api.openapi.yaml) marks the two old paths `deprecated`.
- **Typos never suggest an old name.** A misspelt key in the config or the seed gets serde's "expected one of …" list without the deprecated spellings.

### One spelling per name

A document that spells one name both ways is refused, with a message that names both spellings and no value from the document:

| Surface | Refused when |
|---|---|
| Config | `[metrics]` sets both `per_member` and `per_developer`; the `anthropic` provider is set by both `[upstream]` and a `[[providers]]` entry |
| Seed | both `[[members]]` and `[[developers]]`; `member` and `developer` as keys anywhere; scope `member` and scope `developer`; scope `team_default_member` and scope `team_default_developer`; `on_unpriced_model` and `on_unknown_model`; `hold_estimate` and `charge_reservation` |
| Admin API | one body with both `member_id` and `developer_id`, or with both `on_unpriced_model` and `on_unknown_model` (a `400`) |

Different names are independent, so a half-migrated file still loads: `on_unknown_model = "hold_estimate"` is accepted with one notice (for the key), and `[[developers]]` next to `member =` with one (for the table). An old path with a new-named body is fine too.

## Renamed with no alias

These are output, and no input takes the old name, so nothing reads them as an alias. Anything that matches the old text must change when you upgrade.

| Surface | Old | New |
|---|---|---|
| Metrics label on `garmr_requests_total`, `garmr_spend_usd_micros_total`, `garmr_tokens_total` (only with `per_member = true`) | `developer` | `member` |
| Metrics refusal reason (`garmr_admission_refusals_total{reason}`) | `exhausted` | `budget_exhausted` |
| | `unpriceable` | `cost_not_estimable` |
| | `no_price_book` | `provider_not_priced` |
| Usage log line field | `developer` | `member` |
| Budget headers (`x-garmr-budget-remaining-usd-for`, `x-garmr-budget-remaining-tokens-for`, `x-garmr-budget-exhausted`) and `GET /garmr/v1/budget`'s `scope` | `developer`, as in `developer/daily` | `member`, as in `member/daily` (a team-default budget too) |
| Error text for a spent member budget | "daily budget exhausted for this developer" (and weekly, monthly) | "daily budget exhausted for this member" |
| Admin API responses | `developer_id` on a membership; budget scope `developer` and `team_default_developer`; policy key `on_unknown_model` and value `charge_reservation` | `member_id`; `member` and `team_default_member`; `on_unpriced_model` and `hold_estimate` |
| Admin API error text | "developer not found" and the like | "member not found" and the like |
| `GET /admin/v1/audit` | entity kind `developer`, action `developer.create` and `developer.update`, and the old names inside the documents | `member`, `member.create` and `member.update`, and the new names |
| `GET /admin/v1/audit`, each entry's key for who made the change | `actor` | `changed_by` (the values, `seed`, `bootstrap-admin` and `admin-key:<name>`, are unchanged) |
| `garmr keygen`'s seed entry, `garmr help`, seed error messages, and the seed-applied log line's count (`developers`) | developer | member (`members`) |

Prometheus sees these as new series: a counter restarts from zero under the new label, and the old series go stale. A dashboard, recording rule or alert that matches `developer`, `exhausted`, `unpriceable` or `no_price_book` needs the new name. So does a log query on the usage line's `developer` field.

## What keeps its name

- **The schema.** Tables, columns, `CHECK` values and constraint names keep the old words (`developers`, `developer_id`, `team_default_developer`, `policies.on_unknown_model`, `charge_reservation`, and the audit log's `admin_audit.actor` column and `garmr_actor` domain). [Data model](data-model.md#schema-names-and-public-names) maps each to its public name.
- **Stored audit rows.** `admin_audit` rows keep the schema vocabulary they were written with, whatever their age. `GET /admin/v1/audit` shows them translated, so a reader of the table sees `developer.create` where the API shows `member.create`.
- **Constraint names in error text.** A `409` or `422` from the admin API can name the constraint that refused the change, and four of them carry the old word: `developers_slug_unique`, `developers_email_format`, `developers_org_fk` and `memberships_developer_fk`. They are stable schema identifiers, the one place an old name still reaches an admin API response.
- **Membership.** `membership`, `membership_id`, `[[memberships]]` and `/memberships/{id}` are not renamed: a membership is a member's place in one team.
- **The ledger flag `unknown_model`.** It marks a settlement for a model the price book doesn't list, in `ledger_entries.flags`. Flags are stored values and keep their names.
- **The `upstream_*` names.** The reason codes `upstream_unavailable`, `upstream_timeout` and `upstream_error`, the log fields `upstream_status` and `upstream_request_id`, and the OpenAI error type `upstream_error` mean "the provider on the far side", not the `[upstream]` table. They are not renamed.
- **`strict` and `loose`.** The enforcement names are unchanged (the README calls them the hard cap and the soft cap; see the [glossary](glossary.md)).
