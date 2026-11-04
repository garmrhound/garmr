#!/usr/bin/env bash
# Manual smoke test against the real Anthropic API (costs a few tokens).
#
#   ANTHROPIC_API_KEY=sk-ant-... scripts/smoke-test.sh
#
# Builds garmr, creates a throwaway key and config, starts the gateway, sends a
# normal and a streaming request through it, checks a bad key is refused,
# stops it with SIGTERM and prints the usage records. Nothing is left behind.
set -euo pipefail

: "${ANTHROPIC_API_KEY:?set ANTHROPIC_API_KEY to a real Anthropic key}"
MODEL="${SMOKE_MODEL:-claude-haiku-5-5}"
PORT="${SMOKE_PORT:-18080}"
BASE="http://127.0.0.1:${PORT}"

cd "$(dirname "$0")/.."
cargo build --quiet
garmr="${CARGO_TARGET_DIR:-target}/debug/garmr"
# Never send requests to some other process that already owns the port.
if curl -s --noproxy '*' -o /dev/null "$BASE/healthz"; then
  echo "FAIL: something is already listening on port $PORT (set SMOKE_PORT)" >&2
  exit 1
fi
work="$(mktemp -d)"
gateway_pid=""
cleanup() {
  [[ -n "$gateway_pid" ]] && kill "$gateway_pid" 2>/dev/null || true
  rm -r -- "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  # The gateway's warnings and errors say why (they never contain keys).
  if [[ -s "$work/gateway.log" ]]; then
    echo "-- gateway warnings and errors:" >&2
    grep -E '"level":"(WARN|ERROR)"' "$work/gateway.log" >&2 || true
  fi
  exit 1
}

keygen_out="$("$garmr" keygen)"
key="$(sed -n 's/^ *\(sk-garmr-[0-9a-f]*\)$/\1/p' <<<"$keygen_out")"
hash="$(sed -n 's/^key_sha256 = "\([0-9a-f]*\)"$/\1/p' <<<"$keygen_out")"
[[ -n "$key" && -n "$hash" ]] || fail "could not read keygen output"

cat >"$work/gateway.toml" <<TOML
[server]
listen_addr = "127.0.0.1:${PORT}"

[[keys]]
id = "smoke-test"
key_sha256 = "${hash}"
developer = "smoke"
team = "smoke"
org = "smoke"
TOML

# RUST_LOG unset: default logging, so nothing verbose can echo request data.
env -u RUST_LOG GATEWAY_CONFIG="$work/gateway.toml" "$garmr" >"$work/gateway.log" 2>&1 &
gateway_pid=$!
for _ in $(seq 50); do
  kill -0 "$gateway_pid" 2>/dev/null || { cat "$work/gateway.log"; fail "gateway exited at startup"; }
  curl -sf --noproxy '*' "$BASE/healthz" >/dev/null && break
  sleep 0.1
done
curl -sf --noproxy '*' "$BASE/healthz" >/dev/null || { cat "$work/gateway.log"; fail "gateway did not start"; }

request() { # $1 = "true" or "false" for stream
  curl -sS --noproxy '*' -w '\n%{http_code}' "$BASE/v1/messages" \
    -H "x-api-key: $key" -H "anthropic-version: 2023-06-01" \
    -H "content-type: application/json" \
    -d "{\"model\":\"$MODEL\",\"max_tokens\":16,\"stream\":$1,\"messages\":[{\"role\":\"user\",\"content\":\"Say hi\"}]}"
}

echo "== non-streaming"
out="$(request false)"; echo "$out"
[[ "$(tail -n1 <<<"$out")" == 200 ]] || fail "non-streaming request did not return 200"

echo "== streaming"
out="$(request true)"
[[ "$(tail -n1 <<<"$out")" == 200 ]] || { echo "$out"; fail "streaming request did not return 200"; }
grep -q 'message_stop' <<<"$out" || fail "stream did not finish with message_stop"
echo "stream ok ($(grep -c '^event:' <<<"$out") events)"

echo "== bad key"
code="$(curl -s --noproxy '*' -o /dev/null -w '%{http_code}' "$BASE/v1/messages" -H 'x-api-key: sk-garmr-nope' -d '{}')"
[[ "$code" == 401 ]] || fail "bad key returned $code, expected 401"
echo "401 ok"

echo "== graceful shutdown"
kill -TERM "$gateway_pid"
wait "$gateway_pid" || fail "gateway exited non-zero on SIGTERM"
gateway_pid=""
echo "stopped cleanly"

echo "== usage records"
# Two, not three: the bad-key request gets a warn line, not a usage record.
grep 'target":"usage' "$work/gateway.log" || fail "no usage records logged"
[[ "$(grep -c 'target":"usage' "$work/gateway.log")" == 2 ]] || fail "expected exactly 2 usage records"

if grep -qF -e "$ANTHROPIC_API_KEY" -e "$key" "$work/gateway.log"; then
  fail "a key appeared in the gateway log"
fi
echo "PASS: no keys in the log"
