#!/usr/bin/env bash
# Manual live check of POST /v1/chat/completions against a local Ollama or
# vLLM (PROVIDER=ollama, the default, or vllm; all runs both in turn),
# OpenRouter's hosted free models (PROVIDER=openrouter), or Vertex AI's
# OpenAI-compatible endpoint (PROVIDER=vertex: gpt-oss-120b by default, a
# few real tokens, well under a cent; priced at $0 here like the others).
# Free: the models are priced at $0 in the config this script writes, and
# OpenRouter's ":free" models cost nothing within its free limits (20
# requests a minute, 50 a day without bought credits); this run sends 4.
# Needs docker, cargo, curl, jq, openssl and Ollama with the model pulled, a
# running vLLM, or an OpenRouter key.
#
#   scripts/live-openai-compatible.sh
#   OLLAMA_MODEL=qwen3-coder:latest scripts/live-openai-compatible.sh
#   PROVIDER=vllm scripts/live-openai-compatible.sh   # VLLM_URL, VLLM_MODEL, VLLM_API_KEY
#   PROVIDER=all scripts/live-openai-compatible.sh    # Ollama, then vLLM
#   OPENROUTER_API_KEY=... PROVIDER=openrouter scripts/live-openai-compatible.sh
#     # OPENROUTER_MODEL (a ":free" model), OPENROUTER_URL
#   VERTEX_PROJECT=... GOOGLE_APPLICATION_CREDENTIALS=~/.config/garmr/sa-key.json \
#     PROVIDER=vertex scripts/live-openai-compatible.sh
#     # VERTEX_MODEL (default openai/gpt-oss-120b-maas; google/gemini-2.5-flash
#     # works, but its usage is unstable, so the token totals can miss),
#     # VERTEX_CONTEXT_WINDOW, VERTEX_TOKEN; the token is minted by
#     # scripts/live-vertex.py --token-file (needs python3 and gcloud)
#   OPENAI_API_KEY=sk-... scripts/live-openai-compatible.sh   # also OpenAI: a few tokens
#   OPENAI_UNLISTED_MODEL=gpt-5.4-mini OPENAI_API_KEY=sk-... scripts/live-openai-compatible.sh
#
# Starts the compose Postgres, builds the gateway and runs it on spare ports
# (18080 gateway, 18081 admin, 19464 metrics) with a config written for this
# run, a throwaway admin token and a dummy Anthropic key (never used). Then,
# through the admin API, it creates an org (new each run), a team, a
# developer, their membership, a key and a daily budget of $1.00 and 10,000
# tokens, and checks:
#   1. max_completion_tokens: 5 stops at 5 tokens (finish_reason length),
#      with the budget and request ID headers;
#   2. a stream sent with include_usage: false still ends with a usage chunk
#      ("choices": []) and [DONE];
#   3. with no cap, output stops at the configured max_output_tokens (200);
#      on vLLM with ignore_eos: true, so the model can't stop early and
#      exactly 200 tokens show the cap arrived as max_tokens (without it vLLM
#      would generate up to its context window); on OpenRouter at most 200;
#   vLLM only: 3a. "stream": false succeeds (vLLM answers 400 to a request
#      that isn't streamed but carries stream_options, so none was added);
#      3b. n: 2, max_tokens: 3 gives 2 choices, metered at total_tokens;
#   4. GET /garmr/v1/budget and admin spend count the requests' tokens at $0;
#   5. the ledger has one settle per request: provider ollama, vllm or
#      openrouter, $0,
#      completed, the response's total_tokens, usage_detail.configured_free;
#   6. the metrics label the requests provider="<slug>", model="<model>";
#   7. refusals in OpenAI's shape: a request too big for the budget (403
#      insufficient_quota), an unknown and a Claude model (404
#      model_not_found), MAX_TOKENS (400, param max_tokens), a bad key (401);
#   8. a configured model the server doesn't have: 404 upstream_error (any
#      4xx from OpenRouter), with none of the server's own text (vLLM's lists
#      the models it serves);
# OpenRouter and Vertex AI (hosted): a 429 stops the run ("rate limited by OpenRouter's free tier"),
# with no retry; a 5xx is reported as OpenRouter or its free model being
# unavailable, not as a Garmr failure. Its usage chunk carries a choice
# (OpenRouter keeps "choices" non-empty), and it doesn't support n.
# then, with OPENAI_API_KEY set only, one plain and one streamed request to
# OpenAI (${OPENAI_MODEL:-gpt-6-luna}, the cheapest model in
# catalog/openai.toml), checking they are metered and priced above $0; then
# it restarts the gateway with unlisted_models = "forward" on openai and sends
# one request to ${OPENAI_UNLISTED_MODEL:-gpt-5.4-nano}, which the catalog
# doesn't list, checking a 200 and a settle row with the real tokens, $0 and
# the unpriced flag. Last, it revokes the key, checks no key or token reached
# the gateway's log, and stops the gateway.
#
# The org stays in the compose database (orgs are archived, never deleted);
# `docker compose down -v` resets it. Postgres keeps running.
set -euo pipefail
umask 077

for tool in docker cargo curl jq openssl; do
  command -v "$tool" >/dev/null || { echo "FAIL: $tool is needed" >&2; exit 1; }
done
PROVIDER="${PROVIDER:-ollama}"
case "$PROVIDER" in
  ollama | vllm | openrouter | vertex) ;;
  all)
    # One run per provider, each with its own org and gateway. vLLM first:
    # Ollama keeps a model in GPU memory for minutes after use, and on a Mac
    # vLLM's Metal engine then dies of out-of-memory. The OpenAI pass, if
    # any, runs once, with Ollama.
    env -u OPENAI_API_KEY PROVIDER=vllm "$0"
    echo
    exec env PROVIDER=ollama "$0"
    ;;
  *) echo "FAIL: PROVIDER must be ollama, vllm, openrouter, vertex or all" >&2; exit 1 ;;
