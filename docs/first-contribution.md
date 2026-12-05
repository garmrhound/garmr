# Your first contribution

This page is for someone new to Garmr. It covers what you need, how to run the tests, how a change gets in, and what happens after you open a pull request. It has two worked examples: a small CLI fix, and a new hosted provider. It does not replace [CONTRIBUTING.md](../CONTRIBUTING.md), which has the rules. Read that before you open a pull request.

## What Garmr is

Garmr is a gateway, written in Rust, that sits between an org and its LLM providers. Every request carries a gateway key, which Garmr checks before it sends the request on with the provider's own key. Garmr also checks each request against the org, team and member budgets, and it records what each request cost.

## What you need

- **The Rust toolchain.** [`rust-toolchain.toml`](../rust-toolchain.toml) asks for the stable channel, with rustfmt, clippy and llvm-tools. Install rustup from [rustup.rs](https://rustup.rs). The first `cargo` command in the repo then installs that toolchain. The `rust-version` in [`Cargo.toml`](../Cargo.toml) is the oldest compiler Garmr supports.
- **Docker.** The database tests use a Postgres container, defined in [`compose.yaml`](../compose.yaml).
- **Python 3 (optional).** Some tests run a fake upstream written in Python. They skip, with a message, when `python3` is missing.

You don't need a provider key to contribute, and no test calls a real provider. The one exception is the live check of a new provider (Step 7). If you can't run it, say so in your pull request, and a maintainer runs it before merge.

## Your first run

Fork [garmrhound/garmr](https://github.com/garmrhound/garmr) on GitHub first. Then clone your fork, and run the tests:

```sh
git clone https://github.com/<you>/garmr.git
cd garmr
docker compose up -d --wait postgres
cargo test
```

- `--wait` returns once the Postgres container is healthy.
- `cargo test` takes its `DATABASE_URL` from [`.cargo/config.toml`](../.cargo/config.toml), which points at that container. A `DATABASE_URL` already set in your shell wins.
- The first build takes a few minutes. Later runs reuse it.
- Each test binary ends with a `test result:` line. If a test fails, cargo lists its name at the end of the output.
- If the database tests fail with a connection error, check that the container is running: `docker compose ps postgres`.

## Before you open a pull request

Every pull request must pass the checks in [Running the checks](../CONTRIBUTING.md#running-the-checks). That section is the list to follow. This guide does not copy it.

## Words you will meet

- **Wire format**: the request and response shape a provider speaks. Garmr has two: `anthropic_messages` (Anthropic's Messages API) and `openai_chat` (OpenAI's Chat Completions API).
- **Catalog**: a provider's built-in price list. It is a file in `catalog/`, compiled into the binary.
- **Ledger**: the `ledger_entries` table in Postgres, where spend is recorded. Each finished request writes one `settle` row.
- **Self-hosted**: a provider priced in the config, under `[providers.models."<model>"]`, not in a built-in catalog. Garmr treats it as self-hosted, whoever runs the server.
- **Loopback**: an address only this machine can reach, such as `127.0.0.1`.

## Where things live

Ten places cover most of the code.

- `src/proxy/`: the two routes, `POST /v1/messages` and `POST /v1/chat/completions`. See [request flow](request-flow.md).
- `src/budget/`: the check before a request is sent, and what it counts afterwards. See [usage accounting](usage-accounting.md).
- `src/pricing/` and `catalog/`: the price catalogs and the cost formula. See [OpenAI Chat pricing](usage-accounting.md#openai-chat-pricing).
- `src/provider/`: the two wire formats and the provider registry. See [providers](operations.md#providers).
- `src/store/`: Postgres, the spend ledger and the writer. See [data model](data-model.md).
- `src/admin_api/` and `src/admin/`: the admin API. See the [admin API guide](admin-api.md) and the [API spec](admin-api.openapi.yaml).
- `src/config/`: the config file and its secrets. See [checking a config](operations.md#checking-a-config-before-starting).
- `src/metrics/`: the Prometheus metrics. See [metrics](operations.md#metrics).
- `docs/`: these pages. See the [index](README.md).
- `tests/`: integration tests. They drive the real router against a fake upstream. See [writing tests](../CONTRIBUTING.md#writing-tests).

## How to pick an issue

Look for issues with the [`good first issue`](https://github.com/garmrhound/garmr/labels/good%20first%20issue) label. Choose one you understand. Comment on it to say you're taking it, so two people don't do the same work. If a step is unclear, ask on the issue before you start.

<!-- TODO: once Discussions is enabled (launch day), add: "For questions that aren't about one issue, use [Discussions](https://github.com/garmrhound/garmr/discussions)." -->

If nothing fits, a small fix can go straight to a pull request: a typo, a clear bug, or a missing test. For anything bigger, open an issue first. That way you won't write code that goes in a different direction ([CONTRIBUTING.md](../CONTRIBUTING.md#before-you-start)).

## How work is done here

- **Plan first.** Say what you will change and why, in the issue or the pull request.
- **Tests first.** Write a test that fails. Then write the code that makes it pass, then tidy up. Use Arrange, Act, Assert, and name each test for the behaviour it checks. See [writing tests](../CONTRIBUTING.md#writing-tests).
- **Small pull requests.** Keep each one to a single change that makes sense on its own. Large, generated changes are hard to review.
- **Conventional commit messages**, such as `fix: count cache reads in the stream parser`. The types are `feat`, `fix`, `refactor`, `docs`, `test`, `chore`, `perf` and `ci`.
- **Sign off every commit** with `git commit -s`. The sign-off certifies the [Developer Certificate of Origin](../CONTRIBUTING.md#developer-certificate-of-origin). To check a branch, run `scripts/check-dco.sh main HEAD`.
- **AI tools are allowed.** Name the tool in the pull request, and say which parts it helped with. You must be able to explain every line. See [AI assistance](ai-assistance.md).

## Garmr's words

Garmr uses a fixed set of words, and some are easy to mix up. A member is a person or an agent that holds keys. An unpriced model is one that nothing prices. Use the current words in code, docs and issues. The [glossary](glossary.md) defines each one. [Deprecations](deprecations.md) lists the older names that the config still reads, and the names that changed in output.

## Worked example: a small CLI fix

Most good first issues are small. This example shows the whole loop at that size, with issue [#17](https://github.com/garmrhound/garmr/issues/17): "Let `garmr <command> --help` print the usage and exit 0". It doesn't give you the finished fix. The issue is left open for a newcomer, and that may be you. If it is closed when you read this, the steps still show the loop.

The line numbers below were right when this was written. If one is off, search for the name instead.

1. **Claim the issue.** Read [#17](https://github.com/garmrhound/garmr/issues/17) in full. It says what to change, how to test it, and when it is done. Then comment on it to say you're taking it. Issues #16 and #14 change the same code, so claim only one of the three at a time.

2. **Make a branch** from the latest `main`. `origin` is your fork, from [your first run](#your-first-run). Add `garmrhound/garmr` as `upstream` once, then bring your `main` up to date and branch from it:

   ```sh
   git remote add upstream https://github.com/garmrhound/garmr.git   # once per clone
   git switch main
   git pull --ff-only upstream main
   git switch -c fix/command-help
   ```

3. **Find the code.** First, see the bug:

   ```sh
   cargo run -- init --help
   echo $?
   ```

   It prints ``garmr: unknown option `--help` (expected --path)``, then the usage, and `echo $?` prints `64`. The other commands fail the same way.

   The arguments are read in `src/cli.rs`. `parse_args` (line 77) splits off the first argument, the command (line 79), and matches on it (line 82). Commands that take no options pass the rest to `no_more`, which refuses anything. `init` and `check` pass it to `path_option`, which knows only `--path` or `--config`. Neither knows `--help`. Only `help`, `--help` or `-h` in the command's place gives `Command::Help` (line 92).

   Then look at `main` in `src/main.rs`. For `Command::Help`, it prints `USAGE` to stdout and exits 0 (line 65). For an error, it prints the message and the usage to stderr, and exits 64 (lines 66 to 69). So `main` already does the right thing. The fix belongs in `parse_args` alone.

4. **Write the tests first.** Write two: one for the parsing, and one that runs the real binary.

   The unit test goes in `src/cli.rs`, in `mod tests` at the bottom (line 128), beside `unknown_and_extra_arguments_are_errors`. The module's `parse` helper (line 131) calls `parse_args` with a list of `&str`:

   ```rust
   #[test]
   fn a_help_flag_after_any_command_asks_for_help() {
       for command in ["serve", "init", "check", "version", "keygen", "help"] {
           for flag in ["--help", "-h"] {
               // Act
               let parsed = parse(&[command, flag]);

               // Assert
               assert_eq!(parsed, Ok(Command::Help), "garmr {command} {flag}");
           }
       }
   }
   ```

   The binary test goes in `tests/it/init_check.rs`, beside `a_bad_option_is_a_usage_error`. Use the file's helpers: `scratch()` makes an empty directory, `garmr(dir, args, env)` runs the binary there with only `env` set, and `text()` reads its output as a `String`.

   ```rust
   #[test]
   fn init_help_prints_the_usage_and_writes_nothing() {
       // Arrange
       let dir = scratch();

       // Act
       let output = garmr(&dir, &["init", "--help"], &[]);

       // Assert
       assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
       assert!(text(&output.stdout).contains("Usage:"));
       assert!(!dir.join("garmr.toml").exists());
   }
   ```

   The last line matters. Help wins over everything else, so `garmr init --help` must never write a file. The issue asks for one more case: a flag after an option, as in `init --path x --help`. Write that unit test yourself now, in the same form. It fails too until step 6.

5. **Run the tests, and watch them fail.** Neither command needs Postgres.

   ```sh
   cargo test --lib cli::tests
   cargo test --test it init_check::
   ```

   The first unit test stops at the first command it tries:

   ```
   assertion `left == right` failed: garmr serve --help
     left: Err("unexpected argument `--help`")
    right: Ok(Help)
   ```

   The binary test first prints the binary's stderr, which is the usage. Then it fails with `left: Some(64)` and `right: Some(0)`: the exit code is 64, not 0. If a new test passes before you change any code, it doesn't test the bug. Look at it again.

6. **Make them pass.** Change `parse_args` only. Between `split_first` (line 79) and the `match` (line 82), look through `rest`. If any argument there is `--help` or `-h`, return `Ok(Command::Help)` straight away. Doing this before the `match` is what makes help win: `no_more` and `path_option` never see the flag, so nothing is checked, started or written. `main` needs no change.

   Run the two commands from step 5 again. Both pass now. Then finish what the issue asks:

   - Check that your unit test for a flag after an option passes too.
   - Add a line to `CHANGELOG.md`, under `## [Unreleased]`, in a `### Fixed` group (add the heading after `### Changed` if it isn't there yet).
   - The issue's last point, that an unknown option still exits 64, is the existing test `a_bad_option_is_a_usage_error`. It must still pass.

7. **Commit, signed off.**

   ```sh
   git add src/cli.rs tests/it/init_check.rs CHANGELOG.md
   git commit -s -m "fix: print the usage for --help after any command"
   ```

   The type is `fix`, because the issue is a bug. `-s` adds the sign-off for the [Developer Certificate of Origin](../CONTRIBUTING.md#developer-certificate-of-origin).

8. **Run the checks.** Run every command in [Running the checks](../CONTRIBUTING.md#running-the-checks), and fix what they find. Run them after you commit: the last one, `scripts/check-dco.sh main HEAD`, checks your branch's commits, and fails if there are none. If `cargo fmt --check` fails, `cargo fmt` fixes the formatting for you. Commit each fix with `-s` too.

9. **Push the branch to your fork.**

   ```sh
   git push -u origin fix/command-help
   ```

10. **Open the pull request** on GitHub, from your branch to `main` in `garmrhound/garmr`. After the push, your fork's page shows a "Compare & pull request" button. In the description:

    - Write `Closes #17`, so the issue closes when the pull request is merged.
    - Say which checks you ran, and that they passed.
    - Name any AI tool you used, and which parts it helped with.

    Then read [After you open it](#after-you-open-it).

## Worked example: a hosted provider with a built-in catalog

This example adds a new OpenAI-compatible hosted provider, with its own built-in price catalog and a live check. Replace `<name>` with the catalog's name in lower case, `<NAME>` with the same name in capitals, and `<slug>` with the provider's slug. Use your own values everywhere they appear.

Check each step against the code. The code is the source of truth. If a step doesn't match what you find, say so in your issue.

### Choose how the provider is priced

There are two ways to price a provider.

- **Config prices.** Write the rates in the config under `[providers.models."<model>"]`. No code change is needed. Garmr then treats the provider as self-hosted. It caps `max_tokens` on each request, and it replaces the provider's error bodies with a fixed body. Use this for a server you run, or for a hosted provider with no catalog. See [providers](operations.md#providers).
- **A built-in catalog.** Garmr keeps the provider's own caps, and it passes the provider's error bodies through. The catalog is compiled into the binary, so this needs a code change. The steps below take this route.

### Step 1. Read the pricing page

Copy every rate from the provider's pricing page. Never use a number from memory. Each rate is in USD per million tokens. Copy the model IDs too, exactly as the API accepts them.

Put the page's address and the date you read it in the file's header comment, as `catalog/openai.toml` does.

Each tier key must be one of `default`, `flex`, `priority` or `ultrafast`. Those are OpenAI's service-tier names (`src/usage/dimension.rs`). A provider with one price per model uses only `default`. Every model needs a `default` tier.

A provider whose responses leave out `service_tier` gets the flag `assumed_service_tier` on every settle row. For a catalog with only a `default` tier, that is expected, and the amount is still right. See [OpenAI Chat pricing](usage-accounting.md#openai-chat-pricing).

### Step 2. Add the catalog file

Create `catalog/<name>.toml`. Use `catalog/openai.toml` as the model for its layout.

- `provider = "<name>"`. It must match the name you register in step 3. A test checks it.
- `version`: a non-empty string. The existing file uses the date it was read.
- For each model: `name`, `ids`, `effective_from` (a plain date), `context_window` and `max_output`. Then a `[models.tiers.<tier>]` table with `input`, `cached_input`, `output` and, optionally, `cache_write`. A model with `long_context_above_tokens` also needs `long_context` rates on each tier.

Startup checks the file, and the gateway refuses to start if the file breaks a rule:

- every rate is above $0 and at most $1,000, with at most six decimal places;
- `cached_input` is no more than `input`, and `input` is no more than `cache_write`;
- `max_output` is above 0 and no more than `context_window`;
- each model ID is unique within the file.

The rules are in `src/pricing/chat_file.rs` and `src/pricing/chat.rs`.

Published entries are never edited. To change a price, add a new entry with a later `effective_from`, and bump `version`.

### Step 3. Register the catalog in the code

In `src/pricing/catalog.rs`:

1. Add `const BUILT_IN_<NAME>: &str = include_str!("../../catalog/<name>.toml");` next to `BUILT_IN_OPENAI`.
2. Add `("<name>", WireFormat::OpenAiChat)` to `BUILT_IN_CATALOGS`, and change the array's length from 2 to 3.
3. Add an arm to `Catalog::built_in_named`: `"<name>" => Self::from_openai_chat_toml(BUILT_IN_<NAME>),`.

Two other places read that list, so they need no change. `src/config/providers.rs` accepts `catalog = "<name>"` only for an entry in `BUILT_IN_CATALOGS`. `garmr version` (`src/cli/version.rs`) prints each entry. The only other place that names a catalog is the zero-config OpenAI entry in `src/config.rs`, which a new provider doesn't need.

### Step 4. Add the provider to the config

```toml
[[providers]]
slug = "<slug>"
format = "openai_chat"
base_url = "https://<host>/v1"
api_key_env = "<NAME>_API_KEY"
catalog = "<name>"
```

The slug is yours to choose. It doesn't have to match the catalog's name. For example, a provider with the slug `openai-eu` can use the `openai` catalog. The registry renames the catalog to the slug (`src/provider/registry.rs`).

The config check (`src/config/providers.rs`) enforces these rules:

- `catalog` must name a built-in catalog for `openai_chat`. A provider with a catalog takes no `models` or `default_model`, and it can't use the `ollama` quirk.
- `api_key_env` names the one variable that holds this provider's key. Use `A-Z`, `0-9` and `_` only, and don't start with a digit. No other provider may read it. It can't start with `GARMR_`, be one of Garmr's own secrets, or end in `_FILE`.
- `base_url` must use `https`, unless the host is a loopback address or `allow_cleartext = true` is set. It may not include a user name, a password, a query or a fragment.
- A model ID that the catalog lists can't belong to another provider of the same wire format. Startup refuses the config if it does.
- Leave `stream_usage` out. Garmr then asks each stream for usage (`inject`). Set `stream_usage = "always_sent"` only if the provider reports usage in every stream without being asked.

Then check the file. The check makes no network call. It reads the key variable named by `api_key_env`, so set that variable to any value first. Replace `<NAME>` with its name:

```sh
<NAME>_API_KEY=placeholder cargo run -- check --config path/to/gateway.toml
```

The output lists each model the catalog routes, with its price source, such as `catalog 2026-11-07`. See [checking a config](operations.md#checking-a-config-before-starting).

If `check` says the built-in catalog could not be loaded, it doesn't say which rule broke. Run `cargo test --lib pricing::catalog`. The failure prints the rule, and the model's name when the rule is about one model.

### Step 5. Write the tests first

Write each test before the code it checks, and watch it fail.

- **The catalog.** A test in `src/pricing/catalog_tests.rs` that loads `<name>` and checks one ID, one rate and one tier. `built_in_catalogs_load_by_name_in_their_own_format` already loads every built-in catalog, so it will cover the new file too. `src/pricing/chat_tests.rs` shows how the OpenAI catalog is used in tests.
- **The config.** Tests in `src/config/providers_tests.rs`, beside `an_openai_provider_may_use_the_built_in_openai_catalog` and `a_provider_with_a_catalog_takes_no_models_or_default_model`.
- **Routing.** A test in `src/provider/registry_tests.rs`, beside `catalog_models_route_to_the_provider_using_the_catalog`.
- **Responses.** Save one plain answer and one streamed answer from your provider as fixtures in `tests/fixtures/`, named `<name>_chat_completion.json` and `<name>_chat_stream.sse`, as the OpenAI ones are. Recording them takes a live call with your key. Remove anything that identifies your account, and keep the key out of the files. If you can't record them, ask on the issue, and a maintainer does.
- **An end-to-end test.** Add `tests/it/chat_<name>.rs`, modelled on `tests/it/chat_completions.rs`, and declare it in `tests/it/main.rs` (`mod chat_<name>;`): the integration tests are one binary, and a file that isn't a module there never runs. Write your own `providers()` config and request body. Reuse the helpers in `tests/it/common/openai.rs`: `app`, `strict`, `chat`, `fixture`, `only_request` and `openai_answering`. The test serves your fixture from a fake upstream, then asserts the usage counts, that `usage_uncertain` is false, and the settled cost. `budget_spend(record)` gives the settled amount, as in `tests/it/chat_completions.rs`.
- **Uncertain usage.** If the record's `usage_uncertain` is true, stop. Don't change the parser or weaken the assertion to make the test pass. Post the fixture in your issue instead.

Then run `cargo test`.

### Step 6. Document it

- `docs/operations.md`: the `catalog` row of the providers table names the built-in catalogs. Add `<name>` to it.
- `docs/usage-accounting.md`, under "OpenAI Chat pricing": the hosted catalog bullet names `catalog/openai.toml`. Add the new file.
- `config/gateway.example.toml`: add a commented block for your provider, beside the commented OpenAI example, in the same form.
- The README and `CLAUDE.md` are for the maintainers to edit: the README's list of providers and `CLAUDE.md`'s module map. In your pull request, say what you think each should say.

### Step 7. Run a live check

The live check calls a real provider, so it uses your key and may cost money. If you can't run it, say so in your pull request, and a maintainer runs it before merge.

`scripts/live-openai-compatible.sh` runs the gateway against a real provider and checks the results. Before you run it, the script needs:

- A base provider for its main pass: Ollama on this machine with its default model pulled (`ollama pull llama3.1:latest`), or OpenRouter with a free key. Without one, the script stops early.
- `docker`, `cargo`, `curl`, `jq` and `openssl`.
- Docker running, for the compose Postgres (the script starts it itself), and ports 18080, 18081 and 19464 free.

A catalog provider can't be the main provider (`PROVIDER=`). The config the script writes gives its main provider `"0"` rates, and a provider with a catalog refuses models. The script's ledger check also expects `$0` and `configured_free` on every settle row. So your provider gets a pass of its own, copied from the OpenAI pass:

1. Copy the `openai` block. It is written only when `OPENAI_API_KEY` is set. Write your block the same way, gated on your key variable (`<NAME>_API_KEY`). Put it before the `openai` block. The forwarding step appends `unlisted_models = "forward"` to the file's last table, so a block written after `openai` would receive that line.
2. Copy the OpenAI pass's checks: one plain and one streamed request. Each settle row must show tokens above zero, the outcome `completed`, and a cost above $0. That pass is the section headed `== OpenAI:` in the output. If your provider doesn't report `service_tier`, each row carries the flag `assumed_service_tier`. That is expected (see Step 1 of this guide).
3. Copy the cap check too. The script's first check (`== 1. max_completion_tokens: 5`) sends `max_completion_tokens: 5` with the prompt "Count from 1 to 50.", and the answer must use at most 5 completion tokens. That check runs only against the main provider, so it never tests yours. Send the same request to your provider. If the answer has more than 5 completion tokens, stop and post the result in your issue. Garmr leaves a catalog provider's caps alone, so a provider that ignores its cap can cost more than Garmr held. A maintainer decides what happens next.
4. Add your key to the list the script searches the gateway's log for: the lines near the end that append to `$work/secrets`. The check then covers your key too.

Run the script with the base provider and your key:

```sh
<NAME>_API_KEY=... OPENROUTER_API_KEY=... PROVIDER=openrouter scripts/live-openai-compatible.sh
```

The pass costs real money. Before you run it, write the expected cost in the pull request: the model, the number of requests and the dollars. The OpenAI pass uses the cheapest model in its catalog by default (`gpt-6-luna`), and caps each request at 16 output tokens.

### Step 8. Open the pull request

- Commit with `git commit -s`. Use a message such as `feat: add the <name> built-in catalog`, and put the sources and the date in the body.
- Push your branch to your fork, then open the pull request against `main` in `garmrhound/garmr`.
- In the pull request, name any AI tool you used, link the issue, and summarise the test results and the live check. Never paste a key, a token, a prompt or a response.

## After you open it

A maintainer replies to every pull request within three working days, even if only to say when a full review will happen. Checks run in CI on each push (a first pull request may wait for a maintainer to approve the run); if one fails, the log says which, and you can push a fix to the same branch. Reviews ask questions, and answering them is the normal path to a merge, not a sign something is wrong. If three working days pass with no reply, comment on the pull request to nudge it.
