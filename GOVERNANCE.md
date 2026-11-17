# Governance

This page says how Garmr is run today, and where it is meant to go.

## Today

Garmr has one maintainer, listed in [MAINTAINERS.md](MAINTAINERS.md). The maintainer reviews and merges changes, cuts releases, and handles security reports.

One maintainer is a risk for anyone who depends on the project. The goal below is how we mean to reduce it.

## How decisions are made

- **In public.** Decisions are discussed in public GitHub issues and pull requests. Private channels are used only for security reports and conduct reports.
- **Recorded.** A decision that shapes the design gets an architecture decision record (ADR) in [`docs/adr/`](docs/adr/README.md): the context, the decision, the consequences, and the options turned down. Anyone can propose one in a pull request.
- **Not rewritten.** An accepted ADR is not edited. A changed decision gets a new ADR that supersedes the old one.
- **Consensus first.** Maintainers try to reach agreement in the issue or pull request. While there is one maintainer, the maintainer decides, and says why in writing. With several, a decision that can't reach consensus is settled by a simple majority of maintainers.

## Commitments

These are promises to users and contributors. They can be made stronger, never weaker.

- **Licence.** Garmr is Apache-2.0 and will stay Apache-2.0. Existing and future core code will not be relicensed under a source-available licence (BSL, SSPL, ELv2 or similar).
- **No CLA.** Contributions come in under the [Developer Certificate of Origin](CONTRIBUTING.md#developer-certificate-of-origin). Contributors keep their copyright, so no single party can relicense their work.
- **What stays open.** Everything needed to enforce and audit spend stays in the open-source project: dollar and token budgets at every level (org, team, member, end user), hard and soft caps, the ledger and the audit log of admin changes, pricing and overrides, routing and fallback, rate limits, caller identity needed to enforce budgets (gateway keys and IdP token validation), the admin API with full and read-only admin keys, metrics and export, and the extension contract. Some of these are not built yet.
- **The commercial add-on.** A commercial add-on product exists alongside Garmr. It lives in a separate repository, is built only on Garmr's public extension contract and public APIs, and the open-source gateway never depends on it. Single sign-on with roles and an admin UI are planned for the add-on. Nothing on the list above will be taken out or held back.
- **Trademark.** "Garmr" and the hound logo name this project. Anyone may say their product works with Garmr, is built on Garmr, or is a fork of Garmr. Only the project may use the name for a product of its own, such as the commercial add-on, or a name that could be confused with it.
- **No telemetry.** Garmr never sends data to its authors or any third party. Any future usage reporting will be opt-in and documented.
- **Honest claims.** Benchmarks ship with a harness anyone can rerun. A guarantee is claimed only once a test proves it.

## Becoming a maintainer

Maintainers are people who have shown, over time, that they understand the code and care about the project. There is no fixed count of commits. What counts:

- several merged changes, at least one of them substantial;
- useful reviews of other people's pull requests;
- an understanding of the accounting rules: never trust the client, never price at $0 what nothing priced, and mark uncertain usage as uncertain;
- following the code of conduct.

How it works:

1. Anyone, including the candidate, proposes a new maintainer in a public issue.
2. The existing maintainers discuss it there. The candidate must agree.
3. The proposal is accepted if no maintainer objects within 14 days. An objection must give a reason.
4. The new maintainer is added to MAINTAINERS.md in a pull request.

## Stepping down

A maintainer can step down at any time by opening a pull request that moves them to the emeritus list in MAINTAINERS.md. A maintainer with no activity for 12 months is asked whether they want to stay. Without an answer within 30 days, they move to emeritus. Emeritus maintainers can return through the usual process.

A maintainer who breaks the code of conduct can be removed by the other maintainers.

## Where we want to go

- **Maintainers from at least two organisations.** No single company should be able to decide the project's future alone.
- **Then a neutral foundation.** Once there are maintainers from more than one organisation, we will look for a home in a neutral open-source foundation, which would hold the name and the project's assets.

These are goals, not dates.

## Changing this document

Propose a change in a pull request. It stays open for at least 14 days, so people can comment. No change may weaken the commitments above.
