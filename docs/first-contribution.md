# Your first contribution

This page is for someone new to Garmr. It covers what you need, how to run the tests, how a change gets in, and one worked example. It does not replace [CONTRIBUTING.md](../CONTRIBUTING.md), which has the rules. Read that before you open a pull request.

## What Garmr is

Garmr is a gateway, written in Rust, that sits between an org and its LLM providers. Every request carries a gateway key, which Garmr checks before it sends the request on with the provider's own key. Garmr also checks each request against the org's budgets, and it records what each request cost.

## What you need

- **The Rust toolchain.** [`rust-toolchain.toml`](../rust-toolchain.toml) asks for the stable channel, with rustfmt, clippy and llvm-tools. The first `cargo` command in the repo installs it with rustup. The `rust-version` in [`Cargo.toml`](../Cargo.toml) is the oldest compiler Garmr supports.
- **Docker.** The database tests use a Postgres container, defined in [`compose.yaml`](../compose.yaml).
- **Python 3 (optional).** Some tests run a fake upstream written in Python. They skip, with a message, when `python3` is missing.

You don't need a provider key. No test calls a real provider.

## Your first run

```sh
git clone https://github.com/garmrhound/garmr.git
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

Look for issues with the [`good first issue`](https://github.com/garmrhound/garmr/labels/good%20first%20issue) label. Choose one you understand. If a step is unclear, ask on the issue before you start.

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

### Step 5. Write the tests first

Write each test before the code it checks, and watch it fail.

- **The catalog.** A test in `src/pricing/catalog_tests.rs` that loads `<name>` and checks one ID, one rate and one tier. `built_in_catalogs_load_by_name_in_their_own_format` already loads every built-in catalog, so it will cover the new file too. `src/pricing/chat_tests.rs` shows how the OpenAI catalog is used in tests.
- **The config.** Tests in `src/config/providers_tests.rs`, beside `an_openai_provider_may_use_the_built_in_openai_catalog` and `a_provider_with_a_catalog_takes_no_models_or_default_model`.
- **Routing.** A test in `src/provider/registry_tests.rs`, beside `catalog_models_route_to_the_provider_using_the_catalog`.

Then run `cargo test`.

### Step 6. Document it

- `docs/operations.md`: the `catalog` row of the providers table names the built-in catalogs. Add `<name>` to it.
- `docs/usage-accounting.md`, under "OpenAI Chat pricing": the hosted catalog bullet names `catalog/openai.toml`. Add the new file.
- The README's list of supported providers is for the maintainers to change. Say in your pull request whether you think the list should change.

### Step 7. Run a live check

`scripts/live-openai-compatible.sh` runs the gateway against a real provider and checks the results. A catalog provider can't be the script's main provider (`PROVIDER=`), for two reasons. The config the script writes gives its main provider `"0"` rates, and a provider with a catalog refuses models. The script's ledger check also expects `$0` and `configured_free` on every settle row.

Copy the OpenAI pass instead. Its config block is written only when `OPENAI_API_KEY` is set, in the block that appends `[[providers]]` for `openai` with `catalog = "openai"`. Its pass sends one plain and one streamed request, then checks each settle row for tokens, a completed outcome and a cost above $0 (the block headed `== OpenAI:`). Do the same for your provider, gated on your key variable.

Then:

- Add your key to the list the script searches the gateway's log for, which is the block of `printf '%s\n' ... >>"$work/secrets"` lines near the end. The check then covers your key too.
- The script needs `docker`, `cargo`, `curl`, `jq` and `openssl`, the compose Postgres running, and ports 18080, 18081 and 19464 free.
- The pass costs real money. Before you run it, write the expected cost in the pull request: the model, the number of requests and the dollars. The OpenAI pass uses the cheapest model in its catalog by default (`gpt-6-luna`), and caps each request at 16 output tokens.

### Step 8. Open the pull request

- Commit with `git commit -s`. Use a message such as `feat: add the <name> built-in catalog`, and put the sources and the date in the body.
- In the pull request, name any AI tool you used, link the issue, and summarise the test results and the live check. Never paste a key, a token, a prompt or a response.
