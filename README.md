<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/brand/garmr-logo-on-dark.svg">
    <img src="assets/brand/garmr-logo-on-light.svg" alt="Garmr" width="300">
  </picture>
</p>

# Garmr

Garmr is an LLM gateway in one small container, written in Rust. It gives each member and team dollar and token budgets, checks every request against them before sending it, and records what each request cost. It serves Anthropic's Messages API and OpenAI's Chat Completions API (OpenAI, vLLM and Ollama). Clients change only their base URL and key.

![Garmr's demo against a stub provider: a request with its cost and budget headers, one refused before it is sent, 200 requests at once against a $1.00 cap, then the budget endpoint and the metrics](assets/demo.gif)

The recording is [`scripts/demo.sh`](scripts/demo.sh) as it ran on a GitHub runner, against a stub provider with no real API, recorded with [VHS](https://github.com/charmbracelet/vhs) from [`scripts/demo.tape`](scripts/demo.tape) and not edited. The script stops with an error the moment a line on screen is not what it claims, and CI runs it. Its burst is one gateway with its spend in memory, not the audit's runs on Postgres: those are in [the audit](docs/audit.md).

Its aim is **dollar caps that hold when many requests arrive at once, and recorded cost that matches the provider's invoice.** What the tests show so far, against a stub provider and a fixed price table (the [gateway audit](docs/audit.md), two runs at a public commit, raw results committed):

- **The hard cap held under a burst.** 200 requests at once against a $1.00 cap spent at most 0.94 times the cap as Garmr counted it, and at most 0.91 times in true cost, in every scenario of both runs. The audit's bound is 1.05 times. The soft cap doesn't bound a burst, by design: it let 3.6 to 26 times the cap through, and how much depends on how fast settlements land, so the audit reports it for both runs rather than bounding it.
- **Settlement is exact where the provider reports usage.** In the cache-heavy, reasoning and over-estimate workloads, every request (12,000 a run) was recorded at its true cost to the micro-dollar, cached and reasoning tokens included.
- **Missing usage is never charged low.** A stream that ends without its usage is flagged and charged at least its true cost.

Matching a real invoice isn't shown yet: the audit compares Garmr with an independent calculation of its own documented billing rules, not with a provider's bill. Reconciling with provider reports is milestone 13.

**Built with Claude Code.** Much of Garmr's code, tests and docs is written with Claude Code, Anthropic's coding agent, and the maintainer decides what goes in. Tests come first, and cover about 97% of lines; CI fails below 80%. Every change then gets two independent reviews, one for Rust and one for security, each by a separate review agent, and every finding is checked against the code before it is fixed or recorded as deferred. The rules for contributions, AI-assisted or not, are in [AI assistance](docs/ai-assistance.md).

> **Status: before 1.0.** Milestones 1 to 4b are complete (budgets, admin keys, visibility, OpenAI-compatible providers, and first run and developer experience). Milestone 5a's five slices are merged (the request kernel, admission from memory with the hard cap's two-zone admission off by default, the budget read and pre-flight cost, model aliases with fallback, and the decision lookup); some of its review follow-ups are still open. Read [limitations](docs/limitations.md) before deploying.

## Quick start

You need an Anthropic API key exported as `ANTHROPIC_API_KEY`. With no key, [try it without a key](#try-it-without-a-key) against a stub provider instead. Run Garmr one of three ways.

### From a release

The [v0.1.0](https://github.com/garmrhound/garmr/releases/tag/v0.1.0) container image (linux/amd64 and linux/arm64), with Docker and no build:

```sh
docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY ghcr.io/garmrhound/garmr:0.1.0
```

Or its static Linux binary, with no Docker (x86_64 here; `aarch64-unknown-linux-musl` for Arm). Check it against `SHA256SUMS` and set the executable bit, which a download loses:

```sh
curl -fLO https://github.com/garmrhound/garmr/releases/download/v0.1.0/garmr-0.1.0-x86_64-unknown-linux-musl
curl -fLO https://github.com/garmrhound/garmr/releases/download/v0.1.0/SHA256SUMS
sha256sum --check --ignore-missing SHA256SUMS
chmod +x garmr-0.1.0-x86_64-unknown-linux-musl
./garmr-0.1.0-x86_64-unknown-linux-musl
```

Both are signed with cosign (keyless); the header of [`release.yml`](.github/workflows/release.yml) lists the commands that verify them.

### From source

This README describes `main`, which may be ahead of the release: the [changelog](CHANGELOG.md)'s Unreleased section lists the difference. With Docker:

```sh
git clone https://github.com/garmrhound/garmr && cd garmr
docker build -t garmr .
docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr
```

The first build takes a few minutes.

### Send a request

With no config file and no database, Garmr starts in [ephemeral mode](#without-a-database-ephemeral-mode) and prints a dev key once to stderr, with a $5 daily hard cap. From another terminal, send one request with that key:

```sh
curl -sS -D - http://127.0.0.1:8080/v1/messages \
  -H "x-api-key: sk-garmr-..." \
  -H "anthropic-version: 2023-06-01" \
  -H "content-type: application/json" \
  -d '{"model": "claude-haiku-5-5", "max_tokens": 64,
       "messages": [{"role": "user", "content": "Hello"}]}'
```

This calls Anthropic for real, for a fraction of a cent. The response headers show what the request cost (`x-garmr-cost-usd`) and what is left of today's budget (`x-garmr-budget-remaining-usd`). The remaining figure is taken before the request runs and already leaves out what was held for it, so it reads lower than the cap minus the cost ([limitations](docs/limitations.md)). Ctrl-C stops Garmr, and its keys and spend go with it.

The recording at the top of this page is this same flow, run by [`scripts/demo.sh`](scripts/demo.sh) against a stub provider.

### Try it without a key

[`scripts/stub-upstream.py`](scripts/stub-upstream.py) stands in for Anthropic: it answers every request with fixed token counts and calls nothing, so you need no key and nothing is billed. It needs Python 3. Point the `anthropic` provider at it with a config file, start it where Garmr can reach it, and run Garmr with that config. With the image built [from source](#from-source) (the release image, `ghcr.io/garmrhound/garmr:0.1.0`, works the same in place of `garmr`):

```sh
cat > stub.toml <<'EOF'
[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "http://host.docker.internal:8099"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"
allow_cleartext = true
EOF
chmod 644 stub.toml   # read by the image's nonroot user

# Docker Desktop: as is. Linux: the stub must listen on the Docker bridge's
# gateway, so add --host "$(docker network inspect bridge --format '{{(index .IPAM.Config 0).Gateway}}')"
python3 scripts/stub-upstream.py --port 8099 &

docker run --rm -p 127.0.0.1:8080:8080 --add-host host.docker.internal:host-gateway \
  -v "$PWD/stub.toml:/etc/garmr/stub.toml:ro" \
  -e GARMR_CONFIG=/etc/garmr/stub.toml -e GARMR_ALLOW_EPHEMERAL=1 \
  -e ANTHROPIC_API_KEY=stub garmr
```

Inside the container, `127.0.0.1` is the container itself, so the config names `host.docker.internal`, and plain `http://` to anything but loopback needs `allow_cleartext`. A config file without a database needs `GARMR_ALLOW_EPHEMERAL=1`. This is the wiring [`scripts/first-run.sh`](scripts/first-run.sh) uses in CI, and CI also runs the block above as written ([`scripts/readme-stub.sh`](scripts/readme-stub.sh), with the Linux `--host` its comment describes). With a build instead of the image ([without a database](#without-a-database-ephemeral-mode) shows how), the stub can stay on loopback:

```sh
./target/release/garmr init   # writes garmr.toml
sed -i.bak 's|https://api.anthropic.com|http://127.0.0.1:8099|' garmr.toml
python3 scripts/stub-upstream.py --port 8099 &
GARMR_CONFIG=garmr.toml GARMR_ALLOW_EPHEMERAL=1 ANTHROPIC_API_KEY=stub ./target/release/garmr
```

Either way Garmr prints a dev key to stderr; send the request above with it. The cost headers price the stub's counts at the catalog's real rates. Ctrl-C stops Garmr but not the stub, which keeps port 8099 until you stop it: `kill %1` in the same shell.

## Connect a client

Clients change only the base URL and the key. Send the gateway key as `x-api-key` or `Authorization: Bearer`; if both are present they must carry the same key. Anthropic-format clients go to `/v1/messages`. OpenAI-format clients go to `/v1/chat/completions`, where the model name picks the provider, an `openai_chat` entry under `[[providers]]` (see [providers](docs/operations.md#providers)). In the quick start, add `-e OPENAI_API_KEY` to `docker run` for OpenAI's models.

| Client | Base URL | Key |
|---|---|---|
| Anthropic SDK, Python and TypeScript | `http://127.0.0.1:8080`, as `base_url`, `baseURL` or `ANTHROPIC_BASE_URL` | `api_key`, `apiKey` or `ANTHROPIC_API_KEY` |
| OpenAI SDK, Python and TypeScript | `http://127.0.0.1:8080/v1`, as `base_url`, `baseURL` or `OPENAI_BASE_URL` | `api_key`, `apiKey` or `OPENAI_API_KEY` |
| Vercel AI SDK | `/v1`, in `createAnthropic` or `createOpenAI` (then `openai.chat(…)`) | `apiKey` |
| LangChain | `base_url` on `ChatAnthropic` (root) or `ChatOpenAI` (`/v1`) | `api_key` |
| OpenAI Agents SDK | an `AsyncOpenAI` client on `/v1`, set to Chat Completions, tracing off | `api_key` |
| Claude Code, Claude Agent SDK | `ANTHROPIC_BASE_URL` | `ANTHROPIC_AUTH_TOKEN` |
| Cursor | its OpenAI base URL override, `/v1`, reachable from Cursor's servers | its OpenAI API key field |

Python, with either SDK:

```python
import anthropic
from openai import OpenAI

claude = anthropic.Anthropic(base_url="http://127.0.0.1:8080", api_key="sk-garmr-...")
gpt = OpenAI(base_url="http://127.0.0.1:8080/v1", api_key="sk-garmr-...")
```

Claude Code, in the shell or the `env` block of `~/.claude/settings.json`:

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:8080
export ANTHROPIC_AUTH_TOKEN=sk-garmr-...
unset ANTHROPIC_API_KEY   # an Anthropic key here would bypass Garmr
```

Every client's snippet, Claude Code's managed settings (which keep developers from going around Garmr), the errors and advice for agents are in [connecting clients](docs/clients.md).

## Two modes

One image, two modes, chosen by whether `DATABASE_URL` is set.

| | Ephemeral (no database) | Durable (Postgres) |
|---|---|---|
| For | trying Garmr | teams and production |
| Keys | a dev key, or a seed file loaded into memory | the admin API and a seed file |
| Budgets and spend | in memory, lost on restart | in Postgres, shared by instances |
| Usage records | logs and metrics | the ledger, logs and metrics |
| Admin API and audit log | no | yes |
| Instances | one | several (one is what's tested) |

### Without a database (ephemeral mode)

With no `DATABASE_URL`, Garmr runs **ephemeral**: keys, budgets and spend live in memory. With no config file either, a provider key is all it needs. Building needs Rust 1.98 or later:

```sh
cargo build --release
read -rs ANTHROPIC_API_KEY && export ANTHROPIC_API_KEY
./target/release/garmr
```

At startup Garmr makes one dev key (org, team, member and key all named `dev`) with a $5 daily hard cap, and prints the key once to **stderr**, never to the JSON log on stdout. Container runtimes (`docker logs`, Kubernetes pod logs) keep stderr with stdout, so anyone who can read the container's logs can read that key: beyond a local trial, set `GARMR_DEV_KEY` yourself. `GARMR_DEV_KEY` pins a key instead (it must have `garmr keygen`'s shape), and `GARMR_DEV_DAILY_USD` changes the cap (`0` refuses everything, free models included; a model priced at $0 never uses up a positive cap, but is refused once other spending has reached it). To load your own orgs, keys and budgets into memory instead, set `GARMR_SEED_FILE` to a seed file and `GARMR_ALLOW_EPHEMERAL=1`. A config file without a database also needs `GARMR_ALLOW_EPHEMERAL=1`, so a deployment that lost its `DATABASE_URL` never starts in memory by accident.

What ephemeral mode can't do:

- **Spend is lost on restart**, and so is a generated dev key (pin one with `GARMR_DEV_KEY`). A seed file is loaded afresh at each start.
- **One instance only.** Each instance enforces the whole cap on its own counters, so two instances allow twice the budget.
- **No admin API.** `[admin]` is refused without a database; keys and budgets come from the dev settings or the seed file, fixed until restart.
- **No ledger.** Usage records are still logged, and metrics work when `[metrics]` is set.

In a container it takes no config file and no flags: `docker run -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr` (see [container](#container)).

At startup Garmr prints a short banner to stderr (never to the JSON log on stdout): the store mode, the listen address, the providers, where the keys came from (and where a generated dev key went), and, in ephemeral mode, that spend is lost on restart. In ephemeral mode every response also carries `x-garmr-store: ephemeral`, and with `[metrics]` set, `garmr_store_mode{mode="ephemeral"}` is 1.

### With Postgres (durable mode)

#### With Docker Compose

You need Docker and an Anthropic API key. Compose builds the image and runs it next to Postgres, with the demo org from `config/seed.example.toml` (an org, two teams, a member, budgets, a policy and a price override; no keys).

```sh
read -rs ANTHROPIC_API_KEY && export ANTHROPIC_API_KEY   # without echo
export GARMR_ADMIN_TOKEN="$(openssl rand -hex 32)"         # for the admin API
docker compose up -d --build
```

This stack is for trying Garmr locally, not for production: no TLS, a throwaway database password, and secrets in the containers' environment (visible to `docker inspect`). For a deployment, see [Container](#container) and [operations](docs/operations.md#deployment-topology). The gateway is on `127.0.0.1:8080` and the admin API on `127.0.0.1:8081`. Issue a key for the demo member through the admin API (each step in [docs/admin-api.md](docs/admin-api.md)), then [connect a client](#connect-a-client). `docker compose down` stops both; add `-v` to start the database over.

#### Without Docker for Garmr

You need Rust 1.98 or later, Docker (for Postgres) and an Anthropic API key.

```sh
cargo build --release
docker compose up -d --wait postgres   # local Postgres on 127.0.0.1:5432

# 1. Create a gateway key for a member.
./target/release/garmr keygen
```

`keygen` prints the key (hand it to its owner; it is shown only once) and a seed-file `[[keys]]` entry holding the key's SHA-256. Run it on an operator workstation, not in CI, where the key would end up in build logs. Hand the key over through a secret channel.

```sh
# 2. Describe your org, teams and members in a seed file, and paste the
#    [[keys]] entry into it, filling in its org, team, member and label.
cp config/seed.example.toml config/seed.toml
$EDITOR config/seed.toml

# 3. Make a config that points at the seed file:
#      [database]
#      seed_file = "config/seed.toml"
cp config/gateway.example.toml config/gateway.toml
$EDITOR config/gateway.toml

# 4. Run the gateway with your real Anthropic key (read it without echo,
#    so it stays out of shell history). The URL is the local compose
#    database's; its password is a throwaway for loopback only.
read -rs ANTHROPIC_API_KEY && export ANTHROPIC_API_KEY
export DATABASE_URL=postgres://garmr:garmr-dev-only@127.0.0.1:5432/garmr
./target/release/garmr
```

On its first start Garmr creates its tables, applies the seed file (only while the database has no orgs), and loads the keys. It refuses to start if any of that fails.

## Container

```sh
docker build -t garmr .

# Ephemeral: no config file, no database, a dev key printed once to stderr.
docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr

# Durable: a mounted config and Postgres.
docker run --rm -p 127.0.0.1:8080:8080 --stop-timeout 10 \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --pids-limit 64 --memory 512m \
  -v "$PWD/config/gateway.toml:/etc/garmr/gateway.toml:ro" \
  -e GARMR_CONFIG=/etc/garmr/gateway.toml \
  -e ANTHROPIC_API_KEY -e DATABASE_URL \
  garmr
```

To skip the build, use the release image, `ghcr.io/garmrhound/garmr:0.1.0`, in place of `garmr` ([from a release](#from-a-release)); it is v0.1.0, which may be behind this README.

The image sets `GARMR_LISTEN_ADDR=0.0.0.0:8080`, so it listens on every interface inside the container whatever the config's `server.listen_addr` says, and a platform's `PORT` (Cloud Run, Heroku-style hosts) changes only the port. It sets no config path: pass `GARMR_CONFIG` with the mount.

A provider's key is passed the same way as `ANTHROPIC_API_KEY` (`-e OPENAI_API_KEY`, or a mounted file and `OPENAI_API_KEY_FILE`). Inside the container, `127.0.0.1` is the container itself: point `DATABASE_URL` at a host the container can reach (with Docker Desktop and the compose Postgres, `host.docker.internal`). Don't publish Postgres beyond loopback, and use `sslmode=verify-full` for a remote one: Garmr refuses a non-local server without it. That includes `host.docker.internal` and the compose Postgres, which has no TLS, so for a local trial the mounted config needs `allow_insecure_tls = true` under `[database]` (as [`config/gateway.compose.toml`](config/gateway.compose.toml) has). A durable setup that was only `DATABASE_URL`, with no config file, needs that file too. A config file does not add the `openai` provider from `OPENAI_API_KEY` the way a file-less setup does (`ANTHROPIC_API_KEY` alone still configures Anthropic), so list it in the new file with a `[[providers]]` entry (`garmr init` writes a commented one) and check the routing table with `garmr check`. A seed file needs its own read-only mount, at the path `seed_file` names.

The hardening flags are optional, but Garmr runs fine with all of them. It only reads its config, talks to Postgres and Anthropic, and listens on an unprivileged port.

- **Small and sparse.** The image is about 14 MB: the release binary on [distroless](https://github.com/GoogleContainerTools/distroless) `cc`, which holds glibc, CA certificates and a non-root user, and no shell or package manager. Base images are pinned by digest in the `Dockerfile`.
- **Runs as `nonroot`** (uid 65532). The config is mounted read-only. `ANTHROPIC_API_KEY` and `DATABASE_URL` are passed through from your environment (`-e NAME` with no value), so they never appear in the command line. They are still visible to anyone who can run `docker inspect` or reach the Docker socket. To avoid that, mount them as files and set `ANTHROPIC_API_KEY_FILE` and `DATABASE_URL_FILE` to their paths instead, as Docker and Kubernetes secrets do.
- **`docker stop` is graceful.** On SIGTERM, Garmr stops accepting connections and gives open requests, streams included, up to 6 seconds to finish, then writes their settlements to the ledger, and is gone within 9 seconds of the signal. Streams still open after 6 seconds are cut, and their settlements are written in the flush with the rest; any settlement not written by the 9 second deadline is logged as lost with its replay fields. Give the container more than 9 seconds before SIGKILL: `--stop-timeout 10` as above. Docker Desktop was seen killing after about 3 seconds without it, which loses those records.
- **Health checks:** `GET /healthz` is liveness: `200 ok` while the process serves. `GET /readyz` is readiness: `200 ready` once the keys have loaded (before that the port isn't open yet, so a probe is refused) and `503 draining` on connections still open once shutdown has begun (new connections are refused; use a `preStop` sleep so a load balancer stops routing first). Neither needs a key. The image has no shell, so point your orchestrator's HTTP probes at them (Kubernetes `livenessProbe` and `readinessProbe`). A Postgres outage doesn't make a gateway unready: admission follows `on_store_unavailable` instead.
- **Still needs TLS in front.** Inside the container Garmr listens on `0.0.0.0`, so the `127.0.0.1:` in `-p 127.0.0.1:8080:8080` is what keeps it local. Drop it only when a TLS-terminating proxy or load balancer sits in front. Otherwise gateway keys cross the network in clear text.

## Configuration

Settings come from a TOML file. Its path is `GARMR_CONFIG`, defaulting to `config/gateway.toml` when that file exists; without a file every setting has its default. Secrets come only from the environment. The full annotated example is in [`config/gateway.example.toml`](config/gateway.example.toml), and a test keeps it valid. The [glossary](docs/glossary.md) defines the words used here (member, membership, unlisted, unpriced, hard and soft cap). A few names were renamed before 1.0 and the old spellings still work, with a warning: [deprecations](docs/deprecations.md) lists them.

`garmr init` writes a shorter, commented starter (`garmr.toml`, or `--path P`): the `anthropic` provider as a `[[providers]]` entry, OpenAI and Ollama commented out, and no secrets. It never overwrites a file. `garmr check` then validates a config the way `serve` would, without opening a network connection, and prints the store mode, the listeners, where keys come from, each provider and the routing table: every listed model, the provider it goes to, and its price source (`catalog <version>`, `config`, or `forward` for a provider taking unlisted models). It never prints a secret value or a base URL, and exits 1 with the error if anything is invalid.

```sh
garmr init                                       # writes garmr.toml
ANTHROPIC_API_KEY=... DATABASE_URL=... garmr check --config garmr.toml
ANTHROPIC_API_KEY=... GARMR_ALLOW_EPHEMERAL=1 garmr check --config garmr.toml   # no database
garmr version                                    # version, build commit, built-in catalogs, MSRV
```

`garmr` here is the binary. From a build, run `./target/release/garmr init` and so on. From the image, put the subcommand after the image name: `docker run --rm garmr version`. The image has no shell and runs as `nonroot`, so `init` there writes its file inside the container, which `--rm` then deletes. Give it a mounted folder and your own user instead, and mount the file for `check`:

```sh
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/work" garmr init --path /work/garmr.toml
docker run --rm -v "$PWD/garmr.toml:/work/garmr.toml:ro" \
  -e ANTHROPIC_API_KEY -e GARMR_ALLOW_EPHEMERAL=1 garmr check --config /work/garmr.toml
```

`garmr check` reads the same environment as `serve`: the provider keys a config names, `DATABASE_URL`, and in ephemeral mode the dev key settings or `GARMR_SEED_FILE` (a seed file is loaded and checked too). Without `--config` it checks the file `serve` would read. `garmr serve` is an explicit name for `garmr` with no arguments. The commit `garmr version` prints comes from the build's git checkout, or from `GARMR_GIT_COMMIT` at build time; it is `unknown` otherwise. Release images carry their commit; a local `docker build` needs `--build-arg GARMR_GIT_COMMIT="$(git rev-parse HEAD)"`, since the image is built without `.git`.

| Setting | Default | Meaning |
|---|---|---|
| `server.listen_addr` | `127.0.0.1:8080` | Address and port to listen on. `GARMR_LISTEN_ADDR` replaces it, and `PORT` replaces its port. |
| `server.single_port` | `false` | Serves the admin API (`/admin/v1/…`) and metrics (`/metrics`) on the gateway's listener, for platforms that route one port to a container. Each keeps its own token: a gateway key never opens them, and their tokens never open `/v1/*`. When it is on, `admin.listen_addr` and `metrics.listen_addr` are refused. See [single-port mode](docs/operations.md#single-port-mode). |
| `server.header_read_timeout_ms` | `10000` | How long a connection has to send a request's headers, and how long it may sit idle between requests, on every listener (1 s to 5 min). Keep a proxy's idle timeout for its connections to Garmr below it. See [deployment topology](docs/operations.md#deployment-topology). |
| `server.max_connections` | `512` | Open connections per listener (1 to 65,536); past it, new ones wait in the listen backlog. |
| `server.write_stall_timeout_ms` | `30000` | How long a write to a client may make no progress before its connection is closed, on every listener (1 s to 5 min): a client that stopped reading its responses loses its connection. |
| `server.body_deadline_ms` | `60000` | How long the gateway's routes give a request's whole body to arrive after its headers (1 s to 1 h); past it the answer is `408` (`request_timeout`) and nothing is sent upstream. |
| `base_url` of the `anthropic` entry in `[[providers]]` | `https://api.anthropic.com` | Where Anthropic requests go. A path prefix is kept; a query or fragment is rejected. Without the entry, `ANTHROPIC_API_KEY` alone uses this default. The deprecated `[upstream]` table sets the same thing as `upstream.base_url`. |
| `connect_timeout_secs` of the `anthropic` entry | `10` | Time allowed to connect to Anthropic (`upstream.connect_timeout_secs` in the deprecated `[upstream]` table). |
| `read_timeout_secs` of the `anthropic` entry | `600` | The longest silence allowed from Anthropic (`upstream.read_timeout_secs` in the deprecated `[upstream]` table). This is not a total limit, so a stream that keeps sending can run as long as it needs. Both timeouts must be above 0, and the connect timeout must not exceed the read timeout. |
| `budget.default_server_tool_uses` | `10` | Web searches or fetches assumed when estimating a request whose tool sets no `max_uses`, 0 to 1000. |
| `database.max_connections` | `16` | Postgres pool size, 4 to 1000. Garmr opens more connections beside it, in pools of their own: 2 for the settlement writer, 2 to ask whether a commit that got no answer went through, 4 for the admin API (with `[admin]`), 1 each for the change listener, the hold reaper and the spend resync, and with decision storage on 1 for its writer and 1 for its expiry pass. See [count Postgres connections](docs/operations.md#capacity). |
| `database.connect_timeout_secs` | `5` | How long to wait for a database connection, 1 to 300. |
| `database.refresh_interval_secs` | `30` | How often keys are reloaded even without a change notice, 1 to 300. Changes normally arrive within a second through `LISTEN/NOTIFY`; this catches any notice missed while the listener reconnects, so it is the worst case for a revocation to land while Postgres is reachable. |
| `database.reserve_timeout_ms` | `250` | How long a request's budget check may take, 10 to 10000 ms; past it, the budget store counts as unavailable and the request gets `503`. A hard-cap reservation's commit, once sent, gets at least 2 s for its answer, since giving up on it can't undo it; with no answer, Garmr asks Postgres (up to 1 s more, on another connection) whether it committed. |
| `database.spend_resync_interval_ms` | `1000` | How often each gateway rereads every gateway's spend from Postgres into memory, 100 to 60000 ms. The soft cap (`loose`) admits from that copy while it is younger than three intervals, with no Postgres round trip, and asks Postgres per request otherwise. With several gateways, each normally sees the others' spend one interval late, and up to three intervals late while resyncs fail. |
| `database.two_zone_strict` | `false` | The hard cap (`strict`) also admits from memory: each gateway claims a share of a budget's headroom in Postgres, under the counter's lock, and admits requests within that claim with no Postgres round trip, asking Postgres per request only near a cap or while its claims can't be trusted (a failed or late resync). Turn it on only once every gateway on the database runs this version or later: an older one admits near a cap without counting claims. `garmr check` and the startup banner say whether it is on, and `garmr check` warns while it is; `garmr_far_zone_*` shows it on `/metrics`. In testing for milestone 5a: see [running more than one instance](docs/operations.md#running-more-than-one-instance). |
| `database.settle_queue_entries` | `16384` | Settlements (finished requests' real cost) waiting to be written, 64 to 1000000. Requests in flight count against it too: past three quarters, new requests get `503`. |
| `database.outage_buffer_entries` | `50000` | Ledger writes buffered while Postgres is down (under `on_store_unavailable = allow`), 2 to 200000, about 1–2 KB each. When full, requests get `503` until it drains. |
| `database.migrate_on_start` | `true` | Create or update the tables at startup. Turn off if migrations run separately, with a more privileged role. |
| `database.allow_insecure_tls` | `false` | Lets Garmr start when `DATABASE_URL` reaches a server that isn't local without `sslmode=verify-full`; it logs a warning once at startup. Without it that URL is refused: the password and every query would cross the network unprotected. For a private network you control, or the bundled compose Postgres, which has no TLS. Refused without a `DATABASE_URL`. A setting of the config file only. |
| `admin.listen_addr` | `127.0.0.1:8081` | The admin API's own address. The API is off unless the file has an `[admin]` section. It may not share the gateway's port (use `server.single_port` for that); anything but loopback logs a warning. |
| `metrics.listen_addr` | `127.0.0.1:9464` | Prometheus metrics: `GET /metrics` only, from memory. The listener is off unless the file has a `[metrics]` section. It may not share a port with the gateway or the admin API (use `server.single_port` for that); anything but loopback logs a warning. See [metrics](docs/operations.md#metrics). |
| `metrics.per_member` | `false` | Adds a `member` label to the request and spend metrics: one series per member. `metrics.per_developer` is the deprecated spelling, read until Garmr 1.0. |
| `[[providers]]` | none | Providers: the `anthropic` entry above, and others (OpenAI, vLLM, Ollama and others): slug, base URL, key variable, models and prices, and whether unlisted models are forwarded to one. See [providers](docs/operations.md#providers). |
| `database.seed_file` | none | A seed file ([`config/seed.example.toml`](config/seed.example.toml)) applied at startup while the database has no orgs: orgs, teams, members, memberships, keys (by hash), budgets, policies and price overrides. Checked in full before anything is written, then applied in one transaction. |

The request, spend and token metrics carry a `provider` label (since milestone 4), Anthropic's series included (`provider="anthropic"`). That changes their series identity: a dashboard or alert that matches on the exact label set needs the new label, or `sum without (provider)`. See [metrics](docs/operations.md#metrics).

Gateway keys are no longer listed in this file. A config that still has a `[[keys]]` table is refused, with a message saying to move the entries to the seed file.

| Environment variable | Meaning |
|---|---|
| `ANTHROPIC_API_KEY` | Configures the `anthropic` provider (with its defaults, unless an `anthropic` `[[providers]]` entry, or the deprecated `[upstream]` table, sets them, which then require it). Without it, `POST /v1/messages` is refused with 404 and Garmr warns at startup. No provider is required. |
| `DATABASE_URL` | The Postgres connection URL (Postgres 15 or later): durable mode. Unset, Garmr runs [ephemeral](#without-a-database-ephemeral-mode), in memory. It is never logged. For a server that isn't local, add `?sslmode=verify-full`: without a verified certificate Garmr refuses to start, with a message that never repeats the URL. To start anyway, a config file sets `database.allow_insecure_tls`; there is no environment variable for it, since configuration from the environment alone is for ephemeral mode. See [database TLS](docs/operations.md#database-tls). |
| `GARMR_ADMIN_TOKEN` | Required when `[admin]` is set. The admin API's bearer token, at least 32 bytes (`openssl rand -hex 32`). Never logged. |
| `GARMR_METRICS_TOKEN` | Optional, when `[metrics]` is set. A bearer token for `GET /metrics`, at least 32 bytes. Without it, scrapes need no token: Garmr then refuses a listener beyond loopback unless `[metrics] allow_unauthenticated = true` says it is on a private network. Never logged. |
| `ANTHROPIC_API_KEY_FILE`, `DATABASE_URL_FILE`, `GARMR_ADMIN_TOKEN_FILE`, `GARMR_METRICS_TOKEN_FILE`, `GARMR_DEV_KEY_FILE` | Instead of the variable itself, the path of a file holding the value (trailing newline ignored). Setting both forms is an error. |
| A provider's `api_key_env`, such as `OPENAI_API_KEY` | Optional. Only for a `[[providers]]` entry that names it: that provider's key, read like the others (or from its `_FILE` form). Never shared between providers. See [provider keys](docs/operations.md#provider-keys). |
| `GARMR_ALLOW_EPHEMERAL` | Ephemeral mode only. `1` (exactly) to run a config file, or `GARMR_SEED_FILE`, without a database. Any other value is an error. |
| `GARMR_DEV_KEY` | Ephemeral mode only. Pins the dev key, which must have `garmr keygen`'s shape (`sk-garmr-` and 64 hex digits). Unset, a key is generated at startup and printed once to stderr. Never logged. |
| `GARMR_DEV_DAILY_USD` | Ephemeral mode only. The dev key's daily hard cap in dollars, exact (default `5`; `0` allowed). |
| `GARMR_SEED_FILE` | Ephemeral mode only. A seed file loaded into memory in place of the dev key; needs `GARMR_ALLOW_EPHEMERAL=1`, and is refused alongside `GARMR_DEV_KEY` or `GARMR_DEV_DAILY_USD`. With a database, use `database.seed_file`: Garmr refuses to start if this, either dev variable or `GARMR_ALLOW_EPHEMERAL` is set in durable mode. |
| `GARMR_CONFIG` | Path to the config file. `GATEWAY_CONFIG` is the deprecated name, still read with a warning until 1.0; setting both to different files is an error. |
| `GARMR_LISTEN_ADDR` | Optional. Replaces `server.listen_addr`, such as `0.0.0.0:8080`. |
| `PORT` | Optional. The listen port, as container platforms set it. It replaces only the port of the address (`GARMR_LISTEN_ADDR`, else `server.listen_addr`, else `127.0.0.1`), so it never widens the bind. |
| `RUST_LOG` | Log filter (default `info`). Usage records are always logged, whatever this says. |

Unknown config fields are errors, so typos fail at startup rather than being ignored.

## Usage records

Each authenticated request produces exactly one JSON log line with target `usage`. That includes failed requests and clients that disconnect mid-stream.

| Field | Meaning |
|---|---|
| `request_id` | The same value as the `x-garmr-request-id` response header. |
| `kind` | What kind of request finished: `model_call` for `/v1/messages` and `/v1/chat/completions`, the only kind today. |
| `org`, `team`, `member`, `key_id`, `key_label` | Who made the request: the slugs of the key's org, team and member, and the key's id (a UUID) and label. |
| `model` | The model named in the request: cut to 128 characters, and replaced by `invalid` if it contains anything but model-name characters. The client supplies it, so treat it as a label. When the request named a model alias, this is the alias's target model. |
| `alias` | The model alias the request named (an `[aliases]` name, as the operator configured it). Absent when the request named no alias. |
| `provider` | The slug of the provider that served the request. Empty if no provider was routed. |
| `status`, `upstream_status` | What the client got, and what the provider returned (these differ when, for example, the provider rejects Garmr's key). |
| `stream` | Whether the response was streamed (SSE). |
| `response_model` | The model the provider says it used, cleaned like `model` except that a name over 128 characters is `invalid` rather than cut, since a cut name could match a different, cheaper model. This is the model that will be priced. |
| `input_tokens`, `output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens` | Tokens as reported by the provider. For an OpenAI-format provider these are uncached input, output, cache writes and cache reads. |
| `cache_creation_5m_input_tokens`, `cache_creation_1h_input_tokens` | How the cache writes split between the 5-minute and 1-hour cache. |
| `web_search_requests`, `web_fetch_requests` | Server-side web searches and fetches, which are billed per use. |
| `service_tier`, `inference_geo`, `speed` | Anthropic's settings that change the price: `standard` / `priority` / `batch`, `global` / `us`, `standard` / `fast`. Any other value, or one that contradicts an earlier one in the same stream, is logged as `unknown` (never the raw text) and makes the record uncertain. An OpenAI-format provider's tier is in the ledger's `usage_detail`, not here. |
| `usage_known` | Whether the provider reported usage at all. |
| `usage_uncertain` | The counts or price may be too low: a client disconnected, a connection dropped after sending, a response was unreadable, or it lacked a required count or model. These records are logged at `warn`. |
| `outcome`, `body_end` | How the response ended: `completed` / `errored` / `truncated`, and `complete` / `upstream_failed` / `client_gone`. |
| `latency_ms` | Time from the start of the request until the record was written. |
| `upstream_request_id` | The provider's request ID for the request (`request-id` from Anthropic, `x-request-id` from an OpenAI-format provider), to quote to its support. `invalid` if the header was malformed; empty if the provider never answered. |
| `enforcement`, `estimated_cost_micros`, `held_micros` | How the request was admitted against budgets: `hard cap` (logged as `strict`) or `soft cap` (logged as `loose`), its estimated cost and what was held for it, in millionths of a dollar. Empty for a request that was refused or never admitted. A hard-cap request holds its estimate; a soft-cap one holds nothing. |

Records never contain prompts, responses or keys. Requests with a bad gateway key get no usage record. Instead, Garmr logs a `warn` line with the caller's IP, at most one per second.

## Security notes

- **Keys are generated, never chosen by hand.** `garmr keygen` uses 256 bits from the operating system's secure random generator. Garmr stores only a plain SHA-256 of each key, which is safe *because* the keys are high-entropy. A short hand-made key would be easy to brute-force from its hash, so they are not supported. The `sk-garmr-` prefix lets secret scanners (GitHub, gitleaks) spot leaked keys.
- **Config and seed files hold no usable secret.** Only key hashes go in a seed file; Postgres stores only hashes too. The Anthropic key and the database URL come only from the environment, or from files it names.
- **The database link is verified or refused.** A `DATABASE_URL` that reaches a server that isn't local (not loopback or a socket) needs `sslmode=verify-full`; otherwise an attacker on the path could strip TLS and ask for the password, so Garmr refuses to start. `database.allow_insecure_tls = true` in the config file keeps the old behaviour, with a warning, for a private network you control.
- **Authentication never waits for the database.** Each gateway keeps every usable key in memory and reloads on a change notice, on reconnect and every 30 seconds. While Postgres is down, keys it last loaded keep working, and nothing else does.
- **Garmr speaks plain HTTP.** Keep `listen_addr` on loopback, or put a TLS-terminating proxy or load balancer in front of it. Otherwise gateway keys cross the network in clear text. Upstream traffic uses TLS when a provider's `base_url` is `https`. A `[[providers]]` entry refuses plain `http` to a non-local host unless it sets `allow_cleartext = true`; the deprecated `[upstream]` table only gets a startup warning.
- **Behind a load balancer**, the IP logged for rejected keys is the balancer's. Garmr deliberately ignores `X-Forwarded-For`, because any client can forge it.
- **Each provider's key goes only to its own `base_url`, never to clients**, so point a `base_url` only at a host you trust. Upstream request headers are built from an allowlist, so the gateway key, cookies and proxy headers are dropped. Redirects are never followed. Environment proxy variables are ignored. If a provider rejects its key (`401`/`403`), callers see `502`, so they don't blame their own key.
- **Limits:** request bodies up to 32 MB (the Messages API limit). A body over the limit gets an Anthropic-style `413 request_too_large`. `/v1/chat/completions` has the same limit and answers in OpenAI's shape; a body with a field Garmr can't price or bound (such as `audio` or `web_search_options`) gets a `400` naming the field. A body that isn't one JSON object, lacks a positive `max_tokens`, repeats a field (Garmr and Anthropic might read different copies), or gives a tool `max_uses` over 1000 gets `400` without reaching Anthropic.

### Not there yet (know these before deploying)

Garmr is before 1.0. [Limitations](docs/limitations.md) lists what it doesn't do yet: among others, rate limits are per gateway instance only (not shared across replicas until milestone 7), several instances tested only as two or three gateways' budget engines in one test process (no multi-instance deployment is tested yet), spend counted after the response, and ephemeral mode only for trying it out. Codex and other clients that speak only OpenAI's Responses API get a `404` until milestone 8's second slice ([connecting clients](docs/clients.md#codex)). One gap needs a component in front of Garmr:

- **Callouts cover the `policy` slot only.** `[[extensions]]` runs allow/deny HTTP callouts (`garmr-callout/v1`) before budget admission, with FastAPI and Hono templates in [`examples/callouts/`](examples/callouts/) and `garmr callout test`. The `guardrail` (redaction), `sink` and `router` slots remain refused until milestones 10, 9 and 12.
- **The listener limits are per listener, not per client, and there is no TLS.** Garmr serves HTTP/1.1 only and has no TLS: run it behind a reverse proxy or load balancer that terminates TLS and limits connections per client ([operations](docs/operations.md#deployment-topology)). Each listener (gateway, admin API, metrics) runs Garmr's own accept loop: a header-read timeout of 10 s (which also closes a keep-alive connection idle that long), at most 512 open connections (more wait in the listen backlog, unanswered), a connection closed once a write to its client makes no progress for 30 s (a client that stopped reading its responses), and cleartext HTTP/2 refused. On the gateway's routes a request's whole body must arrive within 60 s of its headers, or it is answered `408` (`request_timeout`) and nothing is sent upstream; the admin API still gives each request 10 s, body included, and handles 8 at once. All four are `[server]` keys (`header_read_timeout_ms`, `max_connections`, `write_stall_timeout_ms`, `body_deadline_ms`), and `garmr check` and the startup banner show them. Nothing limits one client's share: 512 clients that each send a byte just often enough can hold every gateway connection for about 70 s per request, or read a byte of each response just often enough to hold it as long as the response lasts, and a 32 MB body each while they do, so an exposed gateway still needs the proxy's per-client limits.

## API surface

| Route | Auth | Notes |
|---|---|---|
| `POST /v1/messages` | gateway key | Anthropic Messages API, streaming and non-streaming. Always the `anthropic` provider. |
| `POST /v1/chat/completions` | gateway key | OpenAI Chat Completions, streaming and non-streaming, passed through to the `openai_chat` provider that lists the requested model (exact name; under the `ollama` quirk, any name Ollama resolves to a listed model, such as `Llama3.1` for `llama3.1:latest`, which is then priced and capped as that model). A model no provider lists, a Claude model included, is `404 model_not_found` (translation is milestone 8), unless one provider sets `unlisted_models = "forward"`: then it goes there (see [limitations](docs/limitations.md)). A dated snapshot of a catalog model (`gpt-6-astra-2026-11-01`) routes and is priced as that model. Garmr changes at most three things in the body: `stream_options.include_usage` is forced on for streams (under the provider's `stream_usage = "inject"`, the default), a self-hosted (config-priced) provider gets `max_tokens` capped at what was reserved, in place of `max_completion_tokens`, and a request naming an `[aliases]` entry is sent with `model` set to the target's model. Errors, authentication's included, are in OpenAI's shape. A provider's own error answer is passed through from a hosted (catalog-priced) provider such as OpenAI; from a self-hosted (config-priced) one such as vLLM or Ollama, only its status, `retry-after`, `x-ratelimit-*` and `x-request-id` come back, with a static `upstream_error` body, since its text may name internal hosts. |
| `GET /v1/models` | gateway key | The models the caller can route, in the client's shape: with `anthropic-version`, Anthropic's list of the models `/v1/messages` serves; otherwise OpenAI's list of the models `/v1/chat/completions` routes by name, each `owned_by` its provider. Listed names and `[aliases]` names (each alias owned by its first target's provider) only (a forwarding provider shows its listed models), one page, from configuration alone. See [listing models](docs/clients.md#listing-models). |
| `POST /garmr/v1/estimate/messages`, `POST /garmr/v1/estimate/chat/completions` | gateway key | What the same body sent to `/v1/messages` or `/v1/chat/completions` would be estimated at and hold, and whether it would be admitted now. Holds, sends and records nothing; advisory. See [connecting clients](docs/clients.md#what-a-request-would-cost-before-sending-it). |
| `GET /garmr/v1/budget` | gateway key | The caller's own and team budgets: what is left, in dollars and tokens, and the tightest of each. Never the org's. Bounded to a quarter of the database pool (four at most) per gateway. See [connecting clients](docs/clients.md#seeing-what-is-left). |
| `GET /healthz` | none | Liveness: `200 ok`. |
| `GET /readyz` | none | Readiness: `200 ready` once the key snapshot has loaded; `503 draining` during shutdown, on connections already open. The binary's port opens only once the snapshot has loaded; `503 starting` comes only from an embedded router not yet marked ready. |
| anything else | none | `404 not_found_error` (Anthropic's shape). Logged as "no such route" with the method and path (never the query; a segment that looks like a key, or is over 32 bytes, is `<redacted>`), at most one line a second, so you can see what clients ask for. |
| `GET /metrics` | none, or `GARMR_METRICS_TOKEN` | Only on the metrics listener (`[metrics] listen_addr`, default `127.0.0.1:9464`, off unless configured), or on the gateway's with `server.single_port`. Prometheus text format, from memory, so it works while Postgres is down. See [metrics](docs/operations.md#metrics). |
| `/admin/v1/…` | admin token or admin key | Only on the admin listener (`[admin] listen_addr`), or on the gateway's with `server.single_port`. Orgs, teams, members, memberships, keys, admin keys, budgets, policies and price overrides; current spend, the price catalog and the audit log. Described in [`docs/admin-api.openapi.yaml`](docs/admin-api.openapi.yaml); see [operations](docs/operations.md#admin-api). |

Admin API routes (`/admin/v1`, on the admin listener, or on the gateway's with `server.single_port`; each needs the bootstrap token or an admin key, see [admin API](docs/admin-api.md)):

| Method | Path |
|---|---|
| `GET`, `POST` | `/orgs` |
| `PATCH` | `/orgs/{id}` |
| `GET`, `POST` | `/orgs/{id}/teams` |
| `PATCH` | `/teams/{id}` |
| `GET`, `POST` | `/orgs/{id}/members` |
| `PATCH` | `/members/{id}` |
| `GET`, `POST` | `/teams/{id}/memberships` |
| `DELETE` | `/memberships/{id}` |
| `GET`, `POST` | `/memberships/{id}/keys` |
| `PATCH` | `/keys/{id}` |
| `POST` | `/keys/{id}/revoke` |
| `GET`, `POST` | `/orgs/{id}/budgets` |
| `POST` | `/orgs/{id}/budgets/disable` |
| `GET`, `POST` | `/orgs/{id}/policies` |
| `GET` | `/orgs/{id}/policy`, `/teams/{id}/policy` |
| `GET`, `POST` | `/orgs/{id}/price-overrides` |
| `GET` | `/orgs/{id}/spend` |
| `GET` | `/catalog` (`?provider=<slug>` for another provider's prices) |
| `GET` | `/audit` |
| `GET` | `/requests/{id}` (what each phase of one request decided; `404` unless decision storage, off by default, kept it) |
| `GET`, `POST` | `/admin-keys` |
| `POST` | `/admin-keys/{id}/revoke` |

`GET` and `POST /orgs/{id}/developers` and `PATCH /developers/{id}` are deprecated aliases of the member routes, served until Garmr 1.0: they work the same, log a warning per call, and answer with `Deprecation` and `Link` headers. See [deprecations](docs/deprecations.md).

Errors use Anthropic's error shape (`{"type":"error","error":{"type":…,"message":…,"garmr":{…}}}`), so SDKs handle them as usual; on `/v1/chat/completions` they use OpenAI's, and on `GET /v1/models` the client's (Anthropic's with `anthropic-version`, else OpenAI's) (`{"error":{"message","type","param","code"}}`: `invalid_api_key` for a bad key, `model_not_found`, a 400 naming its `param`, and `insufficient_quota` with status 403 for a budget refusal). Every error Garmr writes also carries Garmr's `garmr` object inside `error` (`reason`, a stable code; `request_id`; and for a budget refusal `resets_at`, when the budget resets) and an `x-garmr-reason` header; see [reason codes](docs/clients.md#reason-codes). A hosted provider's own error, passed through, has neither. Every response carries `x-garmr-request-id`, and the provider's own request ID header (`request-id`, or OpenAI's `x-request-id`) is passed through. An admitted response also carries `x-garmr-budget-remaining-usd` and related headers for the caller's tightest own or team budget. Every response from the two proxy routes carries `x-garmr-cost-usd` (six decimal places) and `x-garmr-cost-basis`: the settled cost for a non-streamed answer, which Garmr reads whole (up to 8 MiB) before sending, the admission estimate for a stream, and `0` for a refusal; see [what a request cost](docs/clients.md#what-a-request-cost). A budget refusal sends `x-should-retry: false`; a briefly unavailable store sends `x-should-retry: true` with `retry-after: 1`.

## Docs

- [Connecting clients](docs/clients.md): every SDK and tool above, Claude Code's managed settings, errors, reason codes and agents.
- [Operations](docs/operations.md): keys, the admin API, startup, shutdown, outages, metrics, capacity and deployment.
- [Platforms](docs/platforms.md): container platform settings that break Garmr, and what to set instead.
- [Limitations](docs/limitations.md): what Garmr doesn't do yet. Read it before deploying.
- [Gateway audit](docs/audit.md) and [benchmarks](docs/benchmarks.md): the measurements behind the claims at the top, and how to rerun them.
- [Internals](docs/README.md): architecture and sequence diagrams for every request path, usage accounting and the data model. Start with [Garmr at a glance](docs/architecture.md#garmr-at-a-glance) and [the components on the request path](docs/architecture.md#components-on-the-request-path).

## Development

The minimum supported Rust version is 1.98 (`rust-version` in `Cargo.toml`; the policy is latest stable minus two). Some tests need Postgres. Start the local one first (Docker required); `.cargo/config.toml` points `cargo test` and `cargo run` at it, unless `DATABASE_URL` is already set:

```sh
docker compose up -d --wait postgres
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check   # advisories, licences, sources
```

The database tests use `#[sqlx::test]`, which creates a fresh, throwaway database for each test. The tests never call the real API. They use `wiremock` and small scripted TCP servers as a fake Anthropic.

Two measurements run against a stub provider (`scripts/stub-upstream.py`), with no real API and no cost: the [benchmarks](docs/benchmarks.md) (`scripts/bench/run.sh`), how much latency Garmr adds under each enforcement strategy, and the [gateway audit](docs/audit.md) (`scripts/audit/run.sh`), how far spend goes past a cap under a burst and how close the recorded cost is to the true cost on cache-heavy and reasoning workloads.

To check against the real thing (this costs a few tokens, under a cent), on Google Vertex AI by default:

```sh
VERTEX_PROJECT=my-project GOOGLE_APPLICATION_CREDENTIALS=~/sa-key.json scripts/smoke-test.sh   # Gemini 2.5 Flash, /v1/chat/completions
SMOKE_PROVIDER=anthropic ANTHROPIC_API_KEY=sk-ant-... scripts/smoke-test.sh                 # Claude, /v1/messages
```

The Vertex run needs a service account with `roles/aiplatform.user`, plus `python3` and `gcloud`: the script mints an hour-long token from the key file in a throwaway gcloud profile, so your own gcloud login is untouched. Claude through Vertex comes with milestone 8; until then the Anthropic run is the only live check of `/v1/messages`. Either way, the script starts the compose stack afresh with a throwaway admin token, sets up a new org, member, key and $1 budget through the admin API, sends a normal and a streaming request, checks the ledger and the spend endpoint, checks that a bad key gets `401` and a key revoked through the admin API gets `401` a second later, stops the gateway with `SIGTERM`, and verifies that no key or token appears in the logs. The smoke org stays in the compose database (`docker compose down -v` resets it).

To check `POST /v1/chat/completions` against a local [Ollama](https://ollama.com) (free; needs `ollama pull llama3.1:latest`, or set `OLLAMA_MODEL`) or a local [vLLM](https://docs.vllm.ai) (free; `VLLM_URL`, default `http://127.0.0.1:8000`, and `VLLM_MODEL`, default the first model it serves):

```sh
scripts/live-openai-compatible.sh
PROVIDER=vllm scripts/live-openai-compatible.sh            # VLLM_API_KEY if vLLM runs with --api-key
PROVIDER=all scripts/live-openai-compatible.sh             # vLLM, then Ollama
OPENAI_API_KEY=sk-... scripts/live-openai-compatible.sh   # also OpenAI, on gpt-6-luna: a few tokens
OPENROUTER_API_KEY=... PROVIDER=openrouter scripts/live-openai-compatible.sh   # OpenRouter's free models
VERTEX_PROJECT=... GOOGLE_APPLICATION_CREDENTIALS=... PROVIDER=vertex scripts/live-openai-compatible.sh   # Vertex AI's gpt-oss-120b: well under a cent
```

It starts the compose Postgres and runs the gateway itself on ports 18080, 18081 and 19464, with the Ollama or vLLM provider at $0 and a throwaway admin token. Through the admin API it sets up a new org and a key with a daily budget of $1.00 and 10,000 tokens, then checks a capped request, a stream that asked for no usage, the configured output maximum, the budget endpoint and admin spend, the ledger rows, the metrics labels, the refusals in OpenAI's error shape, and that the server's own error body never reaches the client. Against vLLM it also checks that a request that isn't streamed succeeds and that `n: 2` is metered as reported. Without `OPENAI_API_KEY` it calls no paid API. With it, the script also sends a plain and a streamed request to OpenAI, then restarts the gateway with `unlisted_models = "forward"` and sends one forwarded request. `PROVIDER=openrouter` runs the same checks against a hosted free model on OpenRouter: it needs an OpenRouter key and is free within OpenRouter's free limits (4 model requests a run). See [the live check](docs/operations.md#live-check).

## Roadmap

Re-prioritised 2026-11-15 after persona reviews; the full table is in the PRD.

1. Anthropic passthrough with usage records *(done)*
2. Dollar and token budgets per member and team *(done: 2a budgets, 2b admin service keys)*
3. Developer visibility: remaining budget in headers and an endpoint, metrics *(done)*
4. A second provider: OpenAI-compatible upstreams (OpenAI, vLLM and Ollama) *(done)*
4b. First run and developer experience: an ephemeral mode with no database, a container contract (`$PORT`, readiness, SIGTERM), releases, `garmr init`, `garmr check`, `GET /v1/models`, stable refusal codes, and a rewritten README *(done)*
5. Modular architecture: a request kernel with admission from memory, pre-flight cost and model aliases with fallback (5a); policies: rate limits per key, member and team, budgets per key, and budgets per end user from a trusted key (5b); and callouts for your own code (5c, *done*)
6. Identity and attribution: IdP token validation, verified end users (JWT), rate limits per end user, agent principals, a durable refusal record, per-group model allowlists, cost centres and read-only admin keys (6a); single sign-on for people and roles (6b) is not planned in this project ([ADR 0008](docs/adr/0008-what-stays-open.md))
7. Production hardening: TLS and mTLS, egress proxies, separate Postgres roles, tested multi-instance (several gateways on one Postgres; leases only if near-cap contention is measured, [ADR 0007](docs/adr/0007-admission-from-memory.md)), a safe multi-instance default for `on_store_unavailable`, secret rotation without a restart, a backup, restore and upgrade guide, and a Helm chart; its listener part, Garmr's own accept loop, was pulled forward
8. Provider reach: Amazon Bedrock, Google Vertex AI, the OpenAI Responses API, Azure OpenAI and cross-format translation
9. Audit logging and OpenTelemetry export
10. Guardrails: a guardrail slot with callouts to services such as Presidio, with a worked PII-redaction example
11. Declarative control plane: `garmr apply` from files, with diffs and dry runs
12. Routing strategies: static, weighted, health-aware, cost-aware and budget-aware (a cheaper priced alias near a budget limit), fallback before the first byte, combinations of them and your own
13. Provider reconciliation and chargeback export
14. *(not planned in this project: an admin UI; see [ADR 0008](docs/adr/0008-what-stays-open.md))*
15. Deployment and scale-out: optional separate gateway and admin images, multi-region and data-residency guidance
16. Back-pricing forwarded usage recorded at $0 (`unpriced`) once its model has a price
17. MCP gateway
18. *(dropped on 2026-12-14: an extension SDK for Rust; callouts (milestone 5) are how you add your own code)*

Parked: semantic caching, prompt management, ID-JAG, A2A proxying, and the CLI beyond `init`, `check`, `version` and `callout test`.

## Contributing

Contributions are welcome under the DCO (sign off each commit with `git commit -s`); see [CONTRIBUTING.md](CONTRIBUTING.md) and the [code of conduct](CODE_OF_CONDUCT.md). Report vulnerabilities privately, as [SECURITY.md](SECURITY.md) says. Governance and maintainers: [GOVERNANCE.md](GOVERNANCE.md), [MAINTAINERS.md](MAINTAINERS.md). AI-assisted contributions: [docs/ai-assistance.md](docs/ai-assistance.md). Design decisions are in [`docs/adr/`](docs/adr/README.md), including `[[extensions]]` callouts (ADR 0005) and what stays open (ADR 0008).

What stays open, permanently, is everything needed to enforce and audit spend: dollar and token budgets at every level (org, team, member, end user), hard and soft caps, the ledger and the audit log of admin changes, pricing and overrides, routing and fallback, rate limits, caller identity needed to enforce budgets (gateway keys and IdP token validation), the admin API with full and read-only admin keys, metrics and export, and the extension contract. Some of these are not built yet. Single sign-on for people with roles, and an admin UI, are not planned in this project. Nothing on the list above will be taken out or held back.

## License

[Apache-2.0](LICENSE)
