# Garmr

A lean LLM gateway, written in Rust, that enforces **dollar and token budgets per developer and per team**.

Garmr sits between your developers and Anthropic. Each developer gets their own gateway key. Garmr checks the key, forwards the request with your real Anthropic key, streams the response back untouched, and writes one usage record per request saying who spent what.

> **Status: milestones 2a, 2b and 3 complete (budgets, admin keys, developer visibility).** Garmr authenticates, proxies and meters `POST /v1/messages`, streaming included. Keys, orgs, teams, developers, budgets and policies live in Postgres, and a revoked key normally stops working within a second (at most `refresh_interval_secs`, 30 s by default, while Postgres is reachable). Requests are checked against budgets before they are sent, strictly or loosely per org (a team can only tighten its org's settings), and each response's real cost is counted against them afterwards.

## Quick start with Docker Compose

You need Docker and an Anthropic API key. Compose builds the image and runs it next to Postgres, with the demo org from `config/seed.example.toml` (an org, two teams, a developer, budgets, a policy and a price override; no keys).

```sh
read -rs ANTHROPIC_API_KEY && export ANTHROPIC_API_KEY   # without echo
export GARMR_ADMIN_TOKEN="$(openssl rand -hex 32)"         # for the admin API
docker compose up -d --build
```

This stack is for trying Garmr locally, not for production: no TLS, a throwaway database password, and secrets in the containers' environment (visible to `docker inspect`). For a deployment, see [Container](#container) and [operations](docs/operations.md#deployment-topology). The gateway is on `127.0.0.1:8080` and the admin API on `127.0.0.1:8081`. Issue a key for the demo developer through the admin API (each step in [docs/admin-api.md](docs/admin-api.md)), then point a client at the gateway as shown below. `docker compose down` stops both; add `-v` to start the database over.

## Quick start without Docker for Garmr

You need Rust (stable), Docker (for Postgres) and an Anthropic API key.

```sh
cargo build --release
docker compose up -d --wait postgres   # local Postgres on 127.0.0.1:5432

# 1. Create a gateway key for a developer.
./target/release/garmr keygen
```

`keygen` prints the key (hand it to its owner; it is shown only once) and a seed-file `[[keys]]` entry holding the key's SHA-256. Run it on an operator workstation, not in CI, where the key would end up in build logs. Hand the key over through a secret channel.

```sh
# 2. Describe your org, teams and developers in a seed file, and paste the
#    [[keys]] entry into it, filling in its org, team, developer and label.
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

Developers then change only the base URL and the key:

```sh
curl http://127.0.0.1:8080/v1/messages \
  -H "x-api-key: sk-garmr-..." \
  -H "anthropic-version: 2023-06-01" \
  -H "content-type: application/json" \
  -d '{"model": "claude-sonnet-5-5", "max_tokens": 256,
       "messages": [{"role": "user", "content": "Hello"}]}'
```

```python
import anthropic

client = anthropic.Anthropic(
    base_url="http://127.0.0.1:8080",
    api_key="sk-garmr-...",  # the gateway key, not an Anthropic key
)
```

OpenAI SDK clients point `base_url` at Garmr's `/v1` and use the same gateway key; the model name picks the provider (an `openai_chat` entry under `[[providers]]`):

```python
from openai import OpenAI

client = OpenAI(
    base_url="http://127.0.0.1:8080/v1",
    api_key="sk-garmr-...",  # the gateway key, not an OpenAI key
)
client.chat.completions.create(
    model="gpt-6-astra",
    messages=[{"role": "user", "content": "Hello"}],
)
```

`Authorization: Bearer sk-garmr-...` works as well as `x-api-key`. Send one of them; if both are present they must carry the same key. [Connecting clients](docs/clients.md) covers Claude Code (including managed settings that keep developers from going around Garmr), the SDKs and agents.

## Container

```sh
docker build -t garmr .

