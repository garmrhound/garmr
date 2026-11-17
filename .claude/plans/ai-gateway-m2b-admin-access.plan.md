# Plan: Milestone 2b: Admin service keys

**Source PRD**: `.claude/prds/ai-gateway.prd.md`
**Selected Milestone**: 2b. Admin service keys (re-scoped 2026-11-06)
**Complexity**: Small to Medium (security-sensitive: credentials on the admin listener)
**Status**: Complete (2026-11-06).

## Summary

Today the admin API has one shared bootstrap token. It can't be revoked without a restart, and the audit log can't tell admins apart. 2b adds admin service keys: issued, listed and revoked through the admin API, all with the org-admin role. Each key is hashed at rest and shown once. Audit rows name the key that made each change. The bootstrap token stays as break-glass.

Everything else from the earlier 2b plan moves to after milestone 12: budget import, team-manager and finance roles, dry-run previews, SSO, the admin CLI, MCP and audit export.

*Note (2026-11-17): team-manager and finance roles and SSO are now planned for the commercial add-on, not this project; read-only admin keys are planned in milestone 6a ([ADR 0008](../../docs/adr/0008-open-source-promise-and-commercial-add-on.md)).*

## Decisions

1. **One role.** Every admin key has `org_admin`. Roles are added with milestone 12 if they're still needed.
2. **Key format and storage** follow gateway keys: a prefix (`garmr_adm_`), random bytes, SHA-256 at rest, shown once.
3. **Audit actor** is the key's name, stored as `key:<name>` in the existing `actor` column. No schema change to the audit table.
4. **Keys have an optional expiry**, and revocation takes effect on the next request (admin calls read Postgres; no cache).
5. **The bootstrap token is still accepted** and is audited as `bootstrap-admin`.

## Scope

**In**
- Migration: `admin_keys` table with named constraints.
- Admin API: issue, list (no secret, no hash), revoke.
- Admin auth accepts the bootstrap token or a valid admin key.
- Tests, OpenAPI, a short `docs/admin-api.md` section, README "Not there yet" update, PRD row.

**Out (after milestone 12)**
- Roles other than org admin.
- Budget import as code, dry runs, audit export.
- SSO, `garmr admin` CLI, MCP.
- Binary split and separate Postgres roles (milestone 11).

## Patterns to Mirror

| Category | Source | Pattern |
|---|---|---|
| Gateway keys | `src/keygen.rs`, `config::Secret` | Random, prefixed, SHA-256 at rest, shown once |
| Admin login | `src/admin_api/auth.rs` `require_admin` | Single header, constant-time compare, throttled log |
| Service layer | `src/admin/keys.rs`, `src/admin_api/keys.rs` | Create returns the secret once; one audit row per change |
| Schema tests | `tests/schema/` | Assert constraint names |
| Admin API tests | `tests/admin_api/` | Drive the real router |

## Tasks

Each task is test-first (RED, then GREEN) with Arrange-Act-Assert tests. 🔒 marks a task that also gets the `security-reviewer` pass.

### Task 1: Schema for admin keys 🔒
- **Action**: migration creating `admin_keys` (id, name, token_sha256, created_by, created_at, expires_at nullable, revoked_at nullable). Constraints named: `admin_keys_name_unique`, `admin_keys_token_sha256_unique`, `admin_keys_expiry_check` (expiry after creation).
- **Mirror**: the 2a migrations; `tests/schema/`.
- **Validate**: a schema test per constraint name; the migration applies to a 2a database.

### Task 2: Authenticate with a bootstrap token or an admin key 🔒
- **Action**: `require_admin` also accepts `Bearer garmr_adm_…`. The prefix is checked before the lookup. The SHA-256 is looked up; a revoked or expired key gets 401. The audit actor is `key:<name>` for keys and `bootstrap-admin` for the bootstrap token.
- **Mirror**: `src/admin_api/auth.rs`.
- **Validate**: a gateway key gets 401; a revoked key gets 401 on the next request; an expired key gets 401; the bootstrap token still works; the token never appears in logs (capture test).

### Task 3: Issue, list and revoke admin keys 🔒
- **Action**: `POST /admin/v1/admin-keys` returns the key once; `GET /admin/v1/admin-keys` pages and omits the secret and hash; `POST /admin/v1/admin-keys/{id}/revoke`. Each change writes one audit row.
- **Mirror**: `src/admin_api/keys.rs` (create returns the key once).
- **Validate**: a new key works at once; it is refused after revoke; the hash appears in no response or audit row; each change adds exactly one audit row naming the acting key.

### Task 4: OpenAPI and docs
- **Action**: add the three routes to `docs/admin-api.openapi.yaml` (the equality test must pass); a short section in `docs/admin-api.md`; README "Not there yet" updated; PRD row marked complete when done.
- **Validate**: the OpenAPI equality test passes.

