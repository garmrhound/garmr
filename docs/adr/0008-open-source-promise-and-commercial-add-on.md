# ADR 0008: The open-source promise and the commercial add-on

- **Status:** Accepted
- **Date:** 2026-11-17
- **Milestone:** before the first public release (v0.1.0); requirements for milestones 5 and 6a

## Context

[GOVERNANCE.md](../../GOVERNANCE.md#commitments) makes promises to users and contributors that "can be made stronger, never weaker". One of them is the list of what stays in the open-source project. Until this decision it read:

> **What stays open.** Everything needed to enforce and audit spend stays in the open-source project: budgets at every level, hard and soft caps, the ledger, pricing and overrides, routing and fallback, rate limits, single sign-on and roles, the admin API and UI, metrics and export, and the extension contract. Some of these are not built yet. If a paid offering ever exists, it will be hosting, support or a separate product, never one of these features taken out or held back.

That list promised two things that are not needed to enforce or audit spend: single sign-on for people with named roles (milestone 6b), and a web UI for the admin API (milestone 14). Both are what larger organisations pay for, and neither was built. It also left out things that are needed to enforce and audit spend: the audit log of admin changes, the caller identity a budget is enforced against, and a way to give someone read access to the admin API without the power to change it.

The repository has not been public. No release has been tagged except a release candidate, and nobody outside the project has relied on the list. Once the repository is public, taking SSO or the UI off the list would weaken a promise, which GOVERNANCE.md rules out. So the list had to be right before the first public release, or stay as it was for good.

## Decision

The project's lead decided on 17 November 2026 to move single sign-on with roles and the admin UI to a commercial add-on, and to widen the list of what stays open. The decision was amended the same day to add the audit log of admin changes and read-only admin keys to the list, and a Trademark commitment.

**What stays open, permanently** (word for word, in GOVERNANCE.md, the README and the PRD):

> Everything needed to enforce and audit spend: dollar and token budgets at every level (org, team, member, end user), hard and soft caps, the ledger and the audit log of admin changes, pricing and overrides, routing and fallback, rate limits, caller identity needed to enforce budgets (gateway keys and IdP token validation), the admin API with full and read-only admin keys, metrics and export, and the extension contract.

**The paid offering**, which replaces the sentence that a paid offering "will be hosting, support or a separate product":

> A commercial add-on product exists alongside Garmr. It lives in a separate repository, is built only on Garmr's public extension contract and public APIs, and the open-source gateway never depends on it. Single sign-on with roles and an admin UI are planned for the add-on. Nothing on the list above will be taken out or held back.

**What is paid:** single sign-on for people, the named roles (team manager, finance read-only and auditor), and the admin UI. A read-only admin key is open.

**The add-on's rules:**

1. The dependency runs one way. The add-on depends on Garmr; Garmr never depends on the add-on.
2. The extension contract and the public admin API are the only seams between them.
3. No private hooks: nothing in Garmr exists only for the add-on, and anything the add-on uses, anyone can use.
4. No licence checks and no telemetry in Garmr.
5. Garmr's builds and tests never need the add-on's repository.
6. No add-on feature is built before Garmr's launch.

**Trademark** (a new GOVERNANCE.md commitment, from the amendment): "Garmr" and the hound logo name this project. Anyone may say their product works with Garmr, is built on Garmr, or is a fork of Garmr. Only the project may use the name for a product of its own, such as the commercial add-on, or a name that could be confused with it.

Garmr stays Apache-2.0, under the DCO, with no CLA. Those commitments are unchanged.

## Consequences

- **The roadmap.** Milestone 6b (single sign-on for people and roles) and milestone 14 (the control-plane UI) are moved out; their numbers are kept so the other milestones keep theirs. Per-group model allowlists and cost centres from IdP groups were part of 6b. They enforce and attribute spend and need only the group claims that 6a's token validation already reads, so they move into 6a. Read-only admin keys are planned in 6a, before milestone 9, so that milestone's audited read of captured prompts can be kept from them. None of these is built yet.
- **Two requirements for later milestones.** The add-on can only be built on public seams, so those seams must be enough for it. Neither opens an extension slot early, and milestone 5 stays as planned; each is checked when its milestone's plan is written:
  - **Admin sign-in is pluggable through the public contract** (milestones 5 and 6a). Today the admin API accepts the bootstrap token or an admin key. A sign-in method from outside the project, such as the add-on's single sign-on, must be able to authenticate an admin caller through the extension contract or 6a's IdP token validation, with the caller named in the audit log as admin keys are today, and with no code path that only the add-on can reach.
  - **The admin API is complete enough for an out-of-tree UI** (milestones 5 and 6a, and every milestone after). Everything an admin can do or read goes through the public admin API, described in `docs/admin-api.openapi.yaml`: no UI-only endpoints, nothing reachable only from inside the binary. A new control-plane feature ships with its admin API routes.
- **ADR 0003** planned single sign-on, roles and a web UI for the admin API as later work. Those rows are superseded by this record; the rest of ADR 0003 stands.
- **Public pages agree.** GOVERNANCE.md, the README, the PRD, `docs/limitations.md` and the CHANGELOG say the same thing, and the moved text lives in the add-on's own repository.

## Alternatives considered

- **Keep everything open and earn only from hosting and support.** That keeps the old list, but it leaves no product to pay for beside the open project, and SSO with roles and the UI are what larger organisations buy. Turned down.
- **A source-available licence (BSL, SSPL, ELv2 or similar) for some of the code.** Ruled out by GOVERNANCE.md's licence commitment, which this decision keeps.
- **Paid features in the same repository, behind feature flags or a licence key.** That puts licence checks in Garmr and makes its builds carry code its users can't use. Turned down by rules 4 and 5.
- **Decide after launch.** Moving SSO and the UI off the list once the repository is public would weaken a published promise, which GOVERNANCE.md rules out. The list had to be settled before the first public release.
