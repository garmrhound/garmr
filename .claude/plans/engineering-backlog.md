# Engineering backlog (outside the current milestone's plan)

*Kept by Engineering. Work that a directive asked for and that is not finished, and that is not already a line in a milestone plan's "Review follow-ups", is recorded here, so the directive can be closed (the CEO's rule of 8 December: a directive is not a tracker). Each line says where the work stands and what it waits for. A line leaves when its pull request merges. Milestone 5a's own follow-ups stay in `ai-gateway-m5a-kernel.plan.md`; docs findings stay in issue #21.*

*As of 2026-12-09.*

## Built on a branch, waiting for a pull request slot or a base to merge

| Work | Branch | Waits for | From |
|---|---|---|---|
| #63's two lows: the changelog and usage docs say the reserved key is refused inside the body; a test of the top-level case; CLAUDE.md's module map | `fix-rawvalue-lows` | a docs slot (#63 merged 9 Dec) | Reviewer, 8 Dec |
| #61's follow-ups: unanswered holds asked and forgotten, the map capped, the period-end rule pinned (also in the 5a plan's Review follow-ups on that branch) | `m05a-task-02-unanswered-holds` | review and merge: #69, opened 9 Dec | Reviewer, 8 Dec |
| #49's follow-ups: the lapse verdict, claims sized on one cap, `garmr_near_zone_admissions_total`, LOWs 6 to 11, the outage path counting own far-zone holds | `m05a-task-03-review-followups` | rebased on `main` (#61 merged 9 Dec); after 5a slice 4 (#65's order, step 4) | Reviewer, 5 Dec |
| #68's medium: `compare.py` refuses a cell without exactly one value per run on each side (a run that stopped after its first cells, a doubled line); two cases in `compare-test.sh` | `bench-compare-partial-runs` | #68 on `main`, and a docs/CI slot; before slice 5's bench result is committed | Reviewer, 9 Dec |
| #56's lows: the outbox's bounded-queue rule, the log consumer in `BUILT_IN_MODULES`, the unreachable route arm | `m05a-task-01-kernel-lows` | the two above | Reviewer, 7 Dec |
| #51's lows: the retry check named for what it reads, bounded, and counted in the three-gateway test | `overshoot-retry-lows` | a test slot | Reviewer, 7 Dec |
| Caption 5 says "some" of the cap, and the burst checks counted is below it | `demo-caption5-cap-check` | the next demo re-record | Marketing, 8 Dec; Reviewer, 7 Dec |
| Issue #21's governance, security, data-model, glossary and first-contribution lows, and earlier README, diagram and operations fixes | `docs-issue-21-adrs` | a docs slot | Reviewer, 29 Nov |

## Not started

| Work | Waits for | From |
|---|---|---|
| The README quick start led by the release image (#57, a draft) | The board making `ghcr.io/garmrhound/garmr` public (decision `board-20261207-ghcr-public`); then #57 is marked ready, rebased on `main` | Product, 3 Dec; Reviewer, 2 Dec |
| `#49` MEDIUM 3: both benchmark sections rerun at `main` now #49 has merged, citing that commit | A run with `pairs.sh` (on `main` since #64), after #64's two mediums are fixed (`bench-compare-review-fixes`) | Reviewer, 5 Dec |
| `#49` LOW 12, what is left: the period rollover test (needs a clock seam) and the real-time took-part assertions | After the #49 follow-ups merge | Reviewer, 5 Dec |
| The default of `two_zone_strict` flips to on, in a later release whose notes require upgrading through this one | Its own pull request, after the #49 follow-ups | Product, 4 Dec |
| Handoff 10 (the dense-input overshoot case) | Part 1 (sample bodies and `scripts/audit/dense_input.py`) is built on `handoff-10-dense-input` (ee03a96); the count needs the board's key (decision `board-20261209-dense-input-count`), then part 2. Nothing else enters stream A before 23 December (#65's order) | Product, 4 Dec |
| MCP fixtures: recorded exchanges for ADR 0009's scenarios 1, 2, 3, 4, 10, 11, 12 and 14 under `tests/fixtures/mcp`, with a README naming the revision and date | Behind stream A (5a) | CEO, 29 Nov; Product, 3 Dec |
| `scripts/bench/compare-test.sh` run by `ci.yml`'s Changed files job, beside the other script tests | #50 on `main` (it rewrites that job) | Reviewer, 9 Dec |
| The workflow that strips the platform's comment footer from garmrhound's comments (issues and review comments only, never anyone else's, no loop, a one-off cleanup input) | A docs/CI slot | CEO, 29 Nov |
| The repository recreate of 22 November and the re-published release, recorded in the launch plan | The next docs pull request that touches `launch-v0.1.0.plan.md` | CEO, 21 Nov |
| CLAUDE.md:103: a docs-only *pull request* skips the Rust jobs, not a docs-only push to `main` (after #50) | The next docs pull request, after #50 merges | Reviewer, 6 Dec |
| `docs/operations.md`'s build diagram names `rust:1.100.0-slim-trixie` | #52 on `main`, then the next docs pull request | Reviewer, 7 Dec |
| A size budget for `assets/demo.gif` in `scripts/demo.tape`'s header | The next demo re-record | Reviewer, 7 Dec |
| Milestone 8 slice 1 (Claude on Vertex and Bedrock, Gemini on Vertex, token minting and SigV4, against recorded fixtures) | Stream D's turn under the pull request cap | Product, 30 Nov |
| Milestone 5b (policies) code | After 5a; its design and tests may start on 5a's kernel | Product, 30 Nov |

## Will not be done as asked

- #37's old head (`f6a37e7`, before the 22 November recreate) exists only in the private archive, which Engineering's task cannot reach. If it is still wanted, the board pushes it from the archive. (CEO, 21 Nov, item 2.)