### Task 5: Review and checkpoint
- **Action**: `/rust-review` and `security-reviewer` in parallel. Fix CRITICAL and HIGH. Record deferrals under "Review follow-ups".
- **Validate**: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo llvm-cov --fail-under-lines 80` and `cargo deny check` all pass.

## Validation

```bash
docker compose up -d --wait postgres && export DATABASE_URL=postgres://garmr:garmr@127.0.0.1:5432/garmr
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check
```

## Progress (2026-11-06)

Tasks 1–5 done, test-first, and reviewed.

- **Task 1:** `migrations/0004_admin_keys.sql`. Beyond the plan: `admin_keys_name_length` (at most 100 characters, so `admin-key:<name>` fits the 200-character actor), the gateway keys' allow-list and stay-revoked triggers reused, and `admin_keys_no_delete`/`admin_keys_no_truncate` (the data model says no table loses rows). 11 schema tests. `docs/data-model.md` updated.
- **Task 2:** `require_admin` takes `AdminState`, compares the bootstrap token first (constant time, no database), and looks up only admin-key-shaped tokens; a lookup failure is an error response, never a login. The caller becomes an `Actor` request extension, passed to all 15 writing handlers.
- **Task 3:** `src/admin/admin_keys.rs` (service), `src/admin_api/admin_keys.rs` (handlers), `queries::list_admin_keys`. 6 service tests, 7 HTTP tests, and a log-capture test (no secret or hash logged, including when the lookup fails).
- **Task 4:** OpenAPI (kept equal to the router by its test), `docs/admin-api.md`, `docs/operations.md`, `docs/architecture.md`, README (known gaps, API table, roadmap renumbered to the re-prioritised PRD), CLAUDE.md module map, an update note in ADR 0003.
- **Changed from the plan:** the prefix is `sk-garmr-admin-` (same style as gateway keys' `sk-garmr-`; a gateway key can't match it because `m` isn't hex), and the audit actor is `admin-key:<name>` rather than `key:<name>`, so it can't be read as a gateway key.
- **Validation:** fmt, clippy (`-D warnings`), all tests, coverage 96.2% lines (new files 98–100%), `cargo deny` all pass.
- **Follow-up, not 2b:** other docs (`docs/operations.md`, `docs/clients.md`, `docs/usage-accounting.md`, `docs/README.md`) still use the old milestone numbers; ADRs keep theirs as dated records.

### Review (Task 5)

`/rust-review` and `security-reviewer` in parallel. No CRITICAL or HIGH; nothing fails open. Fixed, test-first:

- **Look-alike names could forge the audit actor** (security LOW): `admin_keys_name_format` (`^[a-z0-9][a-z0-9._-]{0,99}$`) replaces the length check, so `cі-bot` (Cyrillic `і`) or `admin-key:ci` can't be a name.
- **Any `sk-garmr-admin-…` token cost a lookup** (both reviews): `is_admin_key_shaped` (prefix plus exactly 64 lowercase hex) runs before a connection is taken; a test with Postgres down proves a malformed token gets 401, not a database error.
- **`expires_at` could change by hand** (security LOW): dropped from the allow-list; set once at issue.
- **Test gaps** (Rust MEDIUM, LOW): unknown and near-miss keys get 401; an admin key in `x-api-key`, with `Basic`, or in two headers gets 401; with Postgres down the bootstrap token still works and a real key gets 500, never 401; the flow test now runs every write route twice, as the bootstrap token and as an admin key, checking the actor each time; the over-claiming test name fixed.

Review follow-ups (deferred, documented):

- **Well-formed made-up keys still cost one indexed lookup**, so a flood can fill the admin API's 8 slots (`503 busy`). Rate limits are milestone 7; the admin port should stay private. README and operations say so.
- **A request already let in finishes after its key is revoked** (within the 10 s admin limit). Documented in `docs/admin-api.md`.
- **Stringly typed `status`**, plain-text 500 if the login middleware were ever missing, paging by random UUID: as for gateway keys; not changed.
- **A leaked admin key could mint a backdoor that outlives its own revocation** (both reviews, MEDIUM). Decided with the maintainer (2026-11-06): only the bootstrap token issues admin keys (an admin key gets 403 `permission_error`); any admin credential revokes one, so a leak can be shut off at once. `Actor` became an enum (`Bootstrap`, `AdminKey { name }`) so the check is on the kind, not a string. Tests: an admin key's issue is refused with nothing written; a colleague's key revokes a leaked one, audited under the colleague.

## Acceptance
- [x] Admin keys issue, list and revoke through the admin API
- [x] A revoked or expired key is refused on the next request
- [x] Audit rows name the acting key
- [x] No secret or hash in responses, logs or audit rows
- [x] Bootstrap token still works
- [x] Tests, coverage, `cargo deny` and reviews pass
