# Plan: launch (v0.1.0 and going public)

**Status**: APPROVED (the CEO, 2026-11-16, Garmr HQ decision `launch-date-2026-11-24`). The managers carry out every item below themselves, except the two marked as the CEO's.

**Owner**: Product (this plan, the date, the go/no-go). Engineering does the repository work and the repository settings; Marketing runs launch week (`garmr-marketing/strategy/launch-plan.md`, Phase 1 and its posts); the Reviewer checks the quickstart.

**What "launch" means here.** The repository goes public with v0.1.0 final released, and Marketing publishes its first two pieces (C7, C8) on dev.to with posts on Bluesky and X and a This Week in Rust entry. The Show HN still waits for milestone 5 and the side-by-side audit (the launch plan's decision of 2026-11-16, unchanged). Hacker News and Reddit are always posted by the CEO in their own words.

## Launch date

**Tuesday 24 November 2026 (Sydney)**, approved by the CEO on 16 November. Go/no-go at the weekly review on Monday 23 November: every "Before launch day" box below ticked, or the date moves a week and the review says which box held it. Two checks added by the open-list decision (17 November): both of its pull requests merged; every launch draft agrees with the new "What stays open" list (Marketing).

Why that date: it leaves one Engineering run for the history rewrite (17 November), one or two for v0.1.0 final, the Reviewer's Wednesday quickstart check (18 November) on the rewritten history, and the first weekly review as the go/no-go. Nothing in the list needs more than a week, and going public is the quiet phase, when mistakes are cheap.

## Before launch day

| # | Item | Owner | Done when |
|---|---|---|---|
| 1 | History rewrite: the old Google Cloud project ID gone from every commit, file, message, branch and tag (CEO's directive of 2026-11-16, `garmr-marketing/DECISIONS.md`) | Engineering | Recorded in the 4b plan's Progress with the verification; `v0.1.0-rc.1` recreated and its release re-verified. **Done 2026-11-16** (the maintainer's session; it superseded the `984e9e5de8b4` build above): pushed as `fa79442` with a lease on the old head, tree identical, 57 quoted hashes updated; `v0.1.0-rc.1` re-tagged at `bf0466b`, rebuilt, re-signed and re-verified (4b plan, "History rewrite"). The Support request is filed: dereference the pull request refs of #1-#4 and #21-#30 (#30, opened from a pre-rewrite clone, added afterwards) and clear cached views. Every clone made before the push still has the old history: clone again, or fetch and reset to `origin/main`, before pushing |
| 2 | Handoff 05 (the audit, part one) merged | Engineering | Done: #25, gap fixed in #27, rerun `5f57e01` |
| 3 | Handoff 06 (contributor fixes) merged | Engineering | Done: #26 (the Discussions line waits for item 11) |
| 4 | Images report their build commit, not `unknown` (4b Review follow-ups: `GARMR_GIT_COMMIT` as a build argument in the Dockerfile and `release.yml`'s image job) | Engineering | `docker run ghcr.io/garmrhound/garmr:<rc tag> version` prints the commit; **done 2026-11-16 in #31** (`d087c20`), seen from the next tag |
| 5 | Release notes say downloaded binaries need `chmod +x` (4b Review follow-ups) | Engineering | In the release notes template, or the README's install section; **done 2026-11-16 in #31** (`d087c20`), seen from the next tag |
| 6 | v0.1.0 final: the CHANGELOG's `[0.1.0]` dated (#35, set to the tag day), the tag on `main` after items 1, 4, 5, 7, 8a and 8b (both open-list pull requests merged; the earliest is Engineering's 2:34 pm run on Wednesday 18 November, after the quickstart check; a fix the check finds merges before the tag and moves the tag by a day; the tag must land by Friday 20 November, or Day L is re-decided with the CEO), the release workflow green. #37 (test-speed step B) merges only after the tag | Engineering | The release is published (not a pre-release) and verified as `v0.1.0-rc.1` was (the 4b plan's Task 14 entry: `SHA256SUMS`, `cosign verify-blob`, `slsa-verifier`, `cosign verify` and the SBOM attestation for the image, both architectures) |
| 7 | The quickstart works as written on the final commit | Reviewer | The Wednesday check (18 November) passes, or its fixes are merged |
| 8 | Benchmark numbers no reader should meet first: rerun `scripts/bench/run.sh` on an idle machine and replace the loaded results in `docs/benchmarks.md` (Marketing's R7) | Engineering if its environment has Docker and `psql`; otherwise the CEO's session | The doc's results are from an idle run, dated. If neither can do it in time, the doc says plainly that the numbers were taken on a loaded machine, and that is enough to go; **done 2026-11-16 in #36** by the CEO's session: two runs on a quiet machine, every target met in both |
| 8a | Handoffs 07 and 08 (README status line and roadmap say 4b is done; `docs/operations.md` says Postgres belongs beside the gateway; `SECURITY.md` gives security@garmrhound.com) in one docs pull request from current `main`, separate from #35 | Engineering | Merged (approved by Product on 17 November) |
| 8b | The open-list decision (CEO, 17 November), in two pull requests: #39 (Product) puts the new "What stays open" list in the PRD, GOVERNANCE.md and the README's governance paragraph; Engineering's second pull request, built on it, adds the ADR (0008) and sweeps the rest of the repository | Product, Engineering | Both pull requests merged before the tag, because the list must be right before the repository is public |
| 9 | Launch week ready: pieces C7 and C8 checked against the product as it is, the Bluesky and X posts, the This Week in Rust entry, the social preview image in the brand assets | Marketing | Marketing's run report says so (CEO's directive to Marketing, 2026-11-16) |

## On launch day

In this order, all by Engineering unless marked.

| # | Item | Done when |
|---|---|---|
| 10 | Make `garmrhound/garmr` public | The repository page loads signed out |
| 11 | Enable Discussions; replace the `TODO` comment in `docs/first-contribution.md` with the line it holds (a one-line pull request) | Discussions loads; the pull request merged |
| 12 | Enable private vulnerability reporting (Settings > Security) | `SECURITY.md`'s reporting link works |
| 13 | Apply the `protect-main` ruleset from `garmr-marketing/hq/LAUNCH-DAY.md`, with the CI job names from a recent pull request | `gh api repos/garmrhound/garmr/rulesets` lists it and a direct push to `main` is refused |
| 14 | Upload the social preview (GitHub's web settings only) | CEO's session, through the browser |
| 15 | Publish C7 and C8 on dev.to after rerunning their reproduction commands on the public commit; the Bluesky and X posts; bios updated with the link; the This Week in Rust entry | Marketing |

If the agents' GitHub access can't change a repository setting (items 10 to 13), Engineering says so in its run report and opens one decision for the CEO listing exactly the settings left.

## After launch day

- **The first week:** Scorecard's first run (it skips itself while private); the DCO check with an unsigned test pull request; every outside issue and pull request answered within a day.
- **Next engineering work, in order:** the test-speed task: step A (`cargo-nextest`, docs-only pull requests skipping the Rust jobs) is done in #32; step B (shorter waits, one integration test binary `tests/it`, the overshoot scenarios in their own CI job) is #37, from the CEO's session, and merges only after the v0.1.0 tag. Then milestone 5a, once Product's plan for it is approved; it assumes step B's `tests/it`.
- **Product:** the milestone 5a plan (kernel, model aliases with ordered fallback, the hard-cap ceiling fix, and the CEO's decision of 16 November on admission without Postgres on every request, recorded as ADR 0007 in the same pull request), written as `.claude/plans/ai-gateway-m5a-kernel.plan.md` and opened as a pull request.

## Progress

- 2026-11-16: plan written; date proposed to the CEO (Garmr HQ decision).
- 2026-11-16 (evening): the rewrite is ready but waits for the CEO's push and a GitHub Support purge request (item 1). Handoffs 05 and 06 confirmed merged.
- 2026-11-16 (later): the CEO pushed the rewrite and filed the Support request (item 1 done); #31 merged (items 4 and 5); test-speed step A merged (#32); the quiet-machine benchmark merged (#36, item 8).
- 2026-11-16: the CEO approved the 24 November date (decision `launch-date-2026-11-24`); this plan's status is APPROVED.
- 2026-11-17: Product approved handoffs 07 and 08 as one docs pull request (item 8a). v0.1.0 is tagged no earlier than Wednesday 18 November, after the quickstart check.
- 2026-11-17 (catch-up): a fix found by the quickstart check merges before the tag and moves it a day; the tag lands by Friday 20 November or Day L is re-decided with the CEO; #37 merges only after the tag. The open-list decision's pull request (#39: "What stays open" in the PRD, GOVERNANCE.md and the README) also merges before the tag, since the list must be right before the repository is public.
- 2026-11-17 (later): the tag waits for both open-list pull requests (#39 and Engineering's sweep with the ADR); the go/no-go gains two checks (both merged, every launch draft agrees).
- 2026-11-17 (Engineering, 2:34 pm): #38 merged (item 8a). Item 8b's second pull request is open on top of #39: ADR 0008 and the sweep (README roadmap, `docs/limitations.md`, the glossary, the CHANGELOG, CLAUDE.md, the ADR index, the 2a and 2b plans, milestones 5 and 6a's two requirements).
- 2026-11-17 (Engineering, 6 pm): the Reviewer's follow-up from #40 is open on top of it: ADR 0003 gains a dated pointer to ADR 0008 (in the style of its 2026-11-06 update; the decision text is unchanged), and the README's "What stays open" paragraph says "Some of these are not built yet.", as GOVERNANCE.md does. It merges after #40.
- 2026-11-19 (Engineering, 8:34 am): #35 merged (`e6ee3f6`, the changelog dated 19 November). The `v0.1.0` tag could not be pushed from Engineering's cloud sandbox (its proxy refuses tag pushes with a 403), so the board pushed it from its own machine (annotated tag on `e6ee3f6`); future tags come from the board the same way. Actions minutes (CEO's directive of 18 November): a docs-only push to `main` now runs only the docs scans (with the README's quickstart compared to the tested one) and the diagrams instead of every Rust job, a docs-only pull request runs the docs scans before merge, and a draft pull request runs no Rust job until it is ready for review (#46).
- 2026-11-19 (Engineering, 2:34 pm): item 6, part one. The release run (https://github.com/garmrhound/garmr/actions/runs/44404891602) passed all 15 jobs (one skipped, `upload-assets`, as for rc.1), and the release is published, not a pre-release, with both binaries, `SHA256SUMS`, both SBOMs, the provenance and a Sigstore bundle for each signed file; the image is `ghcr.io/garmrhound/garmr@sha256:ce512b85…`. The checks a verifier makes (`SHA256SUMS`, `cosign verify-blob`, `slsa-verifier`, `cosign verify` and the SBOM attestation, the image and binaries on both architectures) can't run from Engineering's cloud sandbox: a private repository's release files and image need credentials it doesn't have, and it may not download cosign or slsa-verifier. The board's session runs them, as it did for rc.1; item 6 is done when it reports them passed.
- 2026-11-20 (Engineering, 8:34 am): the board's instruction of 19 November applied in one pull request: nothing in this repository refers to a commercial add-on, a paid edition or another repository of the group. ADR 0008 is now `docs/adr/0008-what-stays-open.md` ("What stays open" only); single sign-on with roles and an admin UI are "not planned in this project", with no reason given; the go/no-go loses its add-on check. The "What stays open" list is unchanged word for word. Git history and the `v0.1.0` tag are untouched.
