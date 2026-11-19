# ADR 0008: What stays open

- **Status:** Accepted
- **Date:** 2026-11-17
- **Milestone:** before the first public release (v0.1.0); requirements for milestones 5 and 6a

## Context

[GOVERNANCE.md](../../GOVERNANCE.md#commitments) makes promises to users and contributors that "can be made stronger, never weaker". One of them is the list of what stays in the open-source project. Until this decision it read:

> **What stays open.** Everything needed to enforce and audit spend stays in the open-source project: budgets at every level, hard and soft caps, the ledger, pricing and overrides, routing and fallback, rate limits, single sign-on and roles, the admin API and UI, metrics and export, and the extension contract. Some of these are not built yet. If a paid offering ever exists, it will be hosting, support or a separate product, never one of these features taken out or held back.

That list left out things that are needed to enforce and audit spend: the audit log of admin changes, the caller identity a budget is enforced against, and a way to give someone read access to the admin API without the power to change it.

The repository has not been public. No release has been tagged except a release candidate, and nobody outside the project has relied on the list. Once the repository is public, a change to the list can only make it stronger, as GOVERNANCE.md says. So the list had to be right before the first public release.

## Decision

The project decided on 17 November 2026 to set the list of what stays open, and amended it the same day to add the audit log of admin changes, read-only admin keys and a Trademark commitment.

**What stays open, permanently** (word for word, in GOVERNANCE.md, the README and the PRD):

> Everything needed to enforce and audit spend: dollar and token budgets at every level (org, team, member, end user), hard and soft caps, the ledger and the audit log of admin changes, pricing and overrides, routing and fallback, rate limits, caller identity needed to enforce budgets (gateway keys and IdP token validation), the admin API with full and read-only admin keys, metrics and export, and the extension contract.

Single sign-on for people with roles, and an admin UI, are not planned in this project.

Garmr has no private hooks, no licence checks and no telemetry.

**Trademark** (a GOVERNANCE.md commitment, from the amendment): "Garmr" and the hound logo name this project. Anyone may say their product works with Garmr, is built on Garmr, or is a fork of Garmr. Only the project may use the name for a product of its own, or a name that could be confused with it.

Garmr stays Apache-2.0, under the DCO, with no CLA. Those commitments are unchanged.

## Consequences

- **The roadmap.** Milestone 6b (single sign-on for people and roles) and milestone 14 (the control-plane UI) are not planned in this project; their numbers are kept so the other milestones keep theirs. Per-group model allowlists and cost centres from IdP groups were part of 6b. They enforce and attribute spend and need only the group claims that 6a's token validation already reads, so they move into 6a. Read-only admin keys are planned in 6a, before milestone 9, so that milestone's audited read of captured prompts can be kept from them. None of these is built yet.
- **Two requirements for later milestones.** Neither opens an extension slot early, and milestone 5 stays as planned; each is checked when its milestone's plan is written:
  - **Admin sign-in is pluggable through the public contract** (milestones 5 and 6a), so anyone can add a sign-in method without changing Garmr. Today the admin API accepts the bootstrap token or an admin key. A sign-in method from outside the project must be able to authenticate an admin caller through the extension contract or 6a's IdP token validation, with the caller named in the audit log as admin keys are today.
  - **Every admin action or read ships as an admin API route** in `docs/admin-api.openapi.yaml`, never only inside the binary, so everything can be scripted (milestones 5 and 6a, and every milestone after). A new control-plane feature ships with its admin API routes.
- **ADR 0003** planned single sign-on, roles and a web UI for the admin API as later work. Those rows are superseded by this record; the rest of ADR 0003 stands.
- **Public pages agree.** GOVERNANCE.md, the README, the PRD, `docs/limitations.md` and the CHANGELOG say the same thing.
