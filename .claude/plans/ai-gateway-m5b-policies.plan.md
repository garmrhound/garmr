# Plan: Milestone 5b, policies: rate limits, key budgets and end-user budgets

*Status: approved by Product on 2026-11-30 (stream B of the fast plan, after step B). Engineering may object on correctness or safety; anything else changes by a pull request to this file.*

Sources: the PRD's milestone 5 row; the competitor check of Apigee's AI gateway, item (1), taken and widened on 2026-11-21 (this closes the open question "Rate limits in tokens"); the self-serve portal decision of 2026-11-27, item A; the 4b plan's carried item "per-key endpoint limiting".

## Summary

5b fills the kernel's policy slot (5a slice 1) with the limits a team sharing one provider account needs before it trusts a gateway: rate limits in requests and tokens, budgets per key, and budgets per end user asserted by a trusted key. All of it is per instance until milestone 7 shares it across gateways; the docs say so.

## Depends on

5a slice 1 (the policy slot and the context). 5b's design and tests can start against slice 1's branch once it is approved; its code merges after slice 1. The 6 December target asks for 5b **in review**, not merged.

## Slices

### Slice 1: rate limits (box 2 days)

- Limits in **requests per minute and tokens per minute**, per key, per member and per team, on the policy slot, in the order allowlists → rate limits → guardrails → budgets (cheapest first; money is held only once everything else passes).
- **One shared per-provider tokens-per-minute ceiling**, refused before the provider would answer 429, so one team's burst can't spend the whole account's provider quota.
- Admission counts the request's estimate, settlement corrects it with the real tokens, as budgets do. A refusal is a retryable 429 in the route's error shape with `retry-after` and a new `ReasonCode` (`rate_limited`), never reusing a budget code.
- Config: limits in the seed and the admin API (policies), per-provider ceiling in `[[providers]]`; all admin changes are audited and are admin API routes.
- **Acceptance:** a token limit holds within one estimate's error under a 200-request burst (an integration test against the stub); the per-provider ceiling refuses before the stub's own 429; a settled request whose real tokens are below its estimate frees the difference within the same minute; per-instance behaviour stated in `docs/limitations.md`.
- **Kill rule:** if the token limit can't hold within one estimate's error by the end of the box, ship request-rate limits alone and keep tokens per minute open in the PRD.

### Slice 2: budgets per key (box 1 day; portal item A)

- A key may carry its own budget inside its member's, so a member can give each tool its own key and see spend by tool on one member budget.
- Per-key spend counters, beside the member's and team's, never a ledger read on a polled path. `GET /garmr/v1/budget` shows the key's own line.
- **Acceptance:** a key budget refuses before its member's does; spend shows per key in the admin API's spend read; the strict and loose rules apply unchanged.

### Slice 3: end-user budgets from a trusted key (box 1.5 days)

- A key marked trusted may assert an end user per request (a header); the end user's budget is created from a plan template on first sight; spend is reported by end user; an untrusted key asserting one is refused.
- End-user subjects are recorded as asserted, never verified (verified end users come with 6a's JWTs).
- **Acceptance:** first-sight creation under a burst creates one budget, not many (a concurrency test); an untrusted key's assertion is a 403 with its own reason code; the end user never appears in logs beyond its hashed ID.

## Review follow-ups

- **2026-12-16, slice 1 (`ag/m5b-1-rate-limits`):** implemented per-instance sliding-window RPM/TPM rate limits per key, member, team (migration `0013_rate_limits.sql`, seed `[[rate_limits]]`, admin API `/admin/v1/orgs/{id}/rate-limits` + `/disable`, audited) and per-provider `tokens_per_minute` in `[[providers]]`, `ReasonCode::RateLimited` (429 with `retry-after` in both shapes), RAII hold release on post-check refusal/disconnect and settlement correction within the same minute, and estimate-route preview without counting.
- **2026-12-16, slice 2 (`ag/m5b-2-key-budgets`):** implemented per-key budgets (`BudgetScope::Key`, `Target::Key`, migration `0014_key_budgets.sql`, 12 spend counters per request including `key`, key evaluated before member, `GET /garmr/v1/budget` key line, `GET /admin/v1/orgs/{id}/spend` per-key counters, seed `[[budgets]]` `scope = "key"`, admin API + OpenAPI).
- **2026-12-17, slice 3 (`ag/m5b-3-end-user-budgets`):** trusted keys (`keys.trusted`, fixed at issue; seed and admin API), `x-garmr-end-user` (hashed on arrival, at most 256 printable ASCII, one per request; untrusted → 403 `end_user_not_allowed`, new `ReasonCode`), `end_users` (migration `0015_end_user_budgets.sql`), budgets of scope `end_user_plan` (org template) and `end_user` (copied on first sight in one transaction, so a burst makes one), `end_user` spend counters and admin spend read, `end_user_hash` on the usage line. Not built: the estimate routes don't judge an end user's budget; ephemeral mode refuses trusted keys and plans.
