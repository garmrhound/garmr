# Garmr

A lean LLM gateway, written in Rust, that will enforce **dollar and token budgets per developer and per team**.

Garmr sits between your developers and Anthropic. Each developer gets their own gateway key. Garmr checks the key, forwards the request with your real Anthropic key, streams the response back untouched, and writes one usage record per request saying who spent what.

> **Status: milestone 1 (Anthropic passthrough).** Garmr authenticates, proxies and meters `POST /v1/messages`, streaming included. It does not enforce budgets yet: they arrive in milestone 2, built on the usage records described below.

## Quick start

You need Rust (stable) and an Anthropic API key.

```sh
cargo build --release

# 1. Create a gateway key for a developer.
./target/release/garmr keygen
```

`keygen` prints the key (hand it to its owner; it is shown only once) and a `[[keys]]` entry holding the key's SHA-256. Run it on an operator workstation, not in CI, where the key would end up in build logs. Hand the key over through a secret channel.

```sh
# 2. Make a config and paste the [[keys]] entry into it.
cp config/gateway.example.toml config/gateway.toml
$EDITOR config/gateway.toml

# 3. Run the gateway with your real Anthropic key (read it without echo,
#    so it stays out of shell history).
read -rs ANTHROPIC_API_KEY && export ANTHROPIC_API_KEY
./target/release/garmr
```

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

`Authorization: Bearer sk-garmr-...` works as well as `x-api-key`. Send one of them; if both are present they must carry the same key.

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
  -e ANTHROPIC_API_KEY \
  garmr
```

The hardening flags are optional, but Garmr runs fine with all of them. It only reads its config and listens on an unprivileged port.

- **Small and sparse.** The image is about 14 MB: the release binary on [distroless](https://github.com/GoogleContainerTools/distroless) `cc`, which holds glibc, CA certificates and a non-root user, and no shell or package manager. Base images are pinned by digest in the `Dockerfile`.
- **Runs as `nonroot`** (uid 65532). The config is mounted read-only. `ANTHROPIC_API_KEY` is passed through from your environment (`-e ANTHROPIC_API_KEY` with no value), so it never appears in the command line. It is still visible to anyone who can run `docker inspect` or reach the Docker socket, so treat Docker access on the host as access to the key. (Support for reading the key from a secrets file is planned.)
- **`docker stop` is graceful.** On SIGTERM, Garmr stops accepting connections and gives open requests, streams included, up to 8 seconds to finish. Streams still open after that are cut, but still get a usage record. Give the container more than 8 seconds before SIGKILL: `--stop-timeout 10` as above. Docker Desktop was seen killing after about 3 seconds without it, which loses those records.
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
| `[[keys]]` | none | One entry per gateway key: `id`, `key_sha256`, `developer`, `team`, `org`. |

| Environment variable | Meaning |
|---|---|
| `ANTHROPIC_API_KEY` | Required. The Anthropic key Garmr uses upstream. |
| `GATEWAY_CONFIG` | Path to the config file. |
| `RUST_LOG` | Log filter (default `info`). Usage records are always logged, whatever this says. |

Unknown config fields are errors, so typos fail at startup rather than being ignored.

## Usage records

Each authenticated request produces exactly one JSON log line with target `usage`. That includes failed requests and clients that disconnect mid-stream.

| Field | Meaning |
|---|---|
| `request_id` | The same value as the `x-garmr-request-id` response header. |
| `org`, `team`, `developer`, `key_id` | Who made the request, from the key's config entry. |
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

Records never contain prompts, responses or keys. Requests with a bad gateway key get no usage record. Instead, Garmr logs a `warn` line with the caller's IP, at most one per second.

## Security notes

- **Keys are generated, never chosen by hand.** `garmr keygen` uses 256 bits from the operating system's secure random generator. Garmr stores only a plain SHA-256 of each key, which is safe *because* the keys are high-entropy. A short hand-made key would be easy to brute-force from its hash, so they are not supported. The `sk-garmr-` prefix lets secret scanners (GitHub, gitleaks) spot leaked keys.
- **The config file holds no usable secret.** Only key hashes go in it. The Anthropic key comes only from `ANTHROPIC_API_KEY`.
- **Garmr speaks plain HTTP.** Keep `listen_addr` on loopback, or put a TLS-terminating proxy or load balancer in front of it. Otherwise gateway keys cross the network in clear text. Upstream traffic to Anthropic uses TLS, and Garmr warns at startup if `base_url` is plain `http` to a non-local host.
- **Behind a load balancer**, the IP logged for rejected keys is the balancer's. Garmr deliberately ignores `X-Forwarded-For`, because any client can forge it.
- **Your Anthropic key goes only to `upstream.base_url`, never to clients**, so point `base_url` only at a host you trust. Upstream request headers are built from an allowlist, so the gateway key, cookies and proxy headers are dropped. Redirects are never followed. Environment proxy variables are ignored. If Anthropic rejects your key (`401`/`403`), callers see `502`, so they don't blame their own key.
- **Limits:** request bodies up to 32 MB (the Messages API limit). A body over the limit gets an Anthropic-style `413 request_too_large`.

### Not there yet (know these before deploying)

- **No budgets yet.** Until milestone 2, every valid gateway key can spend without limit on your Anthropic account.
- **No rate limiting.** Neither leaked keys nor unauthenticated floods are throttled. Only the rejection *log line* is limited, to one per second.
- **Revoking a key** means deleting its `[[keys]]` entry and restarting. There is no hot reload or expiry yet.
- **Code execution isn't billed by Garmr.** Anthropic charges the code execution tool by container time, which responses don't report per request. Budgets won't include it.
- **Usage records are log lines, not durable accounting.** They can be lost to log rotation, dropped logs or a crash. Don't bill from them yet.

## API surface

| Route | Auth | Notes |
|---|---|---|
| `POST /v1/messages` | gateway key | Anthropic Messages API, streaming and non-streaming. |
| `GET /healthz` | none | Returns `ok`. |

Errors use Anthropic's error shape (`{"type":"error","error":{"type":…,"message":…}}`), so SDKs handle them as usual. Every response carries `x-garmr-request-id`, and Anthropic's own `request-id` header is passed through.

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

The script builds Garmr, creates a throwaway key and config, sends a normal and a streaming request, checks that a bad key gets `401` and that `SIGTERM` shuts down cleanly, and verifies that no key appears in the logs.

## Roadmap

1. Anthropic passthrough with usage records *(this milestone)*
2. Dollar and token budgets per developer and team
3. Budget visibility, plus an OpenAI-compatible endpoint
4. Multiple gateway instances sharing budgets
5. Configurable actions when a budget runs out
6. More providers
7. Enterprise identity

## License

[Apache-2.0](LICENSE)