esac
# A hosted provider counts tokens its own way: the checks accept at most the cap.
HOSTED=""
[[ "$PROVIDER" == openrouter || "$PROVIDER" == vertex ]] && HOSTED=1
MISSING_MODEL="garmr-live-not-installed:latest"
[[ "$PROVIDER" == openrouter ]] && MISSING_MODEL="openai/garmr-does-not-exist"
[[ "$PROVIDER" == vertex ]] && MISSING_MODEL="google/garmr-does-not-exist"
OPENAI_MODEL="${OPENAI_MODEL:-gpt-6-luna}"
OPENAI_UNLISTED_MODEL="${OPENAI_UNLISTED_MODEL:-gpt-5.4-nano}"
OLLAMA="${OLLAMA_URL:-http://127.0.0.1:11434}"
VLLM="${VLLM_URL:-http://127.0.0.1:8000}"
OPENROUTER="${OPENROUTER_URL:-https://openrouter.ai/api/v1}"
# Free models can be slow: generous timeouts there, the local ones' default
# elsewhere.
CHAT_MAX_TIME=120
DATABASE_URL="${DATABASE_URL:-postgres://garmr:garmr-dev-only@127.0.0.1:5432/garmr}"
GATEWAY_PORT=18080
ADMIN_PORT=18081
METRICS_PORT=19464
GATEWAY="http://127.0.0.1:$GATEWAY_PORT"
ADMIN="http://127.0.0.1:$ADMIN_PORT/admin/v1"
METRICS="http://127.0.0.1:$METRICS_PORT/metrics"
# The configured maximum for the model: an uncapped request stops here.
MAX_OUTPUT=200
TOKEN_LIMIT=10000
RUN="live-$(date +%s)"
# Model names go into TOML and JSON as they are: allow the label characters only.
MODEL_NAME_RE='^[A-Za-z0-9._:@/-]{1,128}$'
[[ "$OPENAI_MODEL" =~ $MODEL_NAME_RE ]] || { echo "FAIL: OPENAI_MODEL is not a plain model name" >&2; exit 1; }
[[ "$OPENAI_UNLISTED_MODEL" =~ $MODEL_NAME_RE ]] \
  || { echo "FAIL: OPENAI_UNLISTED_MODEL is not a plain model name" >&2; exit 1; }
LOCAL_URL_RE='^http://(127\.0\.0\.1|localhost):[0-9]+$'
if [[ "$PROVIDER" == ollama ]]; then
  MODEL="${OLLAMA_MODEL:-llama3.1:latest}"
  [[ "$MODEL" =~ $MODEL_NAME_RE ]] || { echo "FAIL: OLLAMA_MODEL is not a plain model name" >&2; exit 1; }
  [[ "$OLLAMA" =~ $LOCAL_URL_RE ]] \
    || { echo "FAIL: OLLAMA_URL must be http://127.0.0.1:<port>" >&2; exit 1; }
