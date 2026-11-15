#!/usr/bin/env bash
# Manual smoke test of the compose stack against the real Anthropic API
# (costs a few tokens). Needs docker, curl, jq and openssl.
#
#   ANTHROPIC_API_KEY=sk-ant-... scripts/smoke-test.sh
#
# Builds the image and starts the compose gateway afresh, with a throwaway
# admin token made for this run. Then, through the admin API, it creates an
# org (new each run), a team, a developer, their membership, a key and a $1
# daily budget; sends a normal and a streaming request; checks the ledger
# has a reserve and a settle for each and the spend endpoint counts them;
# checks a bad key gets 401 and a revoked key stops working within a second;
# stops the gateway with SIGTERM and checks its log (two usage records for
# the two requests, no keys or tokens).
#
# The smoke org stays in the compose database (orgs are archived, never
# deleted); `docker compose down -v` resets it. Postgres keeps running. If
# you had the compose gateway running, it is recreated with this run's
# admin token and left stopped: start it again with your own.
set -euo pipefail
umask 077

: "${ANTHROPIC_API_KEY:?set ANTHROPIC_API_KEY to a real Anthropic key}"
for tool in docker curl jq openssl; do
  command -v "$tool" >/dev/null || { echo "FAIL: $tool is needed" >&2; exit 1; }
done
MODEL="${SMOKE_MODEL:-claude-haiku-5-5}"
GATEWAY="http://127.0.0.1:8080"
ADMIN="http://127.0.0.1:8081/admin/v1"
METRICS="http://127.0.0.1:9464/metrics"
RUN="smoke-$(date +%s)"

cd "$(dirname "$0")/.."
work="$(mktemp -d)"
trap 'rm -r -- "$work"' EXIT

# A token for this run only, kept out of argv: curl reads headers from files.
GARMR_ADMIN_TOKEN="$(openssl rand -hex 32)"
export ANTHROPIC_API_KEY GARMR_ADMIN_TOKEN
printf 'authorization: Bearer %s\n' "$GARMR_ADMIN_TOKEN" >"$work/admin-header"

fail() {
  echo "FAIL: $*" >&2
  # The gateway's warnings and errors say why (they never contain keys).
  echo "-- gateway warnings and errors:" >&2
  docker compose logs --no-log-prefix garmr 2>/dev/null \
    | grep -E '"level":"(WARN|ERROR)"' >&2 || true
  exit 1
}

# Never send requests to some other process that owns the ports.
if ! docker compose ps --status running --services 2>/dev/null | grep -qx garmr; then
  for port in 8080 8081 9464; do
    if curl -s --noproxy '*' -o /dev/null "http://127.0.0.1:$port/"; then
      echo "FAIL: something other than the compose gateway is on port $port" >&2
      exit 1
    fi
  done
fi

echo "== starting the compose stack"
docker compose up -d --build --force-recreate --wait garmr >/dev/null 2>&1 \
  || fail "docker compose up failed"
for _ in $(seq 50); do
  curl -sf --noproxy '*' "$GATEWAY/healthz" >/dev/null && break
  sleep 0.2
done
curl -sf --noproxy '*' "$GATEWAY/healthz" >/dev/null || fail "the gateway did not start"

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
request="{\"slug\":\"$RUN\",\"name\":\"Smoke\"}"
org="$(uuid org "$(admin POST /orgs "$request" | jq -r .id)")"
team="$(uuid team "$(admin POST "/orgs/$org/teams" '{"slug":"smoke","name":"Smoke"}' | jq -r .id)")"
dev="$(uuid developer "$(admin POST "/orgs/$org/developers" '{"slug":"smoke","display_name":"Smoke"}' | jq -r .id)")"
membership="$(uuid membership "$(admin POST "/teams/$team/memberships" "{\"developer_id\":\"$dev\"}" | jq -r .id)")"
admin POST "/memberships/$membership/keys" '{"label":"smoke-test"}' >"$work/key.json"
key_id="$(uuid key "$(jq -r .key.id "$work/key.json")")"
printf 'x-api-key: %s\n' "$(jq -r .secret "$work/key.json")" >"$work/key-header"
admin POST "/orgs/$org/budgets" \
  "{\"scope\":\"developer\",\"membership_id\":\"$membership\",\"period\":\"daily\",\"limit_usd\":\"1.00\"}" \
  >/dev/null
echo "ok: key $key_id, \$1.00 daily budget"

# A new key reaches the gateway by change notice. Probe with a body that is
# not JSON: 401 while the key is unknown, 400 once it is live. Never sent on.
probe() {
  curl -s --noproxy '*' -o /dev/null -w '%{http_code}' "$GATEWAY/v1/messages" \
    -H @"$work/key-header" -H 'content-type: application/json' -d 'x'
}
for _ in $(seq 30); do [[ "$(probe)" == 400 ]] && break; sleep 0.1; done
[[ "$(probe)" == 400 ]] || fail "the new key was not live within 3 s"

