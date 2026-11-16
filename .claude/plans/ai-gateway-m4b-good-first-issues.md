# Good first issues for the public launch

*Status: draft for the maintainer, 2026-11-16, revised after review. Checked against `main` at c15371f (after the hardening merge, H1 to H7) plus the `m4b/contrib` branch (`docs/first-contribution.md` and the issue forms). Created on GitHub on 2026-11-16, before launch at the maintainer's request, as issues #5 to #20 (this list's number N is GitHub issue N + 4), with the five area labels below. Each issue body is its section here, plus "How the provider issues work" for 1 to 3 and "In every issue" for all; the `#N` cross-references were rewritten to GitHub numbers. This file is the record; edit the issues on GitHub from now on. Line numbers are at c15371f and drift: recheck each "What to change" on the day.*

## Labels

Already in the repo (`gh label list`, 2026-11-16): `good first issue`, `help wanted`, `enhancement`, `bug` and `documentation`, plus Dependabot's `dependencies`, `rust` and `docker`. Docs issues use `documentation` alone.

Create these area labels first. Each is used below, and no other is needed:

| Label | For | Issues |
|---|---|---|
| `provider` | a new provider and its built-in catalog | 1, 2, 3 |
| `cli` | the `garmr` commands | 4 to 8 |
| `tests` | tests only, no behaviour change | 9, 10 |
| `metrics` | the Prometheus metrics | 11 |
| `build` | `build.rs` and the crate's build and lint settings | 12, 13 |

## Before opening the provider issues (maintainer)

- **Check every provider fact on the day.** The base URLs, model names, pricing page addresses, free plans and quirks below come from the milestone 4 plan's "After milestone 4" table, the providers' docs and the review's spot checks on 2026-11-16. They are not verified for publishing. Recheck each one, and that each link resolves. DeepSeek's base URL, `https://api.deepseek.com`, was confirmed by the maintainer on 2026-11-16 (DeepSeek also accepts the `/v1` form; Garmr appends `/chat/completions` to either). Still to check: the review found that DeepSeek's models were `deepseek-flash` and `deepseek-v4-pro` with the legacy name `deepseek-v4-flash` billed as flash, and that `https://groq.com/pricing` answered `308` to Groq's home page. Groq's prices are per token and shown only in its console after sign-in (confirmed by the maintainer on 2026-11-16): issue #2 says so, and the maintainer checks the rates from their own account.
- **Rates are accounting data.** A wrong rate miscounts every request, and SECURITY.md treats spend that is undercounted as a security issue. Each provider issue says that you check every rate against the provider's pricing page before merging, and asks for a rate table in the pull request to make that check quick.
- **Shared model IDs.** Open models have the same ID on several hosts (`openai/gpt-oss-120b`). A model belongs to one provider per wire format (ADR 0006), so two built-in catalogs that list the same ID can't be configured together. No built-in catalog overlaps today. Decide whether catalogs may overlap before a second open-model host lands.
- **The tier flag.** If these providers' responses carry no `service_tier`, every settle row is flagged `assumed_service_tier`. The guide's Step 1 says that is expected, and with one `default` tier the amount is right. Skipping the flag for a model that lists only `default` is a pricing change, not a first issue.
- **What the guide leaves to you.** The guide's Step 6 asks the pull request to say what the README and `CLAUDE.md` should say, and leaves the edits to you. When you merge a provider, update: the README's launch-set caveat ("Only the launch set is supported", under "Not there yet"), `docs/clients.md`'s "What doesn't work yet", `CLAUDE.md` (the `pricing` row's built-in catalogs, and the Commands line for the live script), and CONTRIBUTING's "Manual checks against real APIs" (the new key variable and its cost).
- **Issue 14 and the README rewrite.** Task 16 plans TypeScript snippets in the README. Decide whether they live there, in `docs/clients.md`, or in one with a link from the other, before opening #14.

## In every issue

Paste this into each issue, or link it:

- Read `CONTRIBUTING.md` and `docs/first-contribution.md` first. Comment on the issue to claim it, so two people don't do the same work. If a step doesn't match the code, ask on the issue.
- Write the test first and see it fail, then make it pass. Use Arrange, Act, Assert, and test names that say the behaviour.
- Run every check in CONTRIBUTING.md's "Running the checks" before you open the pull request.
- Sign off every commit (`git commit -s`), and use conventional commit messages.
- `cargo test` never calls a real API. The live checks are manual scripts that use your own key.
- Use the current names: member, `on_unpriced_model`, `[[providers]]` (`docs/glossary.md`, `docs/deprecations.md`). `tests/vocabulary.rs` fails any page that uses an old name.
- AI tools are welcome (`docs/ai-assistance.md`). If one helped, say in the pull request which tool, and which parts it helped with. You own every line: you can explain it, and you ran the tests yourself. Prices, model names and API fields come from the provider's docs, never from a model's memory.

## Summary

| # | Title | Labels | Size | Touches the same code as |
|---|---|---|---|---|
| 1 | Add DeepSeek as a built-in provider | good first issue, help wanted, enhancement, provider | M | #2, #3, #16 |
| 2 | Add Groq as a built-in provider | good first issue, help wanted, enhancement, provider | M | #1, #3, #16 |
| 3 | Add Mistral as a built-in provider | good first issue, help wanted, enhancement, provider | M | #1, #2, #16 |
| 4 | Let `garmr <command> --help` print the usage and exit 0 | good first issue, bug, cli | S | #5, #7 |
| 5 | Accept `--path=P` and `--config=P`, and refuse values starting with `-` | good first issue, enhancement, cli | S | #4, #7 |
| 6 | Remove the duplicate `print_stdout` from `src/main.rs` | good first issue, enhancement, cli | S | #13 |
| 7 | List the metrics token, probes and banner in `garmr help` | good first issue, documentation, cli | S | #4, #5 |
| 8 | Give `garmr check` one function for a provider's price source | good first issue, enhancement, cli | S | #9 |
| 9 | Test the provider warnings that `garmr check` prints | good first issue, enhancement, tests | S | #8 |
| 10 | Scan `docs/admin-api.openapi.yaml` for renamed names | good first issue, enhancement, tests | M | none |
| 11 | Make the latency histogram's `+Inf` and `_count` match its buckets | good first issue, bug, metrics | S | none |
| 12 | Keep `garmr version`'s commit current after `git gc` | good first issue, bug, build | S | none |
| 13 | Make clippy refuse `unwrap` and `expect` outside tests | good first issue, enhancement, build | S | #6 |
| 14 | Add TypeScript SDK examples to `docs/clients.md` | good first issue, documentation | S | none |
| 15 | Document admin name lookups: revoked keys and policy reads | good first issue, documentation | S | none |
| 16 | Document which certificates Garmr trusts, and how to add a private CA | good first issue, documentation | S | #1, #2, #3 |