elif [[ "$PROVIDER" == openrouter ]]; then
  [[ -n "${OPENROUTER_API_KEY:-}" ]] || {
    echo "FAIL: PROVIDER=openrouter needs OPENROUTER_API_KEY (a free key from https://openrouter.ai/settings/keys)" >&2
    exit 1
  }
  MODEL="${OPENROUTER_MODEL:-nvidia/nemotron-3.5-lightning:free}"
  [[ "$MODEL" =~ $MODEL_NAME_RE ]] || { echo "FAIL: OPENROUTER_MODEL is not a plain model name" >&2; exit 1; }
  [[ "$MODEL" == *:free ]] || { echo "FAIL: OPENROUTER_MODEL must be a free model (ending :free)" >&2; exit 1; }
  [[ "$OPENROUTER" =~ ^https://[A-Za-z0-9.-]+(/[A-Za-z0-9._-]+)*$ ]] \
    || { echo "FAIL: OPENROUTER_URL must be https://<host>[/<path>], with no trailing slash" >&2; exit 1; }
  CHAT_MAX_TIME=300
elif [[ "$PROVIDER" == vertex ]]; then
  : "${VERTEX_PROJECT:?PROVIDER=vertex needs VERTEX_PROJECT, the Google Cloud project ID}"
  [[ "$VERTEX_PROJECT" =~ ^[a-z][a-z0-9-]{4,28}[a-z0-9]$ ]] \
    || { echo "FAIL: VERTEX_PROJECT is not a Google Cloud project ID" >&2; exit 1; }
  [[ -n "${VERTEX_TOKEN:-}${GOOGLE_APPLICATION_CREDENTIALS:-}" ]] || {
    echo "FAIL: PROVIDER=vertex needs GOOGLE_APPLICATION_CREDENTIALS (a service-account key file) or VERTEX_TOKEN" >&2
    exit 1
  }
  command -v python3 >/dev/null || { echo "FAIL: python3 is needed" >&2; exit 1; }
  MODEL="${VERTEX_MODEL:-openai/gpt-oss-120b-maas}"
  [[ "$MODEL" =~ $MODEL_NAME_RE ]] || { echo "FAIL: VERTEX_MODEL is not a plain model name" >&2; exit 1; }
  CHAT_MAX_TIME=300
else
  # Known after the preflight: VLLM_MODEL, else the first model vLLM serves.
  MODEL=""
  [[ "$VLLM" =~ $LOCAL_URL_RE ]] \
    || { echo "FAIL: VLLM_URL must be http://127.0.0.1:<port>" >&2; exit 1; }
fi

cd "$(dirname "$0")/.."
work="$(mktemp -d)"
gateway_pid=""
cleanup() {
  if [[ -n "$gateway_pid" ]] && kill -0 "$gateway_pid" 2>/dev/null; then
    kill -TERM "$gateway_pid" 2>/dev/null || true
    wait "$gateway_pid" 2>/dev/null || true
  fi
  rm -r -- "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  # The gateway's warnings and errors say why (they never contain keys).
  if [[ -f "$work/gateway.log" ]]; then
    echo "-- gateway warnings and errors:" >&2
    grep -E '"level":"(WARN|ERROR)"' "$work/gateway.log" >&2 || true
  fi
  exit 1
}

if [[ -n "${OPENAI_API_KEY:-}" ]]; then
  echo "== OPENAI_API_KEY is set: the OpenAI pass WILL run ($OPENAI_MODEL, a few tokens)"
else
  if [[ "$PROVIDER" == vertex ]]; then
    echo "== OPENAI_API_KEY is not set: Vertex AI only (a few real tokens, well under a cent)"
  else
    echo "== OPENAI_API_KEY is not set: $PROVIDER only, no paid API is called"
  fi
fi

# Never send requests to some other process that owns the ports. curl exits
# 7 when nothing listens; anything else means the port is taken.
for port in "$GATEWAY_PORT" "$ADMIN_PORT" "$METRICS_PORT"; do
  status=0
  curl -s --noproxy '*' -o /dev/null --max-time 2 "http://127.0.0.1:$port/" || status=$?
  [[ "$status" == 7 ]] || fail "something is already listening on port $port"
done

preflight_ollama() {
  echo "== checking Ollama at $OLLAMA"
  version="$(curl -sf --noproxy '*' --max-time 5 "$OLLAMA/api/version" | jq -r .version)" \
    || fail "Ollama does not answer at $OLLAMA (start it with \`ollama serve\`)"
  curl -sf --noproxy '*' --max-time 5 "$OLLAMA/api/tags" \
    | jq -e --arg m "$MODEL" 'any(.models[]; .name == $m)' >/dev/null \
    || fail "Ollama $version has no $MODEL (run \`ollama pull $MODEL\`)"
  SLUG=ollama BASE_URL="$OLLAMA/v1" CONTEXT_WINDOW=131072 PROVIDER_LINES='quirks = ["ollama"]'
  echo "ok: Ollama $version has $MODEL"
}

preflight_vllm() {
  local models vllm_auth=()
  echo "== checking vLLM at $VLLM"
  PROVIDER_LINES=""
  if [[ -n "${VLLM_API_KEY:-}" ]]; then
    # Kept out of argv, as the other secrets.
    printf 'authorization: Bearer %s\n' "$VLLM_API_KEY" >"$work/vllm-header"
    vllm_auth=(-H @"$work/vllm-header")
    PROVIDER_LINES='api_key_env = "VLLM_API_KEY"'
  fi
  version="$(curl -sf --noproxy '*' --max-time 5 ${vllm_auth[@]+"${vllm_auth[@]}"} "$VLLM/version" \
    | jq -r .version)" || fail "vLLM does not answer at $VLLM/version"
  models="$(curl -sf --noproxy '*' --max-time 5 ${vllm_auth[@]+"${vllm_auth[@]}"} "$VLLM/v1/models")" \
    || fail "vLLM $version does not list its models (is VLLM_API_KEY right?)"
  MODEL="${VLLM_MODEL:-$(jq -r '.data[0].id // empty' <<<"$models")}"
  [[ "$MODEL" =~ $MODEL_NAME_RE ]] || fail "vLLM serves no model with a plain name (set VLLM_MODEL)"
  CONTEXT_WINDOW="$(jq -r --arg m "$MODEL" '[.data[] | select(.id == $m) | .max_model_len] | first // empty' \
    <<<"$models")"
  [[ "$CONTEXT_WINDOW" =~ ^[0-9]+$ ]] || fail "vLLM $version does not serve $MODEL"
  SLUG=vllm BASE_URL="$VLLM/v1"
  echo "ok: vLLM $version serves $MODEL, max_model_len $CONTEXT_WINDOW"
  # Sharing one GPU: a model Ollama still holds can starve vLLM.
  resident="$(curl -sf --noproxy '*' --max-time 2 "$OLLAMA/api/ps" 2>/dev/null \
    | jq -r '[.models[].name] | join(", ")' 2>/dev/null)" || resident=""
  if [[ -n "$resident" ]]; then
    echo "warning: Ollama holds $resident in memory; if vLLM fails with 500s, run \`ollama stop <model>\`"
  fi
}

preflight_openrouter() {
  local key endpoints remaining
  echo "== checking OpenRouter at $OPENROUTER (no model is called yet)"
  # Kept out of argv, as the other secrets.
  printf 'authorization: Bearer %s\n' "$OPENROUTER_API_KEY" >"$work/openrouter-header"
  # GET /key reads the key's limits; it uses none of the free requests.
  key="$(curl -sf --max-time 20 -H @"$work/openrouter-header" "$OPENROUTER/key")" \
    || fail "OpenRouter refused the key at $OPENROUTER/key (is OPENROUTER_API_KEY right?)"
  remaining="$(jq -r '.data.free_model_daily_requests.remaining // empty' <<<"$key")"
  if [[ "$remaining" =~ ^[0-9]+$ ]]; then
    [[ "$remaining" -ge 4 ]] \
      || fail "rate limited by OpenRouter's free tier: $remaining free requests left today; retry later"
    echo "ok: the key works, $remaining free-model requests left today"
  else
    echo "ok: the key works (OpenRouter did not say how many free requests are left today)"
  fi
  # The model's endpoints: public, no key. All must be free, and the
  # smallest context window is the one configured.
  endpoints="$(curl -sf --max-time 20 "$OPENROUTER/models/$MODEL/endpoints")" \
    || fail "OpenRouter does not list $MODEL (pick a current one: https://openrouter.ai/models?max_price=0)"
  jq -e '(.data.endpoints | length) > 0
         and all(.data.endpoints[]; .pricing.prompt == "0" and .pricing.completion == "0")' \
    <<<"$endpoints" >/dev/null || fail "OpenRouter serves $MODEL on no endpoint, or not for free"
  CONTEXT_WINDOW="$(jq -r '[.data.endpoints[].context_length] | min // empty' <<<"$endpoints")"
  [[ "$CONTEXT_WINDOW" =~ ^[0-9]+$ ]] || fail "OpenRouter gives no context length for $MODEL"
  # OpenRouter may report the model without its ":free" variant; both are
  # listed at $0, so either is priced (here only) and labelled.
  SLUG=openrouter BASE_URL="$OPENROUTER"
  PROVIDER_LINES='api_key_env = "OPENROUTER_API_KEY"
connect_timeout_secs = 20
read_timeout_secs = 300'
  EXTRA_MODEL="${MODEL%:free}"
  echo "ok: $MODEL is free on $(jq '.data.endpoints | length' <<<"$endpoints") endpoint(s), context $CONTEXT_WINDOW"
}

preflight_vertex() {
  echo "== minting a Vertex AI token (no model is called yet)"
  python3 -I scripts/live-vertex.py --token-file "$work/vertex-token" || fail "no Vertex AI token"
  VERTEX_ACCESS_TOKEN="$(cat "$work/vertex-token")"
  export VERTEX_ACCESS_TOKEN
  # Only sizes estimates for external input, which these requests don't have.
  CONTEXT_WINDOW="${VERTEX_CONTEXT_WINDOW:-131072}"
  [[ "$CONTEXT_WINDOW" =~ ^[0-9]+$ ]] || fail "VERTEX_CONTEXT_WINDOW is not a number"
  SLUG=vertex-global
  BASE_URL="https://aiplatform.googleapis.com/v1/projects/$VERTEX_PROJECT/locations/global/endpoints/openapi"
  PROVIDER_LINES='api_key_env = "VERTEX_ACCESS_TOKEN"
connect_timeout_secs = 20
read_timeout_secs = 300'
  echo "ok: a token for project $VERTEX_PROJECT, model $MODEL"
}

EXTRA_MODEL=""
"preflight_$PROVIDER"

echo "== starting Postgres and building the gateway"
docker compose up -d --wait postgres >/dev/null 2>&1 || fail "docker compose up postgres failed"
cargo build --quiet || fail "cargo build failed"

# A token for this run only, kept out of argv: the gateway reads it from a
# file and curl reads headers from files.
openssl rand -hex 32 | tr -d '\n' >"$work/admin-token"
printf 'authorization: Bearer %s\n' "$(cat "$work/admin-token")" >"$work/admin-header"

cat >"$work/gateway.toml" <<EOF
[server]
listen_addr = "127.0.0.1:$GATEWAY_PORT"

[admin]
listen_addr = "127.0.0.1:$ADMIN_PORT"

[metrics]
listen_addr = "127.0.0.1:$METRICS_PORT"

[database]

[[providers]]
slug = "$SLUG"
format = "openai_chat"
base_url = "$BASE_URL"
$PROVIDER_LINES

[providers.models."$MODEL"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = $CONTEXT_WINDOW
max_output_tokens = $MAX_OUTPUT

# Listed here, but the server doesn't have it: its error status must reach
# the client with Garmr's fixed body.
[providers.models."$MISSING_MODEL"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = 8192
max_output_tokens = $MAX_OUTPUT
EOF
if [[ -n "$EXTRA_MODEL" ]]; then
  cat >>"$work/gateway.toml" <<EOF

[providers.models."$EXTRA_MODEL"]
input_usd_per_mtok = "0"
output_usd_per_mtok = "0"
context_window = $CONTEXT_WINDOW
max_output_tokens = $MAX_OUTPUT
EOF
fi
if [[ -n "${OPENAI_API_KEY:-}" ]]; then
  cat >>"$work/gateway.toml" <<'EOF'

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "https://api.openai.com/v1"
api_key_env = "OPENAI_API_KEY"
catalog = "openai"
EOF
fi

startup_failed() { # $1 = what happened: the log's last lines say why (no keys in it)
  if [[ -s "$work/gateway.log" ]]; then
    echo "-- the gateway log's last lines:" >&2
    tail -n 15 "$work/gateway.log" | cut -c1-400 >&2
  else
    # Nothing logged at all: the binary hadn't started running. On macOS,
    # Gatekeeper (syspolicyd) checks each new binary before its first launch,
    # which can take a minute while many are being built.
    echo "-- the gateway logged nothing: it never started running (on macOS, Gatekeeper may still be checking the new binary; retry)" >&2
  fi
  fail "$1"
}

listening() { # how many times the gateway has said it is listening
  local n
  n="$(grep -c '"gateway listening"' "$work/gateway.log" 2>/dev/null)" || true
  printf '%s' "${n:-0}"
}

start_gateway() { # on $work/gateway.toml, appending to $work/gateway.log
  local before
  before="$(listening)"
  # The Anthropic key is required by the config but never used: no request
  # here goes to /v1/messages.
  # The gateway gets only its own secrets: not the key file or a raw token.
  env -u VERTEX_TOKEN -u GOOGLE_APPLICATION_CREDENTIALS \
    GARMR_CONFIG="$work/gateway.toml" ANTHROPIC_API_KEY=sk-ant-unused-live-check \
    GARMR_ADMIN_TOKEN_FILE="$work/admin-token" DATABASE_URL="$DATABASE_URL" \
    ./target/debug/garmr >>"$work/gateway.log" 2>&1 &
  gateway_pid=$!
  # Up to 60 s: it listens within a second, but on macOS a busy Gatekeeper
  # (syspolicyd) can hold a launch back for tens of seconds.
  for _ in $(seq 600); do
    [[ "$(listening)" -gt "$before" ]] && return 0
    kill -0 "$gateway_pid" 2>/dev/null || startup_failed "the gateway exited at startup"
    sleep 0.1
  done
  startup_failed "the gateway did not start within 60 s"
}

stop_gateway() { # SIGTERM; the gateway must exit 0
  local status=0
  kill -TERM "$gateway_pid"
  wait "$gateway_pid" || status=$?
  gateway_pid=""
  [[ "$status" == 0 ]] || fail "the gateway exited $status on SIGTERM"
}

echo "== starting the gateway"
start_gateway

admin() { # $1 = method, $2 = path, $3 = JSON body (optional); prints the body
  local out code body=()
  [[ -n "${3:-}" ]] && body=(-d "$3")
  # The odd expansion: an empty array under `set -u` on macOS's bash 3.2.
  out="$(curl -sS --noproxy '*' -X "$1" "$ADMIN$2" -H @"$work/admin-header" \
    -H 'content-type: application/json' ${body[@]+"${body[@]}"} -w '\n%{http_code}')"
  code="$(tail -n1 <<<"$out")"
  [[ "$code" == 2* ]] || fail "admin $1 $2 returned $code: $(sed '$d' <<<"$out")"
  sed '$d' <<<"$out"
}

uuid() { # $1 = what it is, $2 = the value: a UUID, or the run stops
  [[ "$2" =~ ^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$ ]] \
    || fail "the admin API returned no $1 ID"
  printf '%s' "$2"
}

echo "== setting up org $RUN through the admin API"
# JSON bodies go in variables first: bash 3.2 brace-expands a "{a,b}"
# nested inside "$( ... )", splitting it in two.
request="{\"slug\":\"$RUN\",\"name\":\"Live\"}"
org="$(uuid org "$(admin POST /orgs "$request" | jq -r .id)")"
team="$(uuid team "$(admin POST "/orgs/$org/teams" '{"slug":"live","name":"Live"}' | jq -r .id)")"
dev="$(uuid developer "$(admin POST "/orgs/$org/developers" '{"slug":"live","display_name":"Live"}' | jq -r .id)")"
membership="$(uuid membership "$(admin POST "/teams/$team/memberships" "{\"developer_id\":\"$dev\"}" | jq -r .id)")"
admin POST "/memberships/$membership/keys" '{"label":"live-check"}' >"$work/key.json"
key_id="$(uuid key "$(jq -r .key.id "$work/key.json")")"
printf 'authorization: Bearer %s\n' "$(jq -r .secret "$work/key.json")" >"$work/key-header"
admin POST "/orgs/$org/budgets" \
  "{\"scope\":\"developer\",\"membership_id\":\"$membership\",\"period\":\"daily\",\"limit_usd\":\"1.00\",\"limit_tokens\":$TOKEN_LIMIT}" \
  >/dev/null
echo "ok: key $key_id, daily budget \$1.00 and $TOKEN_LIMIT tokens"

# A new key reaches the gateway by change notice. Probe with a body that is
# not JSON: 401 while the key is unknown, 400 once it is live. Never sent on.
probe() {
  curl -s --noproxy '*' -o /dev/null -w '%{http_code}' "$GATEWAY/v1/chat/completions" \
    -H @"$work/key-header" -H 'content-type: application/json' -d 'x'
}
for _ in $(seq 30); do [[ "$(probe)" == 400 ]] && break; sleep 0.1; done
[[ "$(probe)" == 400 ]] || fail "the new key was not live within 3 s"

# The budget was created after the key, so it can reach the gateway's
# snapshot a moment later. Wait until it applies, or the first request
# runs with no budget (and no x-garmr-budget-* headers).
budget_live() {
  curl -s --noproxy '*' "$GATEWAY/garmr/v1/budget" -H @"$work/key-header" \
    | jq -e --argjson t "$TOKEN_LIMIT" '[.. | objects | select(.limit_tokens? == $t)] | length > 0' >/dev/null 2>&1
}
for _ in $(seq 30); do budget_live && break; sleep 0.1; done
budget_live || fail "the new budget was not live within 3 s"

chat() { # $1 = name (files land in $work/<name>.{body,headers}), $2 = JSON body,
         # $3 = key header file (optional); prints the status
  curl -sS --noproxy '*' --max-time "$CHAT_MAX_TIME" -o "$work/$1.body" -D "$work/$1.headers" \
    -w '%{http_code}' "$GATEWAY/v1/chat/completions" -H @"${3:-$work/key-header}" \
    -H 'content-type: application/json' -d "$2"
}

header() { # $1 = name, $2 = header: prints its value, or nothing
  grep -i "^$2:" "$work/$1.headers" | head -n1 | cut -d: -f2- | tr -d '\r' | sed 's/^ *//'
}

hosted_trouble() { # $1 = name, $2 = status: stops the run if the hosted provider is why
  [[ -n "$HOSTED" ]] || return 0
  if [[ "$PROVIDER" == vertex ]]; then
    case "$2" in
      429) echo "rate limited or out of quota on Vertex AI; retry later ($1)" >&2; exit 1 ;;
      5??) fail "$1: Vertex AI or $MODEL is unavailable right now (HTTP $2): an upstream availability issue, not a Garmr failure; retry later" ;;
    esac
    return 0
  fi
  case "$2" in
    429) echo "rate limited by OpenRouter's free tier; retry later ($1)" >&2; exit 1 ;;
    402) fail "$1: OpenRouter refused for credit (402): a negative balance blocks free models too" ;;
    5??) fail "$1: OpenRouter or $MODEL is unavailable right now (HTTP $2): an upstream availability issue, not a Garmr failure; retry later" ;;
  esac
}

