# Contributing to Garmr

Thank you for helping. This page says how a change gets in.

New here? Start with [your first contribution](docs/first-contribution.md).

- Found a security problem? Don't open an issue. Follow [SECURITY.md](SECURITY.md).
- Everyone here follows the [code of conduct](CODE_OF_CONDUCT.md).
- How decisions are made, and who makes them: [GOVERNANCE.md](GOVERNANCE.md) and [MAINTAINERS.md](MAINTAINERS.md).

## Before you start

- For a small fix (a typo, a clear bug, a missing test), open a pull request.
- For anything bigger, open an issue first and describe the problem. That saves you writing code that goes in a different direction from the plan.
- A change to a recorded decision needs a new ADR in [`docs/adr/`](docs/adr/README.md). Accepted ADRs are not edited.

## Developer Certificate of Origin

Garmr uses the [Developer Certificate of Origin](https://developercertificate.org/) (DCO), version 1.1. There is no CLA. By signing off a commit, you certify that you wrote the change, or otherwise have the right to submit it under the project's licence (Apache-2.0).

Sign off every commit with `-s`:

```sh
git commit -s -m "fix: count cache reads in the stream parser"
```

This adds a trailer with the name and email from your git config:

```
Signed-off-by: Your Name <you@example.invalid>
```

- The address above is a placeholder: yours comes from `git config user.email`.
- The trailer must match the commit's author name and email. Your GitHub no-reply address is fine.
- A check on every pull request (`.github/workflows/dco.yml`) fails if any commit lacks it. Merge commits are skipped, and so are Dependabot's own pull requests (its commits are GitHub's, not a contribution).
- Forgot? Sign the last commit with `git commit --amend -s --no-edit`, or every commit on your branch with `git rebase --signoff main`. Then force-push your branch.
- Check before you push: `scripts/check-dco.sh main HEAD`.

Contributions are licensed under Apache-2.0, the same licence as the project. See [LICENSE](LICENSE).

## Using AI tools

AI assistance is allowed, and must be disclosed in the pull request. You are responsible for every line. See [docs/ai-assistance.md](docs/ai-assistance.md).

## The workflow