request() { # $1 = "true" or "false" for stream; headers land in $work/headers-$1
  curl -sS --noproxy '*' -w '\n%{http_code}' -D "$work/headers-$1" "$GATEWAY/v1/messages" \
    -H @"$work/key-header" -H "anthropic-version: 2023-06-01" \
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

echo "== remaining-budget headers"
for kind in false true; do
  grep -qi '^x-garmr-budget-remaining-usd-for: developer/daily' "$work/headers-$kind" \
    || fail "no remaining-budget header on the stream=$kind response"
done
echo "ok: $(grep -i '^x-garmr-budget-remaining-usd:' "$work/headers-false" | tr -d '\r')"

echo "== ledger and spend"
ledger() {
  docker compose exec -T postgres psql -U garmr -d garmr -qtAc \
    "SELECT kind || '=' || count(*) FROM ledger_entries WHERE key_id = '$key_id'
     GROUP BY kind ORDER BY kind" | tr '\n' ' '
}
# Settlements are written just after each response.
for _ in $(seq 50); do [[ "$(ledger)" == "reserve=2 settle=2 " ]] && break; sleep 0.1; done
[[ "$(ledger)" == "reserve=2 settle=2 " ]] || fail "ledger for the key: $(ledger), expected reserve=2 settle=2"
spent="$(admin GET "/orgs/$org/spend" | jq --arg m "$membership" \
  '[.data[] | select(.subject_kind == "membership" and .subject_id == $m)
   | .periods[] | select(.period == "daily") | .spent_micros] | first')"
[[ "$spent" =~ ^[0-9]+$ && "$spent" -gt 0 ]] || fail "spend endpoint shows $spent for the developer today"
echo "ok: reserve and settle for both; spent today: $spent micro-USD"

echo "== my budget"
mine="$(curl -sS --noproxy '*' "$GATEWAY/garmr/v1/budget" -H @"$work/key-header")"
[[ "$(jq -r '.tightest.usd.scope + "/" + .tightest.usd.period' <<<"$mine")" == developer/daily ]] \
  || fail "the budget endpoint answered: $mine"
left="$(jq -r .tightest.usd.remaining_usd <<<"$mine")"
jq -e '.tightest.usd.remaining_usd | tonumber < 1' <<<"$mine" >/dev/null \
  || fail "\$$left left of \$1.00 after two requests"
jq -e 'tostring | test("org") | not' <<<"$mine" >/dev/null || fail "the budget endpoint mentions the org"
echo "ok: \$$left left today"

echo "== metrics"
scrape="$(curl -sS --noproxy '*' "$METRICS")"
grep -q '^garmr_requests_total{.*status="200".*} 2$' <<<"$scrape" \
  || fail "the scrape does not count the two requests"
grep -q '^garmr_store_health 0$' <<<"$scrape" || fail "the scrape does not show the store up"
echo "ok: $(grep -c '^# TYPE' <<<"$scrape") metric families"

echo "== bad key"
code="$(curl -s --noproxy '*' -o /dev/null -w '%{http_code}' "$GATEWAY/v1/messages" -H 'x-api-key: sk-garmr-nope' -d '{}')"
[[ "$code" == 401 ]] || fail "bad key returned $code, expected 401"
echo "401 ok"

echo "== revoked key"
admin POST "/keys/$key_id/revoke" >/dev/null
# Checked once, after a second: an earlier try could still reach Anthropic.
sleep 1
code="$(probe)"
[[ "$code" == 401 ]] || fail "a revoked key returned $code a second later, expected 401"
echo "401 ok"

echo "== graceful shutdown"
docker compose stop garmr >/dev/null 2>&1
exit_code="$(docker inspect --format '{{.State.ExitCode}}' "$(docker compose ps -aq garmr)")"
[[ "$exit_code" == 0 ]] || fail "gateway exited $exit_code on SIGTERM"
echo "stopped cleanly"

echo "== usage records"
docker compose logs --no-log-prefix garmr >"$work/gateway.log" 2>&1
# The two requests that reached Anthropic. The probes (400) are recorded
# too; the bad and revoked keys (401) only get warn lines.
answered="$(grep '"target":"usage' "$work/gateway.log" | grep -c '"status":200' || true)"
[[ "$answered" == 2 ]] || fail "expected 2 usage records with status 200, found $answered"
echo "ok: 2 usage records"

# The secrets go to grep in a file, not its arguments (visible in `ps`).
printf '%s\n' "$ANTHROPIC_API_KEY" "$(jq -r .secret "$work/key.json")" \
  "$GARMR_ADMIN_TOKEN" >"$work/secrets"
if grep -qF -f "$work/secrets" "$work/gateway.log"; then
  fail "a key or token appeared in the gateway log"
fi
echo "PASS: no keys or tokens in the log"