Issues that edit the same function or file say so in a "Touches the same code as" line. Claim one of them at a time, and the next once the first has merged. The overlaps:
- #1, #2 and #3 each change `BUILT_IN_CATALOGS` (`src/pricing/catalog.rs`), `scripts/live-openai-compatible.sh` and the same docs. #16 also edits `docs/operations.md`.
- #4 and #5 change `parse_args` and `path_option` (`src/cli.rs`) and add tests to `tests/init_check.rs`. #7 edits `USAGE` in the same file.
- #6 and #13 both edit `src/main.rs`.
- #8 and #9 both add tests to `src/cli/check_tests.rs`.

## How the provider issues work (paste into #1 to #3)

The recipe is the worked example in `docs/first-contribution.md` ("Worked example: a hosted provider with a built-in catalog"), Steps 1 to 8. Follow it exactly, in order. Each provider issue gives only that provider's facts, and what to check at a given step. It adds no other steps. In the guide's terms, `<name>` is the catalog's name, `<NAME>` the same in capitals, and `<slug>` the provider's slug.

- **Facts.** Every fact in the issue (base URL, models, pricing page, free plan, quirks) is to be checked on the day, against the provider's own docs.
- **Stop and report.** The guide's two stops apply: usage that comes out uncertain (Step 5), and an answer that ignores the cap (Step 7). Don't change the parser or weaken a test. Post the fixture or the result, with no key, on the issue. The provider issues add stops of their own for quirks that need a parser change.
- **Expected, and fine.** If the provider's responses carry no `service_tier`, every settle row is flagged `assumed_service_tier` (the guide's Step 1). The amount is still the catalog's.
- **Before merge.** A maintainer checks every rate in the catalog against the provider's pricing page before merging: rates are accounting data, and a wrong one miscounts every request. To make that quick, put a table in the pull request: each model and tier, the rate on the page, the rate in the catalog, and the page's address. If you can't run the live check, say so, and a maintainer runs it before merge (Step 7).

**How to test it.**
- Step 5's tests, then `cargo test`.
- Every check in CONTRIBUTING.md's "Running the checks".
- Step 7's live check, once, with its expected cost written in the pull request before you run it.

**Done when:**
- [ ] `catalog/<name>.toml` loads, and its header has the pricing page's address and the date you read it (Steps 1 and 2).
- [ ] A `[[providers]]` entry with `catalog = "<name>"` passes `garmr check`, which lists its models with `catalog <version>` (Step 4).
- [ ] Step 5's tests pass: the catalog, the config, routing, and `tests/chat_<name>.rs` for a JSON answer and a stream, priced as the catalog says, with `usage_uncertain` false.
- [ ] Step 6's docs are updated, and the pull request says what the README and `CLAUDE.md` should say.
- [ ] Step 7's live pass ran once (by you, or by a maintainer) and passed, the cap check included, with no key in the log.
- [ ] Every check passes, every commit is signed off, and the pull request has the rate table and names any AI tool used.

## 1. Add DeepSeek as a built-in provider

**Labels:** good first issue, help wanted, enhancement, provider. **Size:** M.

**Touches the same code as #2, #3 and #16: claim one at a time.**

**Why it matters.** The README's "Not there yet" says DeepSeek is next. Today a team can reach it only as a provider priced in the config, which Garmr treats as self-hosted: it rewrites the output cap and replaces the provider's error bodies. A built-in catalog prices it from DeepSeek's own page, and treats it as hosted.

**What to change.** Follow "How the provider issues work" with these facts (check each on the day):
- `<name>` and `<slug>`: `deepseek`. `<NAME>`: `DEEPSEEK`, so the key variable is `DEEPSEEK_API_KEY`.
- Base URL (Step 4): DeepSeek's docs give `https://api.deepseek.com` as the base URL for the OpenAI format. Garmr sends requests to `<base_url>/chat/completions`.
- Prices (Step 1): https://api-docs.deepseek.com/quick_start/pricing. Model names and limits: the same docs site. On 2026-11-16 the page listed `deepseek-flash` and `deepseek-v4-pro`, and billed the legacy name `deepseek-v4-flash` as flash. If it still does, put the legacy name in the flash model's `ids`, so a request that names it routes and is priced.

**What to check, by step:**
- **Step 1, cache hits.** DeepSeek reports cache hits as `prompt_cache_hit_tokens` and `prompt_cache_miss_tokens`, but Garmr reads cached input only from `usage.prompt_tokens_details.cached_tokens` (`src/provider/openai/usage.rs`). If your fixture has no `cached_tokens`, every prompt token is priced at `input`: an overcount on cache hits, never an undercount. Copy the page's cache-hit price as `cached_input` anyway, and say in the catalog header that Garmr doesn't read DeepSeek's cache-hit field yet. Don't change the parser.
- **Step 1, time of day.** If the page has peak and off-peak prices, use the dearer of the two, and say so in the header: a catalog has no time of day.
- **Step 5, reasoning.** For a reasoning model, check that `completion_tokens_details.reasoning_tokens` is no larger than `completion_tokens`. Garmr counts reasoning inside output, and reads a larger value as a contradiction, so usage is uncertain. If you see one, stop and report.
- **Step 5, a busy server.** DeepSeek's docs say that while a request waits, it sends blank lines (not streamed) or `: keep-alive` comments (streamed). Add one test that serves blank lines before the JSON fixture, and one with a keep-alive comment in the stream fixture. Both must be metered, and not uncertain. If not, stop and report.