expect_status() { # $1 = name, $2 = status seen, $3 = status expected
  [[ "$2" == "$3" ]] && return 0
  hosted_trouble "$1" "$2"
  fail "$1 returned $2, expected $3: $(head -c 400 "$work/$1.body")"
}

messages() { # $1 = prompt: a messages array
  jq -cn --arg p "$1" '[{"role":"user","content":$p}]'
}

echo "== 1. max_completion_tokens: 5"
request="{\"model\":\"$MODEL\",\"max_completion_tokens\":5,\"messages\":$(messages 'Count from 1 to 50.')}"
code="$(chat capped "$request")"
expect_status capped "$code" 200
if [[ -n "$HOSTED" ]]; then
  # A hosted model's count is its provider's: at most the cap.
  capped_check='.usage.completion_tokens > 0 and .usage.completion_tokens <= 5'
else
  capped_check='.usage.completion_tokens == 5 and .choices[0].finish_reason == "length"'
fi
jq -e "$capped_check" "$work/capped.body" >/dev/null \
  || fail "capped request: $(jq -c '{usage, finish: .choices[0].finish_reason}' "$work/capped.body")"
[[ -n "$(header capped x-garmr-budget-remaining-tokens)" ]] || fail "no x-garmr-budget-remaining-tokens header"
id_capped="$(header capped x-garmr-request-id)"
[[ "$id_capped" =~ ^req_garmr_[0-9a-f]{32}$ ]] || fail "no x-garmr-request-id header"
# Every request that reaches the server, as request ID:total_tokens.
metered=("$id_capped:$(jq .usage.total_tokens "$work/capped.body")")
echo "ok: $(jq .usage.completion_tokens "$work/capped.body") tokens, finish_reason $(jq -c .choices[0].finish_reason "$work/capped.body"), $(header capped x-garmr-budget-remaining-tokens) tokens left"