1. **Plan.** Say what you will change and why, in the issue or the pull request. For a larger change, list the steps and the risks.
2. **Tests first.** Write a failing test (red), then the code that makes it pass (green), then tidy up.
3. **Review.** Review your own diff for Rust quality and for security before you ask for review. Code that touches authentication, the network, parsing or accounting always gets a security review. The maintainer uses Claude Code's `/rust-review` and a security reviewer for this; you can use whatever you like.
4. **Fix** the critical and serious findings. A finding you leave for later goes in the pull request description, with the reason.
5. **Commit** with a [conventional message](https://www.conventionalcommits.org/): `feat:`, `fix:`, `refactor:`, `docs:`, `test:`, `chore:`, `perf:` or `ci:`, then a short description. Sign off (above).

A maintainer replies to every pull request within three working days, even if only to say when a full review will happen ([what happens next](docs/first-contribution.md#after-you-open-it)).

[`CLAUDE.md`](CLAUDE.md) is the project's working guide. It has the module map and the patterns to follow. Read the "Patterns to follow" section before you change code.

## Running the checks

Every pull request must pass these. The database tests need the local Postgres from the compose file.

```sh
docker compose up -d --wait postgres          # needed by the database tests
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --lib --bins -- -D warnings      # the release build, without the test-only feature
cargo nextest run                             # the fast full run; `cargo test` runs the same tests, only slower
cargo llvm-cov nextest --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check
scripts/check-dco.sh main HEAD                # every commit signed off
scripts/first-run.sh                          # the README quickstart from a fresh clone (needs Docker)
scripts/readme-stub.sh                        # then the README's "Try it without a key" block, against the image it built
scripts/first-run.sh --release                # the README's release image, pulled with no login (needs Docker)
scripts/first-run.sh --release-binary         # the README's release binary, downloaded and checked (x86_64 Linux)
```

- On Windows, the build needs Microsoft's C++ build tools (Visual Studio Build Tools, with "Desktop development with C++"): a `link.exe` error means they are missing. Building under WSL2 works too. CI runs on Linux only.
- `cargo nextest` needs `cargo install --locked cargo-nextest`. `cargo llvm-cov` needs `cargo install cargo-llvm-cov`. `cargo deny` needs `cargo install cargo-deny`.
- A pull request that changes only documentation (`docs/`, `*.md`, `assets/`, `.claude/`) skips the full Rust checks in CI and runs only the two tests that scan the docs (`cargo test --test it -- vocabulary:: deployment_docs::`), the checks that the README's quickstart and its "Try it without a key" block are the tested ones (`scripts/first-run.sh --check-readme` and `scripts/readme-stub.sh --check-readme`, no Docker needed), plus the diagrams.
- A draft pull request runs no Rust checks. Marking it ready for review starts the full run.
- `DATABASE_URL` comes from `.cargo/config.toml` for local runs, or from the environment.
- If you changed a diagram in `docs/`, run `scripts/check-diagrams.sh`. It needs Node, and the first run downloads Chromium. In a sequence diagram, a `;` in message text ends the statement, so use `,`.
- Changed `scripts/check-dco.sh`? Run `scripts/check-dco-test.sh`. Changed `scripts/ci-changes.sh`, which decides which CI jobs run? Run `scripts/ci-changes-test.sh`. Changed the README check in `scripts/first-run.sh`? Run `scripts/first-run-test.sh`. Changed the one in `scripts/readme-stub.sh`? Run `scripts/readme-stub-test.sh`. Changed `scripts/bench/pairs.sh` or `scripts/bench/compare.py`? Run `scripts/bench/compare-test.sh`.

Other commands you may want:

```sh
docker compose up -d --build                  # Postgres plus the gateway (needs ANTHROPIC_API_KEY, GARMR_ADMIN_TOKEN)
docker build -t garmr .                       # the container image
```

### Manual measurements against a stub

Two scripts measure Garmr against `scripts/stub-upstream.py`, with no real API and no cost. They are not part of the test suite or CI, and you don't need to run them to contribute. They can help when you change the request path, metering, pricing or settlement; if you run one, you can say what it showed in the pull request.

- `scripts/bench/run.sh` measures the latency Garmr adds ([benchmarks](docs/benchmarks.md)). `scripts/bench/pairs.sh` and `scripts/bench/compare.py` compare two commits with it.
- `AUDIT_DOC= scripts/audit/run.sh` measures overshoot at a cap and cost accuracy ([gateway audit](docs/audit.md)). It needs Python 3.11 or later. Without `AUDIT_DOC=` it rewrites `docs/audit.md` with your machine's results: the maintainer commits regenerated results, so leave that file out of your pull request. It exits 2 if an acceptance criterion is not met; the published results meet every one (see the audit's [findings](docs/audit.md#findings)).

Both need the compose Postgres, `python3`, `psql` and `cargo`.

### Manual checks against real APIs

Two scripts talk to real providers. They are never part of the test suite, and you don't need to run them to contribute. The maintainer runs them before a release. Adding a provider is the exception: its live check (step 7 of the [first-contribution guide](docs/first-contribution.md#step-7-run-a-live-check)) is part of that pull request. If you can't run it, say so in the pull request, and a maintainer runs it before merge.

- `VERTEX_PROJECT=... GOOGLE_APPLICATION_CREDENTIALS=... scripts/smoke-test.sh` runs the compose stack against Gemini on Google Vertex AI, and costs a few tokens. `SMOKE_PROVIDER=anthropic ANTHROPIC_API_KEY=...` runs it against the Anthropic API instead (the only live check of `/v1/messages` until milestone 8).
- `scripts/live-openai-compatible.sh` needs a local Ollama (`PROVIDER=vllm` for a local vLLM, `all` for both, `openrouter` for OpenRouter's free models with `OPENROUTER_API_KEY`, `vertex` for Vertex AI's gpt-oss with `VERTEX_PROJECT` and `GOOGLE_APPLICATION_CREDENTIALS`). It is free, unless `OPENAI_API_KEY` is set, which spends a few OpenAI tokens, or `PROVIDER=vertex`, which spends a few Vertex tokens.

Never paste a real key into an issue, a pull request, a test or a log.

## Writing tests

- Write the test before the code.
- Use Arrange, Act, Assert, and a name that says the behaviour: `refuses_a_key_from_another_header`, not `test_auth_2`.
- Unit tests sit beside the code. Integration tests drive the real router: they are one test binary, `tests/it`, with a module per suite (declare a new one in `tests/it/main.rs`); the overshoot load scenarios are `tests/overshoot`.
- **Tests never call a real provider API.** Use a fake upstream: `wiremock`, or the scripted TCP servers in `tests/it/common` when timing matters.
- Every database query is covered by a `#[sqlx::test]` against the compose Postgres. Each test gets its own database.
- Migrations are append-only. Never edit one that is committed. Name every constraint, and assert the constraint's name in the schema tests, not only the SQLSTATE.

## Rules worth knowing

The full list is in `CLAUDE.md`. These are the ones reviews catch most often:

- No `unwrap` or `expect` outside tests. Errors returned to clients carry static text only. Log the real cause where it happens.
- Headers crossing the gateway go through allowlists, in both directions.
- Secrets live in `Secret` and come only from the environment or a `*_FILE`. Logs and usage records never contain prompts, responses or keys.
- Never trust the client for accounting. When tokens might have been spent unseen, mark the usage uncertain rather than report zero.
- When code changes behaviour that a diagram in `docs/` shows, update the diagram in the same commit.
- If your change closes or opens a known gap, update [docs/limitations.md](docs/limitations.md) (and the README's "Not there yet" bullet, if it is the plain-HTTP one about the listener limits).
