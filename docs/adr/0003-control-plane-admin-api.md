# ADR 0003: Organisations, keys and budgets are managed through an admin API backed by Postgres

- **Status:** Accepted
- **Date:** 2026-11-05
- **Milestone:** 2a (core), 2b (single sign-on, roles, tooling)

## Context

Budget management is Garmr's main feature. The PRD first said budget definitions would come from "a cache plus a backing API", meaning each customer would build an API for Garmr to call. Few will.

Organisations need to:

- change budgets often (top-ups, new teams) **without restarting** anything;
- know **who changed what**, and when;
- let **team managers** handle their own team, and **finance** read everything;
- add new developers without an entry per person, especially once logins come from the company's identity provider (milestone 7);
- manage budgets as code (Terraform, GitOps) eventually.

## Decision

A **control plane**, made of an admin API and Postgres, holds organisations, teams, developers, gateway keys, budgets, price overrides, policy settings and an audit log. The gateway reads them into an in-memory cache ([ADR 0002](0002-spend-ledger-postgres.md)).

**Data model** (complete from day one, so nothing needs migrating later):

- organisation → team → developer → gateway key. **The team charged is the key's team**, so a developer in several teams holds one key per team.
- A key has a status (active or revoked) and an optional expiry. Only its SHA-256 hash is stored.
- Budgets attach to a scope (organisation, team, team default per developer, or one developer), a period (daily, weekly or monthly, in UTC) and an effective date.
- **Limits are separate from spend.** Changing a limit never resets what has been spent.
- Every change writes an audit event: who, what, before and after.

**Budget layering:** a request must fit every budget that applies: the organisation cap, the team budget, and the developer's own budget. A developer without an override gets their team's default per-developer budget, so new developers need no setup.

**Security:**

- The admin API listens on a **separate port**, never on the developer-facing listener. It belongs on a private network.
- Admin credentials are entirely separate from gateway keys.

| | Milestone 2a | Milestone 2b and later |
|---|---|---|
| Admin login | A bootstrap admin token from the environment | Single sign-on (OIDC) for admins |
| Permissions | One admin role | Roles: org admin, team manager (can top up their own team), read-only finance |
| Tooling | The API, plus a seed file applied on first start | 2b: `garmr admin …` command line and budget import as code. 2c: a web UI. Later: a Terraform provider |
| Audit | Every change recorded | Export |

**Update (2026-11-06).** The roadmap was re-prioritised around any provider behind one budget model, with API keys as the security model for now. Milestone 2b ships **admin service keys** instead: issued and revoked through the admin API, each named in the audit log (`admin-key:<name>`). An admin key can do everything the bootstrap token can except issue admin keys: only the bootstrap token issues them, so a leaked key can't mint a replacement, while any admin key can revoke one, so a leak can be shut off without the bootstrap token. SSO, roles, the CLI and budget import are parked until after the admin UI (milestone 12). See the PRD's milestone table.

**Update (2026-11-17).** Single sign-on, roles and the web UI are not planned in this project ([ADR 0008](0008-what-stays-open.md)). The rest of this record stands.

## Consequences

- Budgets and keys change live, and revoking a key no longer needs a restart.
- The PRD's "backing API" becomes Garmr's own admin API.
- The admin API is a new attack surface. It gets its own listener, its own credentials and a security review in every milestone that touches it.
- A UI is now an expected follow-on. The PRD previously listed an admin UI as out of scope.

## Alternatives considered

| Option | Why not |
|---|---|
| Budgets in `gateway.toml`, read at startup | A restart for every top-up |
| A live-reloaded budget file | Good for budgets as code, but no per-role permissions and no audit of who changed what. Kept as a later import format |
| A backing API the customer builds | Hard to integrate, and few customers will build one |

> **Note (2026-12-14, the board's architecture decision `board-20261214-split-architecture`):** the control snapshot splits into an identity part (keys, memberships, grants), which both gateways read, and spending rules (budgets, policies, price overrides), which only the model gateway loads ([ADR 0009](0009-mcp-gateway.md) section 8). Both still load in one transaction and swap together. The admin API stays one surface for both gateways, every route in `docs/admin-api.openapi.yaml`, MCP's marked `x-garmr-feature: mcp`. In an MCP-only gateway the budget, policy and price-override routes still write and audit their rows; nothing enforces them until a model gateway runs.