**How to test it.** As in "How the provider issues work", plus the two busy-server tests. Live (Step 7): `DEEPSEEK_API_KEY`. Check whether DeepSeek gives free credit; otherwise you need a small prepaid balance. The pass sends three short requests (one plain, one streamed, the cap check), each capped at 16 output tokens or fewer: well under a cent at the page's rates.

**Done when:** the shared list, plus the busy-server tests pass, and the catalog header says how cache hits and peak hours are priced.

## 2. Add Groq as a built-in provider

**Labels:** good first issue, help wanted, enhancement, provider. **Size:** M.

**Touches the same code as #1, #3 and #16: claim one at a time.**

**Why it matters.** Groq serves open models quickly and has a free plan, so many teams try it. It is on the README's list of providers to follow.

**What to change.** Follow "How the provider issues work" with these facts (check each on the day):
- `<name>` and `<slug>`: `groq`. Key variable `GROQ_API_KEY`.
- Base URL (Step 4): `https://api.groq.com/openai/v1`.
- Prices (Step 1): Groq prices per token, and its prices are shown only after you sign in to the Groq console (a free account; confirmed by the maintainer on 2026-11-16). Copy each model's input and output price per million tokens from the console's pricing page, and put that page's address and the date you read it in the catalog header. The public `https://groq.com/pricing` redirects to Groq's home page. Because the page is behind a sign-in, the maintainer checks every rate from their own Groq account before merging, against your rate table. Models and limits: Groq's models page in its console docs (https://console.groq.com/docs/models).