# The config must listen on 0.0.0.0 inside the container:
#   [server]
#   listen_addr = "0.0.0.0:8080"
docker run --rm -p 127.0.0.1:8080:8080 --stop-timeout 10 \
  --read-only --cap-drop ALL --security-opt no-new-privileges \
  --pids-limit 64 --memory 512m \
  -v "$PWD/config/gateway.toml:/etc/garmr/gateway.toml:ro" \
  -e ANTHROPIC_API_KEY -e DATABASE_URL \
  garmr
```

Inside the container, `127.0.0.1` is the container itself: point `DATABASE_URL` at a host the container can reach (with Docker Desktop and the compose Postgres, `host.docker.internal`). Don't publish Postgres beyond loopback, and use `sslmode=verify-full` for a remote one. A seed file needs its own read-only mount, at the path `seed_file` names.

The hardening flags are optional, but Garmr runs fine with all of them. It only reads its config, talks to Postgres and Anthropic, and listens on an unprivileged port.

- **Small and sparse.** The image is about 14 MB: the release binary on [distroless](https://github.com/GoogleContainerTools/distroless) `cc`, which holds glibc, CA certificates and a non-root user, and no shell or package manager. Base images are pinned by digest in the `Dockerfile`.
- **Runs as `nonroot`** (uid 65532). The config is mounted read-only. `ANTHROPIC_API_KEY` and `DATABASE_URL` are passed through from your environment (`-e NAME` with no value), so they never appear in the command line. They are still visible to anyone who can run `docker inspect` or reach the Docker socket. To avoid that, mount them as files and set `ANTHROPIC_API_KEY_FILE` and `DATABASE_URL_FILE` to their paths instead, as Docker and Kubernetes secrets do.
- **`docker stop` is graceful.** On SIGTERM, Garmr stops accepting connections and gives open requests, streams included, up to 7 seconds to finish, then up to 2 more seconds to write their settlements to the ledger. Streams still open after 7 seconds are cut, but still get a usage record and a settlement. Give the container more than 9 seconds before SIGKILL: `--stop-timeout 10` as above. Docker Desktop was seen killing after about 3 seconds without it, which loses those records.
- **Health check:** `GET /healthz` (no key needed). The image has no shell, so point your orchestrator's HTTP probe at it.
- **Still needs TLS in front.** Inside the container Garmr listens on `0.0.0.0`, so the `127.0.0.1:` in `-p 127.0.0.1:8080:8080` is what keeps it local. Drop it only when a TLS-terminating proxy or load balancer sits in front. Otherwise gateway keys cross the network in clear text.

## Configuration

Settings come from a TOML file. Its path is `GATEWAY_CONFIG`, defaulting to `config/gateway.toml`. Secrets come only from the environment. The full annotated example is in [`config/gateway.example.toml`](config/gateway.example.toml), and a test keeps it valid.

| Setting | Default | Meaning |
|---|---|---|
| `server.listen_addr` | required | Address and port to listen on. |
| `upstream.base_url` | `https://api.anthropic.com` | Where requests go. A path prefix is kept; a query or fragment is rejected. |
| `upstream.connect_timeout_secs` | `10` | Time allowed to connect to upstream. |
| `upstream.read_timeout_secs` | `600` | The longest silence allowed from upstream. This is not a total limit, so a stream that keeps sending can run as long as it needs. Both timeouts must be above 0, and the connect timeout must not exceed the read timeout. |
| `budget.default_server_tool_uses` | `10` | Web searches or fetches assumed when estimating a request whose tool sets no `max_uses`, 0 to 1000. |
| `database.max_connections` | `16` | Postgres pool size, 4 to 1000. The change listener uses one more connection, of its own. |
| `database.connect_timeout_secs` | `5` | How long to wait for a database connection, 1 to 300. |
| `database.refresh_interval_secs` | `30` | How often keys are reloaded even without a change notice, 1 to 300. Changes normally arrive within a second through `LISTEN/NOTIFY`; this catches any notice missed while the listener reconnects, so it is the worst case for a revocation to land while Postgres is reachable. |
| `database.reserve_timeout_ms` | `250` | How long a request's budget check may take, 10 to 10000 ms; past it, the budget store counts as unavailable and the request gets `503`. |
| `database.settle_queue_entries` | `16384` | Settlements (finished requests' real cost) waiting to be written, 64 to 1000000. Requests in flight count against it too: past three quarters, new requests get `503`. |
| `database.outage_buffer_entries` | `50000` | Ledger writes buffered while Postgres is down (under `on_store_unavailable = allow`), 2 to 200000, about 1–2 KB each. When full, requests get `503` until it drains. |
| `database.migrate_on_start` | `true` | Create or update the tables at startup. Turn off if migrations run separately, with a more privileged role. |
| `admin.listen_addr` | `127.0.0.1:8081` | The admin API's own address. The API is off unless the file has an `[admin]` section. It may not share the gateway's port; anything but loopback logs a warning. |
| `metrics.listen_addr` | `127.0.0.1:9464` | Prometheus metrics: `GET /metrics` only, from memory. The listener is off unless the file has a `[metrics]` section. It may not share a port with the gateway or the admin API; anything but loopback logs a warning. See [metrics](docs/operations.md#metrics). |
| `metrics.per_developer` | `false` | Adds a `developer` label to the request and spend metrics: one series per developer. |

The request, spend and token metrics carry a `provider` label (since milestone 4), Anthropic's series included (`provider="anthropic"`). That changes their series identity: a dashboard or alert that matches on the exact label set needs the new label, or `sum without (provider)`. See [metrics](docs/operations.md#metrics).
| `database.seed_file` | none | A seed file ([`config/seed.example.toml`](config/seed.example.toml)) applied at startup while the database has no orgs: orgs, teams, developers, memberships, keys (by hash), budgets, policies and price overrides. Checked in full before anything is written, then applied in one transaction. |

Gateway keys are no longer listed in this file. A config that still has a `[[keys]]` table is refused, with a message saying to move the entries to the seed file.

| Environment variable | Meaning |
|---|---|
| `ANTHROPIC_API_KEY` | Required. The Anthropic key Garmr uses upstream. |
| `DATABASE_URL` | Required. The Postgres connection URL (Postgres 15 or later). It is never logged. For a server that isn't local, add `?sslmode=verify-full`; Garmr warns unless the server's certificate is verified (`verify-ca` or `verify-full`). |
| `GARMR_ADMIN_TOKEN` | Required when `[admin]` is set. The admin API's bearer token, at least 32 bytes (`openssl rand -hex 32`). Never logged. |
| `GARMR_METRICS_TOKEN` | Optional, when `[metrics]` is set. A bearer token for `GET /metrics`, at least 32 bytes. Without it, scrapes need no token: Garmr then refuses a listener beyond loopback unless `[metrics] allow_unauthenticated = true` says it is on a private network. Never logged. |
| `ANTHROPIC_API_KEY_FILE`, `DATABASE_URL_FILE`, `GARMR_ADMIN_TOKEN_FILE`, `GARMR_METRICS_TOKEN_FILE` | Instead of the variable itself, the path of a file holding the value (trailing newline ignored). Setting both forms is an error. |
| `GATEWAY_CONFIG` | Path to the config file. |
| `RUST_LOG` | Log filter (default `info`). Usage records are always logged, whatever this says. |

Unknown config fields are errors, so typos fail at startup rather than being ignored.

## Usage records

Each authenticated request produces exactly one JSON log line with target `usage`. That includes failed requests and clients that disconnect mid-stream.

| Field | Meaning |
|---|---|
| `request_id` | The same value as the `x-garmr-request-id` response header. |
| `org`, `team`, `developer`, `key_id`, `key_label` | Who made the request: the slugs of the key's org, team and developer, and the key's id (a UUID) and label. |
| `model` | The model named in the request: cut to 128 characters, and replaced by `invalid` if it contains anything but model-name characters. The client supplies it, so treat it as a label. |
| `status`, `upstream_status` | What the client got, and what Anthropic returned (these differ when, for example, Anthropic rejects your key). |
| `stream` | Whether the response was streamed (SSE). |
| `response_model` | The model Anthropic says it used, cleaned the same way as `model`. This is the model that will be priced. |
| `input_tokens`, `output_tokens`, `cache_creation_input_tokens`, `cache_read_input_tokens` | Tokens as reported by Anthropic. |
| `cache_creation_5m_input_tokens`, `cache_creation_1h_input_tokens` | How the cache writes split between the 5-minute and 1-hour cache. |
| `web_search_requests`, `web_fetch_requests` | Server-side web searches and fetches, which are billed per use. |
| `service_tier`, `inference_geo`, `speed` | Settings that change the price: `standard` / `priority` / `batch`, `global` / `us`, `standard` / `fast`. Any other value, or one that contradicts an earlier one in the same stream, is logged as `unknown` (never the raw text) and makes the record uncertain. |
| `usage_known` | Whether Anthropic reported usage at all. |
| `usage_uncertain` | The counts or price may be too low: a client disconnected, a connection dropped after sending, a response was unreadable, or it lacked a required count or model. These records are logged at `warn`. |
| `outcome`, `body_end` | How the response ended: `completed` / `errored` / `truncated`, and `complete` / `upstream_failed` / `client_gone`. |
| `latency_ms` | Time from the start of the request until the record was written. |
| `upstream_request_id` | Anthropic's `request-id` for the request, to quote to Anthropic support. `invalid` if the header was malformed; empty if Anthropic never answered. |
| `enforcement`, `estimated_cost_micros`, `held_micros` | How the request was admitted against budgets: `strict` or `loose`, its estimated cost and what was held for it, in millionths of a dollar. Empty for a request that was refused or never admitted. A strict request holds its estimate; a loose one holds nothing. |

Records never contain prompts, responses or keys. Requests with a bad gateway key get no usage record. Instead, Garmr logs a `warn` line with the caller's IP, at most one per second.

## Security notes

- **Keys are generated, never chosen by hand.** `garmr keygen` uses 256 bits from the operating system's secure random generator. Garmr stores only a plain SHA-256 of each key, which is safe *because* the keys are high-entropy. A short hand-made key would be easy to brute-force from its hash, so they are not supported. The `sk-garmr-` prefix lets secret scanners (GitHub, gitleaks) spot leaked keys.
- **Config and seed files hold no usable secret.** Only key hashes go in a seed file; Postgres stores only hashes too. The Anthropic key and the database URL come only from the environment, or from files it names.
- **Authentication never waits for the database.** Each gateway keeps every usable key in memory and reloads on a change notice, on reconnect and every 30 seconds. While Postgres is down, keys it last loaded keep working, and nothing else does.
- **Garmr speaks plain HTTP.** Keep `listen_addr` on loopback, or put a TLS-terminating proxy or load balancer in front of it. Otherwise gateway keys cross the network in clear text. Upstream traffic to Anthropic uses TLS, and Garmr warns at startup if `base_url` is plain `http` to a non-local host.
- **Behind a load balancer**, the IP logged for rejected keys is the balancer's. Garmr deliberately ignores `X-Forwarded-For`, because any client can forge it.
- **Your Anthropic key goes only to `upstream.base_url`, never to clients**, so point `base_url` only at a host you trust. Upstream request headers are built from an allowlist, so the gateway key, cookies and proxy headers are dropped. Redirects are never followed. Environment proxy variables are ignored. If Anthropic rejects your key (`401`/`403`), callers see `502`, so they don't blame their own key.
- **Limits:** request bodies up to 32 MB (the Messages API limit). A body over the limit gets an Anthropic-style `413 request_too_large`. A body that isn't one JSON object, lacks a positive `max_tokens`, repeats a field (Garmr and Anthropic might read different copies), or gives a tool `max_uses` over 1000 gets `400` without reaching Anthropic.

### Not there yet (know these before deploying)

- **Spend is counted after the response, off the request path.** Settlements wait in a bounded queue (`database.settle_queue_entries`, 16,384), and one writer writes up to 100 of them per transaction. While Postgres is up, the queue can't overflow: once queued settlements plus requests in flight reach three quarters of it, new requests get a retryable `503` until the writer catches up. That also caps one gateway at about 12,000 requests in flight by default. If a write fails, a strict request stays counted at its estimate (an overcount) and a loose request's spend is lost (an undercount); both are logged as errors with every field needed to apply the settlement by hand. Settlements still queued 2 seconds into shutdown are lost the same way, and logged. While Postgres is down, settlements are buffered and replayed instead (see below).
- **Whether Anthropic bills errored requests isn't documented.** Garmr counts nothing for a request Anthropic answers with an error status (flagged `upstream_error`), and the estimate for one cut short mid-stream. The reconciliation job planned for milestone 6 will check this against Anthropic's own reports.
- **A crash between a strict request's admission and its settlement leaves its hold counted at the estimate.** A cleanup job is planned.
- **The outage buffer lives in memory.** Under `on_store_unavailable = allow`, requests admitted while Postgres is down are checked against in-memory counters and their ledger writes buffered, then replayed when it is back. If Garmr stops first, those writes are lost; each is logged with its replay fields. Overshoot during an outage isn't bounded by the 5% target. The buffer is shared: one org sending many requests during an outage can fill it, and then every org under `allow` gets `503` until Postgres is back (no per-org share or rate limiting yet).
- **Admin credentials can do almost everything.** Admin keys give each person or script their own revocable key, named in the audit log, but there are no roles: anyone with an admin key or `GARMR_ADMIN_TOKEN` can issue gateway keys and change every org's budgets. Only `GARMR_ADMIN_TOKEN` can issue admin keys. Rotating `GARMR_ADMIN_TOKEN` needs a restart. No SSO and no web console yet (parked; the UI is milestone 12). It speaks plain HTTP: keep it on loopback or a private network, behind TLS.
- **Capacity is one instance's.** Measured limits, and how they fall as the round trip to Postgres grows, are in [operations](docs/operations.md#capacity). In short, at a 1 ms round trip: about 1,800 settlements a second for the whole gateway, about 320 strict admissions a second per org (each org's requests take turns on its counters), and strict admission adds about 9 ms at the median, 17 ms at p99 (loose about 2 and 5 ms). Several instances come in milestone 11.
- **No rate limiting (milestone 7).** Neither leaked keys nor unauthenticated floods are throttled. On the admin port, made-up admin keys each cost one database lookup, so a flood can fill its 8 request slots. Only the rejection *log line* is limited, to one per second.
- **A key revoked while Postgres is unreachable** keeps working on gateways that can't reach it, until the database is back. There is no maximum snapshot age yet, and `/healthz` doesn't report the snapshot's age; watch for the "cannot reload the control snapshot" warning, or `garmr_snapshot_age_seconds` when metrics are on.
- **Code execution isn't billed by Garmr.** Anthropic charges the code execution tool by container time, which responses don't report per request. Budgets won't include it.
- **Usage records are log lines, not durable accounting.** They can be lost to log rotation, dropped logs or a crash. The ledger in Postgres is durable: chargeback should come from it (or the admin API's spend), not the logs.
- **One instance is what's tested.** Several share budgets correctly (counters and reservations live in Postgres), but each one's in-memory counters see only its own spend, which matters during an outage. Leases and tested scale-out come in milestone 11; until then see [running more than one instance](docs/operations.md#running-more-than-one-instance).
- **Metrics and the budget endpoint count per instance.** Each gateway's counters and memory reads cover only its own traffic, so add instances together in Prometheus. During an outage, `GET /garmr/v1/budget` answers from one instance's memory.
- **The budget endpoint is bounded, not rate-limited.** At most a quarter of the database pool (four at most) reads at once per gateway, so it can never take the connections admission needs; more get a retryable `503`. One key can still take all of them. Per-key rate limits come in milestone 7.
- **The organisation's cap can refuse while the headers show money left.** Garmr never shows the org's budget to a developer, so a `403` naming the organisation can follow a response that showed dollars left. That is by design; see [connecting clients](docs/clients.md#seeing-what-is-left).
- **Remaining-budget headers are estimates.** They are taken at admission, and under `strict` they already exclude the request's own hold, so they err low. Settlement corrects spend later, and a response is never updated after it starts.
- **Strict reserves the most a request could cost.** Every request holds its full `max_tokens` (and the estimate of its input) until it settles, so near a cap a large request can be refused even when its real cost would fit. Loose never refuses for that, but can overshoot a cap by whatever is in flight when it runs out.
- **Prices change only with releases.** The built-in catalogs (`catalog/anthropic.toml`, `catalog/openai.toml`) are updated by hand from each provider's pricing page; until the pricing API exists, a price change needs a new release or an org price override. Self-hosted providers take their rates from config.
- **Large bodies are parsed a few at a time.** Bodies over 1 MiB are parsed (and rewritten) on blocking threads, at most 8 at once per gateway across both routes; a request that waits more than a second for its turn gets a retryable `503` (`x-should-retry: true`, `retry-after: 1`).
- **Forwarded unpriced models don't count against dollar budgets until milestone 13: a dollar-only budget doesn't cap them at all.** Give such teams a token budget. With `unlisted_models = "forward"` on a provider, a model no provider lists is sent to it; if nothing prices it (and the org's `on_unknown_model` isn't `block`), it is held against token budgets only and settles at its real tokens and $0, flagged `unpriced`. Back-pricing those entries once the model has a price is milestone 13. The default, `refuse`, sends only listed models. See [usage accounting](docs/usage-accounting.md#forwarded-unlisted-models).
- **Overrides on OpenAI-format providers are discount-only.** The admin API refuses an override with rates for an `openai_chat` provider (`422 rates_not_supported`), and one for a provider the gateway isn't configured with prices for (`422 unknown_provider`). A seed file isn't checked against the config: if it (or an older gateway) wrote a rate override for such a provider, the gateway ignores the whole override, its discount included, and logs a warning once per org and override version.

## API surface

| Route | Auth | Notes |
|---|---|---|
| `POST /v1/messages` | gateway key | Anthropic Messages API, streaming and non-streaming. Always the `anthropic` provider. |
| `POST /v1/chat/completions` | gateway key | OpenAI Chat Completions, streaming and non-streaming, passed through to the `openai_chat` provider that lists the requested model (exact name). A model no provider lists, a Claude model included, is `404 model_not_found` (translation is milestone 5), unless one provider sets `unlisted_models = "forward"`: then it goes there (see "Not there yet"). A dated snapshot of a catalog model (`gpt-6-astra-2026-11-01`) routes and is priced as that model. Garmr changes only two fields: `stream_options.include_usage` is forced on for streams, and a self-hosted (config-priced) provider gets `max_tokens` capped at what was reserved, with `max_completion_tokens` removed. Errors, authentication's included, are in OpenAI's shape. A provider's own error answer is passed through from a hosted (catalog-priced) provider such as OpenAI; from a self-hosted (config-priced) one such as vLLM or Ollama, only its status, `retry-after`, `x-ratelimit-*` and `x-request-id` come back, with a static `upstream_error` body, since its text may name internal hosts. |
| `GET /garmr/v1/budget` | gateway key | The caller's own and team budgets: what is left, in dollars and tokens, and the tightest of each. Never the org's. Bounded to a quarter of the database pool (four at most) per gateway. See [connecting clients](docs/clients.md#seeing-what-is-left). |
| `GET /healthz` | none | Returns `ok`. |
| anything else | none | `404 not_found_error` (Anthropic's shape). Logged as "no such route" with the method and path (never the query; a segment that looks like a key, or is over 32 bytes, is `<redacted>`), at most one line a second, so you can see what clients ask for. |
| `GET /metrics` | none, or `GARMR_METRICS_TOKEN` | Only on the metrics listener (`[metrics] listen_addr`, default `127.0.0.1:9464`, off unless configured). Prometheus text format, from memory, so it works while Postgres is down. See [metrics](docs/operations.md#metrics). |
| `/admin/v1/…` | admin token or admin key | Only on the admin listener (`[admin] listen_addr`). Orgs, teams, developers, memberships, keys, admin keys, budgets, policies and price overrides; current spend, the price catalog and the audit log. Described in [`docs/admin-api.openapi.yaml`](docs/admin-api.openapi.yaml); see [operations](docs/operations.md#admin-api). |

Errors use Anthropic's error shape (`{"type":"error","error":{"type":…,"message":…}}`), so SDKs handle them as usual; on `/v1/chat/completions` they use OpenAI's (`{"error":{"message","type","param","code"}}`: `invalid_api_key` for a bad key, `model_not_found`, a 400 naming its `param`, and `insufficient_quota` with status 403 for a budget refusal). Every response carries `x-garmr-request-id`, and the provider's own request ID header (`request-id`, or OpenAI's `x-request-id`) is passed through. An admitted response also carries `x-garmr-budget-remaining-usd` and related headers for the caller's tightest own or team budget. A budget refusal sends `x-should-retry: false`; a briefly unavailable store sends `x-should-retry: true` with `retry-after: 1`.

## How it works

Architecture and sequence diagrams are in [`docs/`](docs/README.md): the request flow for every success and failure path, how usage is counted, startup, shutdown and deployment.

## Development

Some tests need Postgres. Start the local one first (Docker required); `.cargo/config.toml` points `cargo test` and `cargo run` at it, unless `DATABASE_URL` is already set:

```sh
docker compose up -d --wait postgres
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo llvm-cov --ignore-filename-regex 'src/main\.rs' --fail-under-lines 80
cargo deny check   # advisories, licences, sources
```

The database tests use `#[sqlx::test]`, which creates a fresh, throwaway database for each test. The tests never call the real API. They use `wiremock` and small scripted TCP servers as a fake Anthropic. To check against the real thing (this costs a few tokens):

```sh
ANTHROPIC_API_KEY=sk-ant-... scripts/smoke-test.sh
```

The script starts the compose stack afresh with a throwaway admin token, sets up a new org, developer, key and $1 budget through the admin API, sends a normal and a streaming request, checks the ledger and the spend endpoint, checks that a bad key gets `401` and a key revoked through the admin API gets `401` a second later, stops the gateway with `SIGTERM`, and verifies that no key or token appears in the logs. The smoke org stays in the compose database (`docker compose down -v` resets it).

To check `POST /v1/chat/completions` against a local [Ollama](https://ollama.com) (free; needs `ollama pull llama3.1:latest`, or set `OLLAMA_MODEL`):

```sh
scripts/live-openai-compatible.sh
OPENAI_API_KEY=sk-... scripts/live-openai-compatible.sh   # also OpenAI, on gpt-6-luna: a few tokens
```

It starts the compose Postgres and runs the gateway itself on ports 18080, 18081 and 19464, with an Ollama provider at $0 and a throwaway admin token. Through the admin API it sets up a new org and a key with a daily budget of $1.00 and 10,000 tokens, then checks a capped request, a stream that asked for no usage, the configured output maximum, the budget endpoint and admin spend, the ledger rows, the metrics labels, the refusals in OpenAI's error shape, and that an Ollama error body never reaches the client. Without `OPENAI_API_KEY` it calls no paid API.

## Roadmap

Re-prioritised 2026-11-06 around any provider behind one budget model; the full table is in the PRD.

1. Anthropic passthrough with usage records *(done)*
2. Dollar and token budgets per developer and team *(done: 2a budgets, 2b admin service keys)*
3. Developer visibility: remaining budget in headers and an endpoint, metrics *(done)*
4. A second provider: OpenAI-compatible upstreams (OpenAI, vLLM, Ollama and others)
5. An OpenAI-compatible endpoint for clients
6. Reconciliation against each provider's own usage and cost reports
7. Rate limits per key
8. Google Vertex AI
9. Amazon Bedrock
10. Routing, fallback and a cheaper-model action
11. Separate gateway and admin deployables, and several instances sharing state
12. A web UI for the admin API

Parked: SSO and roles for admins, an admin CLI, an MCP server.

## License

[Apache-2.0](LICENSE)