echo "== 2. a stream with include_usage: false"
request="{\"model\":\"$MODEL\",\"max_completion_tokens\":20,\"stream\":true,\"stream_options\":{\"include_usage\":false},\"messages\":$(messages 'Say hi.')}"
code="$(chat stream "$request")"
expect_status stream "$code" 200
id_stream="$(header stream x-garmr-request-id)"
[[ "$id_stream" =~ ^req_garmr_[0-9a-f]{32}$ ]] || fail "no x-garmr-request-id header on the stream"
grep '^data: ' "$work/stream.body" | sed 's/^data: //' | tr -d '\r' >"$work/stream.data"
[[ "$(tail -n1 "$work/stream.data")" == "[DONE]" ]] || fail "the stream did not end with [DONE]"
# OpenRouter keeps a choice in its usage chunk; OpenAI's shape has none.
usage_chunk='.choices == [] and .usage != null'
[[ -n "$HOSTED" ]] && usage_chunk='.usage != null'
# Vertex AI puts a usage object on every chunk, holding only
# extra_properties.google.traffic_type until the last one has the counts
# (Garmr flags the stream usage_uncertain: a milestone 8 quirk).
[[ "$PROVIDER" == vertex ]] && usage_chunk='.usage.total_tokens != null'
sed '$d' "$work/stream.data" | jq -s -e "[.[] | select($usage_chunk)] | length == 1" \
  >/dev/null || fail "the stream has no single usage chunk ($usage_chunk): $(sed '$d' "$work/stream.data" \
    | jq -c 'select(.usage != null) | {choices: (.choices | length), usage}' 2>&1 | head -n 5)"