**Probed by the maintainer on 2026-11-16** (Groq's free plan, `openai/gpt-oss-20b`, region `syd`; recheck each model you add):
- The models list held `openai/gpt-oss-120b`, `openai/gpt-oss-20b`, `qwen/qwen3.8-27b` and `allam-2-7b`, plus speech (`whisper-*`), text-to-speech (`canopylabs/orpheus-*`) and prompt-guard models. List only chat models: Garmr refuses audio.
- Answers report `service_tier: "on_demand"`, which isn't one of OpenAI's tier names. Under a catalog that lists only `default`, that prices at `default` and flags `assumed_service_tier` on every settle row: expected (see Step 1 below).
- A stream with `include_usage` sends usage twice, with equal counts: on the last content chunk (also under `x_groq.usage`) and in a final usage-only chunk. Garmr metered it as completed, not uncertain.
- `usage` carries Groq-only timing fields (`queue_time`, `prompt_time`, `completion_time`, `total_time`); Garmr ignores them. Reasoning tokens sat inside `completion_tokens`, and `total_tokens` equalled prompt plus completion.
- A repeated 2,881-token prompt reported no cached tokens (`prompt_tokens_details` was `null`), so `cached_input` equal to `input` (Step 2 below) is right for this model.
- Groq as a provider priced in the config already works through Garmr today: a plain answer and a stream both settled as completed with exact counts. This issue adds the built-in catalog, so Groq is priced from its own page and treated as hosted.

**What to check, by step:**
- **Step 5 first: stream usage.** The roadmap notes that Groq streams carry usage in `x_groq.usage`, but Garmr reads only a top-level `usage`. Record the stream fixture before anything else, with `"stream_options": {"include_usage": true}`, as Garmr sends it. If a chunk before `data: [DONE]` has a top-level `usage`, carry on. If usage is only under `x_groq`, stop and post the fixture on the issue: reading it is a parser change, for a maintainer.
- **Extra fields in `usage`** (`queue_time` and the other timings) are skipped. That's fine.
- **Step 1, model IDs.** Groq names some models with a vendor prefix (`openai/gpt-oss-120b`), and other hosts use the same IDs. No built-in catalog lists them today. Say in the catalog header and in the pull request that the IDs are shared with other hosts (a model belongs to one provider per wire format, Step 4).
- **Step 1, service tiers.** Check whether responses report a `service_tier`. Garmr knows only OpenAI's tier names (Step 1). Any other is priced at the dearest tier the model lists, and flagged. List only `default`, unless Groq prices another tier separately and reports it under one of those names.
- **Step 2, cache.** `cached_input` is required. If the page has no cached-input price, set it equal to `input`, and say so in the header: cached tokens then cost full price, an overcount, never an undercount.

**How to test it.** As in "How the provider issues work". Live (Step 7): `GROQ_API_KEY`. Groq has a free plan (check on the day): on it the pass's three requests cost you $0, although Garmr still records the catalog's list price, as expected.

**Done when:** the shared list, and the issue records what Groq's stream sends (a top-level `usage`, or only `x_groq`).

## 3. Add Mistral as a built-in provider

**Labels:** good first issue, help wanted, enhancement, provider. **Size:** M.

**Touches the same code as #1, #2 and #16: claim one at a time.**

**Why it matters.** Mistral's hosted models are a common choice, in Europe especially, and its free plan lets anyone run the live check.

**What to change.** Follow "How the provider issues work" with these facts (check each on the day):
- `<name>` and `<slug>`: `mistral`. Key variable `MISTRAL_API_KEY`.
- Base URL (Step 4): `https://api.mistral.ai/v1`.
- Prices (Step 1): https://mistral.ai/pricing (the API section). Models and limits: https://docs.mistral.ai/getting-started/models/.

**What to check, by step:**
- **Step 4, stream usage.** The roadmap notes that Mistral takes no `stream_options`, and sends usage on a stream's last chunk without being asked. So its `[[providers]]` entry sets `stream_usage = "always_sent"` (the last bullet of Step 4), and Garmr adds nothing to the body.
  - Record the stream fixture **without** `stream_options`, as Garmr will send it.
  - Check that a chunk before `data: [DONE]` carries `usage` (its `choices` may be non-empty: Garmr reads it anyway), and that the stream ends with `data: [DONE]`.
  - If either check fails, stop and report: Mistral may need a third `stream_usage` mode, which is a maintainer change.
- **`stream_options` sent anyway.** Send one stream with `stream_options`, and note Mistral's answer. If it refuses (a 4xx), say under Quirks in `docs/operations.md` that this provider must use `always_sent`.
- **Step 1, model names.** Mistral has `-latest` aliases and versioned names. Request an alias, and see which name the response's `model` reports. Garmr prices the reported name, so put every name a response may report in `ids`.
- **Step 2, no separate output limit?** Use the context window as `max_output` (the rules allow `max_output` up to `context_window`), and say so in the header: the hold then errs high.
- **Step 2, cache.** If the page has no cached-input price, set `cached_input` equal to `input`, and say so in the header.
- **Step 5, one more test.** The test's `[[providers]]` entry sets `stream_usage = "always_sent"`. Assert that the streamed request reached the fake without `stream_options`. `only_request` in `tests/common/openai.rs` returns what the fake received; `a_stream_goes_upstream_with_usage_on_and_its_rewritten_length` in `tests/chat_completions.rs` shows how.
- **Steps 6 and 7.** The docs example and the live pass's `[[providers]]` block set `stream_usage = "always_sent"` too.

**How to test it.** As in "How the provider issues work", plus the `always_sent` test. Live (Step 7): `MISTRAL_API_KEY`. Mistral has a free API plan (check on the day, and its terms: a free plan may use requests for training, so send only the script's throwaway prompts). It costs $0 there, and well under a cent otherwise.

**Done when:** the shared list, plus the `always_sent` test passes, and the docs say this provider needs `stream_usage = "always_sent"`.

## 4. Let `garmr <command> --help` print the usage and exit 0

**Labels:** good first issue, bug, cli. **Size:** S.

**Touches the same code as #5 and #7: claim one at a time.**

**Why it matters.** `garmr init --help` is a usage error today (exit 64, "unknown option `--help`"), and so is `--help` after every other command. It is the first thing a newcomer types. This is in the hardening plan's "Before 1.0" list (`.claude/plans/ai-gateway-m4b-hardening.plan.md`).

**What to change.** In `parse_args` (`src/cli.rs`, line 77): when any argument after the command is `--help` or `-h`, return `Command::Help`. `main` already prints `USAGE` to stdout for it, and exits 0. Help wins over everything else: `garmr serve --help` never starts the gateway, and `garmr init --help` never writes a file. Add a line to `CHANGELOG.md` under `## [Unreleased]`.

**How to test it.**
- Unit tests in `src/cli.rs`'s tests: `--help` and `-h` after each command (`serve`, `init`, `check`, `version`, `keygen`, `help`), and after an option (`init --path x --help`).
- One binary test in `tests/init_check.rs`, with its `scratch` and `garmr` helpers: `garmr init --help` exits 0, its stdout contains `Usage:`, and the scratch directory has no `garmr.toml`.
- `cargo test --lib cli::tests` and `cargo test --test init_check`.

**Done when:**
- [ ] Every command accepts `--help` and `-h`, prints the usage to stdout and exits 0.
- [ ] Nothing is started or written.
- [ ] An unknown option still exits 64.

## 5. Accept `--path=P` and `--config=P`, and refuse values starting with `-`

**Labels:** good first issue, enhancement, cli. **Size:** S.

**Touches the same code as #4 and #7: claim one at a time.**

**Why it matters.** `garmr init --path=conf/garmr.toml` is a usage error today, and `garmr init --path --force` writes a file named `--force`. This is in the hardening plan's "Before 1.0" list.

**What to change.** `path_option` in `src/cli.rs` (lines 114 to 126) reads the one option `init` and `check` each take. Change it to:
- accept `<name>=<value>` as well as `<name> <value>`;
- refuse an empty value in either form, as today;
- refuse a value that starts with `-`, with a message that names the option. A path that really starts with `-` can be written `./-name`.

The messages go to stderr with the usage, and echo only what the maintainer typed. Add a line to `CHANGELOG.md` under `## [Unreleased]`.

**How to test it.**
- Unit tests in `src/cli.rs`: both forms for both commands, an empty `--path=`, `--path -x`, `--path=-x`, and an extra argument after `--path=a`.
- A binary test in `tests/init_check.rs`: `garmr init --path=g.toml`, run in a scratch directory, writes `g.toml`.
- `cargo test --lib cli::tests` and `cargo test --test init_check`.

**Done when:**
- [ ] Both forms work for `--path` and `--config`.
- [ ] A value starting with `-` is refused, with exit 64.
- [ ] The existing tests pass unchanged.

## 6. Remove the duplicate `print_stdout` from `src/main.rs`

**Labels:** good first issue, enhancement, cli. **Size:** S.

**Touches the same code as #13: claim one at a time.**

**Why it matters.** `src/main.rs` (lines 73 to 79) has its own copy of `cli::print_stdout` from `src/cli.rs` (line 99). Two copies drift apart. This is a recorded follow-up of milestone 4b's Task 5, and in the hardening plan's "Before 1.0" list.

**What to change.** Delete the copy in `main.rs`, and call `cli::print_stdout` where `main` prints the version and the help (lines 63 and 65) and in `keygen` (line 83). Keep the `std::io::Write` import: `main.rs` still uses it for the startup banner and the dev key notice.

**How to test it.**
- Nothing runs `garmr keygen` through the binary today. Add that test in a new `tests/keygen.rs`, so this issue leaves `tests/init_check.rs` (which #4 and #5 change) alone: the binary, run with an empty environment, exits 0, and its stdout contains `[[keys]]` and `key_sha256 = "`.
- `cargo build`, `cargo clippy --all-targets -- -D warnings` and `cargo test --test keygen`.

**Done when:**
- [ ] `main.rs` has no `print_stdout` of its own.
- [ ] `version`, `help` and `keygen` print as before.
- [ ] The new keygen test passes.

## 7. List the metrics token, probes and banner in `garmr help`

**Labels:** good first issue, documentation, cli. **Size:** S.

**Touches the same code as #4 and #5: claim one at a time.**

**Why it matters.** `garmr help` lists `GARMR_ADMIN_TOKEN` but not `GARMR_METRICS_TOKEN`. It also doesn't mention `/healthz`, `/readyz`, or the banner Garmr prints to stderr at startup. The probes and the banner are a recorded follow-up of milestone 4b's Task 3.

**What to change.** Edit `USAGE` in `src/cli.rs` (lines 32 to 71):
- Add `GARMR_METRICS_TOKEN`: what it protects, and when it is needed. Read `docs/operations.md#metrics` first.
- Add a short probes part: `GET /healthz` (alive) and `GET /readyz` (200 once ready, 503 while draining). See `docs/operations.md#startup`.
- Add one line saying that a startup banner goes to stderr: the mode, the address and the providers, never a key.

Keep lines under 80 columns, in the style of the existing text.

**How to test it.**
- Extend `usage_mentions_every_command_and_the_config_variable` in `src/cli.rs` with the new words.
- `cargo test --lib cli::tests` and `cargo test --test aliases` (its `help_describes_member_budgets_and_uses_no_old_name` checks the help text for old names).

**Done when:**
- [ ] `garmr help` names the metrics token, both probes and the banner.
- [ ] The tests pass.

## 8. Give `garmr check` one function for a provider's price source

**Labels:** good first issue, enhancement, cli. **Size:** S.

**Touches the same code as #9: claim one at a time.**

**Why it matters.** `provider_row` (line 217) and `price_source` (line 266) in `src/cli/check.rs` each run the same match on `provider.prices()` and `is_config_priced()`, and their texts for "no prices" already differ: "none: every request refused" and "none". This is a recorded follow-up of milestone 4b's Task 5.

**What to change.** Write one function, and use it in both places. A provider with no prices lists no models, so it never gets a route row: keep the provider table's text, "none: every request refused".

**How to test it.**
- The existing tests in `src/cli/check_tests.rs` pass unchanged.
- Add one test, with that file's `file`, `env`, `secrets` and `no_default_file` helpers: a provider with no catalog, models or `default_model` shows "none: every request refused" in its provider row. No test checks that text today.
- `cargo test --lib cli::check`.

**Done when:**
- [ ] One function decides the price-source text.
- [ ] The new test passes.
- [ ] The printed report is unchanged.

## 9. Test the provider warnings that `garmr check` prints

**Labels:** good first issue, enhancement, tests. **Size:** S.

**Touches the same code as #8: claim one at a time.**

**Why it matters.** `provider_warnings` in `src/cli/check.rs` (lines 281 to 311) prints three per-provider warnings that no test checks. One of them, "default_model is cheaper than a model it lists", is a recorded follow-up of milestone 4b's Task 5.

**What to change.** Tests only, in `src/cli/check_tests.rs`, with its `file`, `env`, `secrets` and `no_default_file` helpers. A small helper that keeps the report's warnings containing a phrase, like the file's `tls_warnings`, keeps them short. One test that shows each warning, and one that shows it absent:
- a provider with no catalog, models or `default_model`: "has no prices";
- a provider with `allow_cleartext = true` and an `http://` base URL that isn't loopback (such as `http://10.0.0.5:8000/v1`): "plain http";
- a provider priced in its config, with `unlisted_models = "forward"` and a `default_model` cheaper than a model it lists: "default_model is cheaper". The case without it: a default no cheaper than any listed model. `a_forwarding_default_cheaper_than_a_listed_model_is_reported` in `src/provider/ollama_tests.rs` shows such a config.

**How to test it.** `cargo test --lib cli::check`.

**Done when:**
- [ ] Each warning has a test that shows it, and one that shows it absent.
- [ ] `src/cli/check.rs` is unchanged.

## 10. Scan `docs/admin-api.openapi.yaml` for renamed names

**Labels:** good first issue, enhancement, tests. **Size:** M.

**Touches the same code as:** none.

**Why it matters.** `tests/vocabulary.rs` keeps renamed names out of the README, the docs pages and the shipped configs. It doesn't read the admin API's OpenAPI spec: `scanned_pages()` takes only `docs/*.md`. A renamed name could creep back into the spec unnoticed. This is a recorded follow-up of milestone 4b's Task 9.

**What to change.**
- In `tests/vocabulary.rs`, add `docs/admin-api.openapi.yaml` to what `scanned_pages()` returns, and to the expected paths in `the_scan_covers_the_pages_and_leaves_the_adrs_alone`.
- The spec keeps old names on purpose, for the aliases read until Garmr 1.0. At c15371f the scan's `OLD_TOKENS` match 17 lines. Today's rule, a line that says "deprecated", already lets 4 through: 38, 847, 942 and 1002.
- Add two rules, for this file only. Work them out from indentation; don't add a YAML crate.
  1. Inside a block scalar (`description: |`), a line may keep an old name when its paragraph, or its `- ` list item, says "deprecated". At c15371f: 39, 41, 42 and 43 (the info description's bullet about members) and 943 (`BudgetScopeInput`).
  2. Elsewhere, a line may keep an old name when its own node contains a `deprecated: true` line at any depth. A node is the line plus every following line indented deeper than it. That covers the deprecated path keys, whose `deprecated: true` sits two levels down under `get:` or `patch:`. Don't look at ancestors, so a new one-line `developer_id: { type: string }` beside a deprecated sibling is still flagged. Add one unit test where the old name is on a path-like key whose `deprecated: true` is two levels down. At c15371f: the two deprecated paths (184, `/admin/v1/orgs/{id}/developers:`, and 244, `/admin/v1/developers/{id}:`) and the two deprecated properties (852, `developer_id:`, and 1017, `on_unknown_model:`).
- Look no further up than the line's own node. A parent such as `properties:` holds properties that aren't deprecated, so a new `developer_id` beside `on_unknown_model` must still be flagged.
- Four lines are left that no rule explains. Put them in a short, commented list of exact line texts, trimmed, matched by text rather than line number:
  - `- required: [developer_id]` (`NewMembership`'s `oneOf`)
  - `enum: [org, team, team_default_member, member, team_default_developer, developer]` (`BudgetScopeInput`)
  - `enum: [hold_estimate, block, charge_reservation]` (`UnpricedModelInput`)
  - `required: [on_unpriced_model, on_unknown_model]` (`NewPolicy`'s `not`)

**How to test it.**
- New tests in `tests/vocabulary.rs`, on small YAML strings like the existing ones:
  - an old name inside a node with `deprecated: true` is allowed;
  - the same name in a sibling property that isn't deprecated is flagged;
  - an old name in a description paragraph that says "deprecated" is allowed, and in the next paragraph it is flagged;
  - a listed line is allowed in the spec only.
- `cargo test --test vocabulary`.

**Done when:**
- [ ] The spec is scanned, and today's spec passes.
- [ ] Adding `developer_id: { type: string }` to the `Policy` schema, or beside `on_unknown_model` in `NewPolicy`, fails the test.
- [ ] The rules for the Markdown pages are unchanged.

## 11. Make the latency histogram's `+Inf` and `_count` match its buckets

**Labels:** good first issue, bug, metrics. **Size:** S.

**Touches the same code as:** none.

**Why it matters.** A scrape can show a bucket higher than `+Inf`, which is an invalid histogram: Prometheus expects buckets that never go down. This is in the hardening plan's "Before 1.0" list (`.claude/plans/ai-gateway-m4b-hardening.plan.md`).

**What to change.** In `src/metrics/registry.rs`, `Histogram` (lines 435 to 485):
- `sample` (line 468) sums the finite buckets, but takes `+Inf` and `_count` from a separate `count` atomic.
- `observe` (line 454) adds to a bucket before it adds to `count`, so a scrape in between sees the bucket but not the count.
- The last entry of `counts`, for durations above every bound, is never read.
- Fix: in one pass over every bucket, the last one included, build the cumulative counts, and use the total as `HistogramSample.count`. `Exposition::histogram` in `src/metrics/exposition.rs` writes it as both `+Inf` and `_count`.
- The `count` atomic can then go. `_sum` may stay a separate read: Prometheus allows it to lag.
- Add a line to `CHANGELOG.md` under `## [Unreleased]`, `### Fixed`.

**How to test it.**
- Tests in `registry.rs`'s tests module: raise a finite bucket's counter directly without touching `count`, which is what a scrape sees in the middle of `observe`. Then `sample().count` equals the sum of every bucket, and is at least the last finite bucket's cumulative count.
- An observation above every bound shows only in `+Inf` and `_count`.
- `cargo test --lib metrics::` and `cargo test --test metrics`.

**Done when:**
- [ ] `+Inf` and `_count` always equal the sum of every bucket.
- [ ] The new tests pass, and the existing metrics tests are unchanged.

## 12. Keep `garmr version`'s commit current after `git gc`

**Labels:** good first issue, bug, build. **Size:** S.

**Touches the same code as:** none.

**Why it matters.** `build.rs` watches `HEAD`, `packed-refs`, and the branch's loose ref if it exists. After `git gc` packs refs, there is no loose ref to watch. The next commit writes one that `build.rs` never registered, so a rebuild keeps showing the old commit. This is a recorded follow-up of milestone 4b's Task 5.

**What to change.** In `build.rs`, `git_commit`: also watch `HEAD`'s reflog (`git rev-parse --git-path logs/HEAD`), which git appends to on every commit, checkout and reset. Keep the rule "only paths that exist": a missing path would rerun the build script on every build. Update the comment.

**How to test it.** A build script has no unit tests here, so run these steps in a scratch clone, and write them in the pull request:
1. `git gc`
2. `cargo build`
3. `git commit --allow-empty -s -m "test: empty"`
4. `cargo build`
5. `./target/debug/garmr version` shows the new commit.

`cargo test --lib cli::version` still passes.

**Done when:**
- [ ] The steps above show the new commit.
- [ ] A second `cargo build` with nothing changed doesn't rerun the build script.

## 13. Make clippy refuse `unwrap` and `expect` outside tests

**Labels:** good first issue, enhancement, build. **Size:** S.

**Touches the same code as #6: claim one at a time.**

**Why it matters.** `CLAUDE.md` and CONTRIBUTING ("Rules worth knowing") say: no `unwrap` or `expect` outside tests. Only review enforces it today. The hardening plan's decisions table lists `unwrap_used` and `expect_used` lints for 1.0 (`.claude/plans/ai-gateway-m4b-hardening.plan.md`, D1).

**What to change.**
- Turn on `clippy::unwrap_used` and `clippy::expect_used` for the library and the binary, but not for tests. One way: `#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]` beside `#![forbid(unsafe_code)]` at the top of `src/lib.rs` and `src/main.rs`. Unit tests (`#[cfg(test)]`) and the integration tests in `tests/` stay as they are.
- If you choose `[lints.clippy]` in `Cargo.toml` instead, check that `cargo clippy --all-targets -- -D warnings` still passes, tests included.
- No code should need to change: on c15371f, `cargo clippy --lib --bins -- -W clippy::unwrap_used -W clippy::expect_used` reports nothing. If it does on the day, list the hits on the issue first.
- Leave `build.rs` alone (#12 changes it).

**How to test it.**
- `cargo clippy --all-targets -- -D warnings` passes.
- Add a temporary `.unwrap()` to a function outside tests, and check that the same command fails. Remove it, and say in the pull request that you saw it fail.
- `cargo test`.

**Done when:**
- [ ] An `unwrap` or `expect` outside tests fails clippy, and so the CI.
- [ ] Tests may still use both.

## 14. Add TypeScript SDK examples to `docs/clients.md`

**Labels:** good first issue, documentation. **Size:** S.

**Touches the same code as:** none.

**Why it matters.** `docs/clients.md` shows Python only. It says the TypeScript SDKs "take the same two settings", but gives no example.

**What to change.** In `docs/clients.md`:
- Under "Anthropic SDKs": a TypeScript example (`@anthropic-ai/sdk`, with `baseURL` and `apiKey`).
- Under "OpenAI SDK clients": a TypeScript example (`openai`, with `baseURL` and `apiKey`), and a streamed one that skips the final usage chunk with empty `choices`, like the Python one.
- Use the page's placeholder host (`https://garmr.internal.example`), key (`sk-garmr-…`) and model (`gpt-6-luna`).
- Check each example against the SDK's current docs on the day, and name the SDK versions in the pull request.

**How to test it** (free, no real API): run the examples against a local Garmr in ephemeral mode, with the stub upstream. You need Node, with the two SDKs installed in a scratch directory outside the repo.
1. In one terminal: `python3 scripts/stub-upstream.py --port 8099`.
2. Write a config, `stub.toml`, with the two providers `scripts/bench/run.sh` uses. The stub never checks a key.
   ```toml
   [[providers]]
   slug = "anthropic"
   format = "anthropic_messages"
   base_url = "http://127.0.0.1:8099"
   catalog = "anthropic"

   [[providers]]
   slug = "openai"
   format = "openai_chat"
   base_url = "http://127.0.0.1:8099/v1"
   catalog = "openai"
   ```
3. Build, then start the built binary with `DATABASE_URL` unset, in a second terminal:
   ```sh
   cargo build
   env -u DATABASE_URL GARMR_ALLOW_EPHEMERAL=1 GARMR_CONFIG=stub.toml ANTHROPIC_API_KEY=sk-ant-stub ./target/debug/garmr
   ```
   - Not `cargo run`: it sets `DATABASE_URL` from `.cargo/config.toml`, so the gateway would start durable, and `GARMR_ALLOW_EPHEMERAL` would be refused. The README's ephemeral example runs the built binary in the same way.
   - The `anthropic` provider needs `ANTHROPIC_API_KEY` set; any value works with the stub. The `openai` entry names no key.
   - To check first, run the same line with `check` at the end: the report says `store ephemeral: in memory, lost on restart`.
   - The dev key is printed once, to stderr.
4. Run each example with the base URL `http://127.0.0.1:8080` (Anthropic) or `http://127.0.0.1:8080/v1` (OpenAI), the dev key, and the model `claude-opus-5-5` or `gpt-6-luna`. The Python Anthropic example only builds the client, so add one request with a `max_tokens` such as 256. The stub answers "Hello from the stub."
   - Keep `gpt-6-luna`. The dev key has a $5 daily cap, and each request holds its dearest possible cost: a `gpt-6-astra` request with no output cap holds more than $5 (128,000 output tokens at its dearest rate), so it is refused.
5. `cargo test --test vocabulary`: the page is scanned.

**Done when:**
- [ ] Each example ran as written against the stub (say so in the pull request, with the SDK versions).
- [ ] The examples match the Python ones in style.
- [ ] No other text on the page changes.

## 15. Document admin name lookups: revoked keys and policy reads

**Labels:** good first issue, documentation. **Size:** S.

**Touches the same code as:** none.

**Why it matters.** Two behaviours of the admin API's name lookups aren't written down. They are recorded follow-ups of milestone 4b's Task 10.

**What to change.**
- In `docs/admin-api.md`, under "Naming things in a path" (line 49), add two points beside the bullet that says key labels are unique only in their membership:
  - **Revoked keys.** A key label is looked up across every key, revoked ones included (`key_id` in `src/admin/lookup.rs`, line 128, filters nothing out). So if keys in two memberships are both called `laptop`, the name is `409 ambiguous` even when one of them is revoked: use the key's id. A revoked key can still be named by its label. Inside one membership a label can't be used again, revoked or not (`keys_label_unique` in `migrations/0001_control_plane.sql`). That includes a membership that was removed and added back: it keeps its id, so its revoked keys keep their labels.
  - **Policy reads.** `GET /orgs/{id}/policy` by id answers from the gateway's memory and needs no database once the caller is authenticated. With the bootstrap token that works while Postgres is down; with an admin key it does not, because the key is looked up in Postgres first (`identify` in `src/admin_api/auth.rs`). By slug, it reads Postgres first to find the org. `GET /teams/{id}/policy` always reads Postgres (`org_policy` and `team_policy` in `src/admin_api/reads.rs`).
- Optional: the same notes, with the same wording about the bootstrap token and admin keys, in `org_policy`'s and `team_policy`'s doc comments.
- Don't change any behaviour.

**How to test it.** `cargo test --test vocabulary`. If you edit `reads.rs`, also `cargo test --lib admin_api::reads`.

**Done when:**
- [ ] Both points are on the page, in the page's style.
- [ ] Nothing else changes.

## 16. Document which certificates Garmr trusts, and how to add a private CA

**Labels:** good first issue, documentation. **Size:** S.

**Touches the same code as #1, #2 and #3 (`docs/operations.md`): claim one at a time.**

**Why it matters.** Garmr uses two trust stores: one for its providers, another for Postgres. An operator with a private certificate authority needs to know which applies where, and what to do. The hardening branch's database TLS section (`docs/operations.md#database-tls`) already says that the Postgres client trusts its bundled public roots plus any `sslrootcert`, but only to explain why `verify-ca` isn't enough. Nothing says what the provider connections trust, or how to add a private CA to either. This is in the hardening plan's "Before 1.0" list (`.claude/plans/ai-gateway-m4b-hardening.plan.md`).

**What to change.** Add a short subsection to `docs/operations.md`, after "Database TLS", and link it from the providers' "Cleartext" section. What the dependency tree shows at c15371f:
- **Providers.** reqwest 0.13.5, with its `rustls` feature, checks certificates through `rustls-platform-verifier` 0.7.1: the operating system's store. On Linux that goes through `rustls-native-certs` 0.8.5 and `openssl-probe` 0.2.2. In the image, the store is the distroless base's CA certificates.
- **Postgres.** sqlx 0.9.0, with `tls-rustls-aws-lc-rs`, checks against Mozilla's roots compiled into the binary (`webpki-roots` 1.0.11), plus any CA that `sslrootcert` in `DATABASE_URL` names. The system store isn't used.

Verify each claim before writing it:
- `cargo tree -e normal -i rustls-platform-verifier` and `cargo tree -e normal -i webpki-roots` show which crate brings each one in. For the Linux-only crates add `--target all`: `cargo tree --target all -e normal -i rustls-native-certs` and `cargo tree --target all -e normal -i openssl-probe` (without it, a non-Linux host prints nothing).
- The docs for the exact versions in `Cargo.lock` say how each store is found. On Linux, check whether `SSL_CERT_FILE` and `SSL_CERT_DIR` are honoured.

Then say what an operator does:
- a private CA in front of Postgres: `sslrootcert=<path>` with `sslmode=verify-full`, and the file mounted read-only;
- a provider (a self-hosted server with a private certificate, or a transparent TLS-inspecting proxy): add the CA to the system store, or to the image's. Garmr reads no proxy variables (`HTTPS_PROXY`), so only a transparent proxy applies.
- Adding a CA to the system store doesn't help Postgres, and `sslrootcert` doesn't help a provider.

**How to test it.** `cargo test --test vocabulary`. List the crate versions and doc pages you checked in the pull request.

**Done when:**
- [ ] The subsection names both stores, and what to do with a private CA for each.
- [ ] Each claim is checked against the locked crate versions.
- [ ] The database TLS section links to it, rather than repeating it.

## Maintainer tasks, not good-first

These were drafted as good first issues and moved here: each changes the signed release pipeline or writes launch evidence the maintainer owns.

- **Show the build commit in the image.** `garmr version` prints `commit unknown` in the image, because `.dockerignore` keeps `.git` out of the build. Add `ARG GARMR_GIT_COMMIT` to the Dockerfile's build stage, before `cargo build`, and `build-args: GARMR_GIT_COMMIT=${{ github.sha }}` to the "Build and push by digest" step of `.github/workflows/release.yml`. That workflow is the signed, SLSA-attested release pipeline, testable only on a `v*` tag; validate with `actionlint` and `zizmor`. Recorded as milestone 4b's Task 5 follow-up.
- **Run the live check's OpenAI pass.** `docs/operations.md#live-check` says the OpenAI pass of `scripts/live-openai-compatible.sh` hasn't run against OpenAI yet. Run it once (`OPENAI_API_KEY`, a few tokens, well under a cent) and record the date, the models and the result.
- **Rerun the benchmark on an idle machine.** The results in `docs/benchmarks.md` were taken on a loaded machine. Rerun `scripts/bench/run.sh` twice on an idle one (ideally Postgres outside Docker Desktop), record both runs with the hardware and load, and decide whether the strict target is per key or under concurrent load (a milestone 4b follow-up).

## Providers left out, and why

- **Fireworks.** The roadmap notes that responses don't report the priority tier. A request that asks for it would be charged at standard rates: an undercount. Closing that needs a pricing or request rule, a maintainer decision.
- **xAI.** Reasoning is reported outside `completion_tokens`. Garmr reads a `reasoning_tokens` larger than `completion_tokens` as a contradiction, so usage is uncertain. A cap also doesn't limit reasoning, so a hard-cap hold can't limit the cost. This needs usage-parser and admission work.
- **Together.** The cached-token field moves between models, and streamed usage is undocumented. This needs usage-parser work, after capturing real responses.
- **Azure OpenAI.** Garmr doesn't support its auth or its URLs yet:
  - it wants an `api-key` header, and Garmr sends only `x-api-key` or Bearer;
  - its deployment URLs carry an `api-version` query, and a `base_url` can't carry a query;
  - prices are per deployment, and the response doesn't say which.
  - This is milestone 8.
- **Gemini.** It waits for Vertex AI (milestone 8), as the README says.

## Follow-ups considered and left out

- **Splitting `src/config.rs`:** large, and moves secret and listener checks. Maintainer work.
- **One startup-warning function shared by `main.rs` and `garmr check`:** touches startup wiring that coverage leaves out. #9 tests the `check` side first.
- **The notice's log fields written twice** (`alias::warn_deprecated` and `admin_api::deprecated::log_names`): the follow-up says to share one function when a third caller appears. Not yet.
- **Fuzz or property tests for the SSE framer, the facts parsers and `ChatRewrite::apply`:** security-sensitive parsing.
- **One bearer-token parser:** authentication.
- **A catch-panic layer, the accept loop, a body deadline and an in-flight cap:** request handling before 1.0, maintainer work.
- **The `metering.rs` split, `cost_if`'s clone, the cost basis after a fallback, and the cost headers on more responses:** accounting.
- **The failed-call wording in `docs/usage-accounting.md` and `src/metering.rs`:** accounting text tied to a pricing decision, with a `CLAUDE.md` rule to match.
- **Preferring unrevoked keys in name lookups, and a schema CHECK for the not-a-UUID rule:** keys. #15 documents today's behaviour instead.
- **Explicit start times for the other Postgres suites' policies:** budget tests.
- **`garmr check` not checking a durable seed against the catalogs:** price overrides. `serve` warns rather than fails there, so the follow-up's premise needs a maintainer look.
- **`503 starting` and the drain window:** a startup restructuring.
- **Pinning the Dockerfile frontend, `cargo auditable`, a weekly advisory check, and `promtool` in CI:** supply chain and workflows.
- **`init` writing `garmr.toml` while `serve` reads `config/gateway.toml`:** a quickstart decision for the README rewrite.