tokens_stream="$(sed '$d' "$work/stream.data" | jq -s '[.[] | select(.usage.total_tokens != null)][0].usage.total_tokens')"
metered+=("$id_stream:$tokens_stream")
echo "ok: usage chunk ($tokens_stream tokens) then [DONE], $(wc -l <"$work/stream.data" | tr -d ' ') data lines"

echo "== 3. no cap: the configured maximum"
# vLLM: ignore_eos (a vLLM sampling field, passed through) stops the model
# ending early, so only max_tokens stops it: exactly $MAX_OUTPUT tokens means
# Garmr sent max_tokens = $MAX_OUTPUT. Ollama's models run on by themselves.
no_eos=""
[[ "$PROVIDER" == vllm ]] && no_eos='"ignore_eos":true,'
request="{\"model\":\"$MODEL\",$no_eos\"messages\":$(messages 'Write the numbers from 1 to 1000, separated by commas, and nothing else.')}"
code="$(chat uncapped "$request")"
expect_status uncapped "$code" 200
uncapped_check='.usage.completion_tokens == $max'
# A hosted model's count is its provider's: at most the cap. Unasked, a
# reasoning model writing 1,000 numbers runs far past it.
[[ -n "$HOSTED" ]] && uncapped_check='.usage.completion_tokens > 0 and .usage.completion_tokens <= $max'
jq -e --argjson max "$MAX_OUTPUT" "$uncapped_check" "$work/uncapped.body" >/dev/null \
  || fail "uncapped request: $(jq -c .usage "$work/uncapped.body"), expected $MAX_OUTPUT completion tokens${EXTRA_MODEL:+ at most}"
if [[ "$PROVIDER" == vllm ]]; then
  jq -e '.choices[0].finish_reason == "length"' "$work/uncapped.body" >/dev/null \
    || fail "uncapped request: finish_reason $(jq -c .choices[0].finish_reason "$work/uncapped.body")"
fi
metered+=("$(header uncapped x-garmr-request-id):$(jq .usage.total_tokens "$work/uncapped.body")")
echo "ok: stopped at $(jq .usage.completion_tokens "$work/uncapped.body") completion tokens (cap $MAX_OUTPUT)${no_eos:+ (ignore_eos: the cap arrived as max_tokens = $MAX_OUTPUT)}"

if [[ "$PROVIDER" == vllm ]]; then
  echo "== 3a. not streamed (vLLM refuses stream_options there)"
  request="{\"model\":\"$MODEL\",\"stream\":false,\"max_tokens\":5,\"messages\":$(messages 'Say hi.')}"
  code="$(chat unstreamed "$request")"
  expect_status unstreamed "$code" 200
  jq -e '.usage.total_tokens > 0 and .object == "chat.completion"' "$work/unstreamed.body" >/dev/null \
    || fail "not streamed: $(head -c 400 "$work/unstreamed.body")"
  metered+=("$(header unstreamed x-garmr-request-id):$(jq .usage.total_tokens "$work/unstreamed.body")")
  echo "ok: 200, $(jq .usage.total_tokens "$work/unstreamed.body") tokens: no stream_options was added"

  echo "== 3b. n: 2"
  request="{\"model\":\"$MODEL\",\"n\":2,\"max_tokens\":3,\"messages\":$(messages 'Count from 1 to 50.')}"
  code="$(chat two "$request")"
  expect_status two "$code" 200
  jq -e '(.choices | length) == 2 and .usage.completion_tokens <= 6' "$work/two.body" >/dev/null \
    || fail "n: 2: $(jq -c '{choices: (.choices | length), usage}' "$work/two.body")"
  metered+=("$(header two x-garmr-request-id):$(jq .usage.total_tokens "$work/two.body")")
  echo "ok: 2 choices, $(jq .usage.completion_tokens "$work/two.body") completion tokens across them"
fi

total=0
for pair in "${metered[@]}"; do total=$((total + ${pair#*:})); done
count="${#metered[@]}"

echo "== 4. my budget and admin spend"
remaining() {
  curl -sS --noproxy '*' "$GATEWAY/garmr/v1/budget" -H @"$work/key-header" \
    | jq '[.budgets[] | select(.scope == "developer" and .period == "daily") | .remaining_tokens] | first'
}
# Settlements are written just after each response.
for _ in $(seq 50); do [[ "$(remaining)" == $((TOKEN_LIMIT - total)) ]] && break; sleep 0.1; done
left="$(remaining)"
[[ "$left" == $((TOKEN_LIMIT - total)) ]] \
  || fail "the budget endpoint shows $left tokens left, expected $TOKEN_LIMIT - $total"
spend="$(admin GET "/orgs/$org/spend" | jq -c --arg m "$membership" \
  '[.data[] | select(.subject_kind == "membership" and .subject_id == $m)
   | .periods[] | select(.period == "daily")] | first | {spent_micros, spent_tokens}')"
[[ "$spend" == "{\"spent_micros\":0,\"spent_tokens\":$total}" ]] \
  || fail "admin spend shows $spend, expected $total tokens at 0 micros"
echo "ok: $total tokens spent at \$0 by $count requests, $left left"

echo "== 5. ledger"
psql_q() { docker compose exec -T postgres psql -U garmr -d garmr -qtAF '|' -c "$1"; }
settles() { # $1 = provider: the settle rows of this membership for it
  psql_q "SELECT request_id, amount_micros, tokens, outcome,
                 coalesce(usage_detail->>'configured_free', '-')
          FROM ledger_entries
          WHERE membership_id = '$membership' AND kind = 'settle' AND provider = '$1'
          ORDER BY request_id"
}
rows="$(settles "$SLUG")"
[[ "$(grep -c . <<<"$rows")" == "$count" ]] || fail "expected $count $SLUG settle rows, found: $rows"
for pair in "${metered[@]}"; do
  outcome=completed
  # Vertex AI's stream usage (counts only in the last of many usage
  # objects) is flagged uncertain, so the stream settles as incomplete,
  # at the right tokens, until milestone 8's Vertex quirk.
  [[ "$PROVIDER" == vertex && "${pair%%:*}" == "$id_stream" ]] && outcome=incomplete
  grep -qx "${pair%%:*}|0|${pair#*:}|$outcome|true" <<<"$rows" \
    || fail "no settle row ${pair%%:*} with \$0, ${pair#*:} tokens, $outcome, configured_free: $rows"
done
echo "ok: $count settle rows, provider $SLUG, \$0, completed (Vertex's stream: incomplete), configured_free, tokens as reported"

echo "== 6. metrics"
scrape="$(curl -sS --noproxy '*' "$METRICS")"
# Summed over the listed names (OpenRouter may report its model's base name).
counted="$(grep '^garmr_requests_total{' <<<"$scrape" \
  | grep -F -e "model=\"$MODEL\",provider=\"$SLUG\",status=\"200\"" \
    ${EXTRA_MODEL:+-e "model=\"$EXTRA_MODEL\",provider=\"$SLUG\",status=\"200\""} \
  | awk '{ s += $NF } END { printf "%d", s }')"
[[ "$counted" == "$count" ]] \
  || fail "garmr_requests_total for provider $SLUG, model $MODEL${EXTRA_MODEL:+ or $EXTRA_MODEL}: $counted, expected $count"
if grep '^garmr_requests_total{' <<<"$scrape" | grep -qF "model=\"other\",provider=\"$SLUG\""; then
  fail "the metrics label a $SLUG model \"other\""
fi
echo "ok: garmr_requests_total{model=\"$MODEL\"${EXTRA_MODEL:+ or \"$EXTRA_MODEL\"},provider=\"$SLUG\",status=\"200\",...} $count"

echo "== 7. refusals"
request="{\"model\":\"$MODEL\",\"n\":128,\"max_tokens\":$MAX_OUTPUT,\"messages\":$(messages hi)}"
code="$(chat too-big "$request")"
expect_status too-big "$code" 403
jq -e '.error.type == "insufficient_quota"' "$work/too-big.body" >/dev/null \
  || fail "too big: $(cat "$work/too-big.body")"
[[ "$(header too-big x-should-retry)" == false ]] || fail "too big: no x-should-retry: false"
echo "ok: 128 choices of $MAX_OUTPUT tokens: 403 insufficient_quota, x-should-retry: false"
for model in garmr-live-no-such-model claude-haiku-5-5; do
  request="{\"model\":\"$model\",\"messages\":$(messages hi)}"
  code="$(chat unknown "$request")"
  expect_status "unknown" "$code" 404
  jq -e '.error.code == "model_not_found"' "$work/unknown.body" >/dev/null \
    || fail "$model: $(cat "$work/unknown.body")"
  echo "ok: $model: 404 model_not_found"
done
request="{\"model\":\"$MODEL\",\"MAX_TOKENS\":5,\"messages\":$(messages hi)}"
code="$(chat odd-case "$request")"
expect_status odd-case "$code" 400
jq -e '.error.param == "max_tokens"' "$work/odd-case.body" >/dev/null \
  || fail "MAX_TOKENS: $(cat "$work/odd-case.body")"
echo "ok: MAX_TOKENS: 400, param max_tokens"
printf 'authorization: Bearer sk-garmr-nope\n' >"$work/bad-key-header"
request="{\"model\":\"$MODEL\",\"messages\":$(messages hi)}"
code="$(chat bad-key "$request" "$work/bad-key-header")"
expect_status bad-key "$code" 401
jq -e '.error.code == "invalid_api_key"' "$work/bad-key.body" >/dev/null \
  || fail "bad key: $(cat "$work/bad-key.body")"
echo "ok: bad key: 401 invalid_api_key"

echo "== 8. a model $PROVIDER doesn't have"
request="{\"model\":\"$MISSING_MODEL\",\"messages\":$(messages hi)}"
code="$(chat missing "$request")"
if [[ -n "$HOSTED" ]]; then
  # A hosted provider's status for a model it doesn't know is its own (a 4xx).
  [[ "$code" == 4?? && "$code" != 429 ]] || hosted_trouble missing "$code"
  [[ "$code" == 4?? ]] || fail "missing model returned $code, expected a 4xx: $(head -c 400 "$work/missing.body")"
else
  expect_status missing "$code" 404
fi
jq -e '.error.type == "upstream_error"' "$work/missing.body" >/dev/null \
  || fail "missing model: $(cat "$work/missing.body")"
# Ollama says "not found"; vLLM says "does not exist. Valid aliases: <the
# models it serves>". None of it may reach the client.
for text in 'not found' 'NotFoundError' 'does not exist' 'Valid aliases' 'not a valid' 'OpenRouter' 'Vertex' 'googleapis' \
  'garmr-does-not-exist' "$MODEL"; do
  if grep -qiF -- "$text" "$work/missing.body"; then
    fail "$PROVIDER's own error text reached the client: $(cat "$work/missing.body")"
  fi
done
echo "ok: $code upstream_error, Garmr's fixed body: $(jq -r .error.message "$work/missing.body")"

if [[ -n "${OPENAI_API_KEY:-}" ]]; then
  echo "== OpenAI: $OPENAI_MODEL (costs a few tokens)"
  request="{\"model\":\"$OPENAI_MODEL\",\"max_completion_tokens\":16,\"messages\":$(messages 'Say hi.')}"
  code="$(chat openai "$request")"
  expect_status openai "$code" 200
  jq -e '.usage.total_tokens > 0' "$work/openai.body" >/dev/null || fail "OpenAI: no usage"
  request="{\"model\":\"$OPENAI_MODEL\",\"max_completion_tokens\":16,\"stream\":true,\"messages\":$(messages 'Say hi.')}"
  code="$(chat openai-stream "$request")"
  expect_status openai-stream "$code" 200
  grep -q '^data: \[DONE\]' "$work/openai-stream.body" || fail "OpenAI stream did not end with [DONE]"
  grep '^data: {' "$work/openai-stream.body" | sed 's/^data: //' \
    | jq -s -e 'any(.[]; .usage.total_tokens > 0)' >/dev/null || fail "OpenAI stream: no usage chunk"
  for _ in $(seq 50); do [[ "$(settles openai | grep -c .)" == 2 ]] && break; sleep 0.1; done
  rows="$(settles openai)"
  [[ "$(grep -c . <<<"$rows")" == 2 ]] || fail "expected 2 openai settle rows, found: $rows"
  while IFS='|' read -r _ micros tokens outcome _; do
    [[ "$micros" -gt 0 && "$tokens" -gt 0 && "$outcome" == completed ]] \
      || fail "OpenAI settle row: $micros micros, $tokens tokens, $outcome"
  done <<<"$rows"
  cost="$(awk -F'|' '{ s += $2 } END { printf "%d", s }' <<<"$rows")"
  echo "ok: 2 settle rows, provider openai, metered; cost $cost micro-USD (\$$(awk -v m="$cost" 'BEGIN { printf "%.6f", m / 1000000 }'))"

  echo "== OpenAI: unlisted_models = \"forward\", $OPENAI_UNLISTED_MODEL (costs a few tokens)"
  # The openai table is the file's last, so the line joins it. Restarted
  # only now, so the 404 checks above never reached OpenAI.
  stop_gateway
  printf 'unlisted_models = "forward"\n' >>"$work/gateway.toml"
  start_gateway
  for _ in $(seq 30); do [[ "$(probe)" == 400 ]] && break; sleep 0.1; done
  [[ "$(probe)" == 400 ]] || fail "the key was not live within 3 s of the restart"
  request="{\"model\":\"$OPENAI_UNLISTED_MODEL\",\"max_completion_tokens\":16,\"messages\":$(messages 'Say hi.')}"
  code="$(chat unlisted "$request")"
  expect_status unlisted "$code" 200
  tokens_unlisted="$(jq -e '.usage.total_tokens' "$work/unlisted.body")" || fail "unlisted: no usage"
  id_unlisted="$(header unlisted x-garmr-request-id)"
  [[ "$id_unlisted" =~ ^[A-Za-z0-9_-]+$ ]] || fail "unlisted: no x-garmr-request-id"
  unlisted_row() {
    psql_q "SELECT amount_micros, tokens, outcome, 'unpriced' = ANY(flags),
                   coalesce(usage_detail->>'unpriced', '-'), requested_model
            FROM ledger_entries WHERE request_id = '$id_unlisted' AND kind = 'settle'"
  }
  for _ in $(seq 50); do [[ -n "$(unlisted_row)" ]] && break; sleep 0.1; done
  row="$(unlisted_row)"
  [[ "$row" == "0|$tokens_unlisted|completed|t|true|$OPENAI_UNLISTED_MODEL" ]] \
    || fail "unlisted settle row: expected \$0, $tokens_unlisted tokens, completed, unpriced: $row"
  echo "ok: forwarded, 200; settle row: $tokens_unlisted real tokens, \$0, completed, flagged unpriced"
fi

echo "== revoked key"
admin POST "/keys/$key_id/revoke" >/dev/null
sleep 1
code="$(probe)"
[[ "$code" == 401 ]] || fail "a revoked key returned $code a second later, expected 401"
echo "ok: 401"

echo "== gateway log"
# The secrets go to grep in a file, not its arguments (visible in `ps`).
{ jq -r .secret "$work/key.json"; cat "$work/admin-token"; echo; } >"$work/secrets"
if [[ -n "${OPENAI_API_KEY:-}" ]]; then printf '%s\n' "$OPENAI_API_KEY" >>"$work/secrets"; fi
if [[ -n "${VLLM_API_KEY:-}" ]]; then printf '%s\n' "$VLLM_API_KEY" >>"$work/secrets"; fi
if [[ "$PROVIDER" == openrouter ]]; then printf '%s\n' "$OPENROUTER_API_KEY" >>"$work/secrets"; fi
if [[ "$PROVIDER" == vertex ]]; then { cat "$work/vertex-token"; echo; } >>"$work/secrets"; fi
if grep -qF -f "$work/secrets" "$work/gateway.log"; then
  fail "a key or token appeared in the gateway log"
fi
stop_gateway
echo "PASS in ${SECONDS}s: no keys or tokens in the log; the gateway stopped cleanly"
