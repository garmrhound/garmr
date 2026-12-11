#!/usr/bin/env bash
# Garmr's demo, in five beats, against scripts/stub-upstream.py: no real
# provider, no key, no cost. Every command it shows is the one it runs, with
# the generated key, the scratch directory, the ports, the binary and the
# burst's sizes left as variables ($KEY, $WORK, $PORT, $GW, $GARMR_BIN,
# $BURST, $BEFORE), and every other line is that command's
# real output (or a caption). It exits 1 the moment any beat's output is not
# what the demo says it is, so it can't drift from the product (a test,
# tests/it/stub_upstream/demo.rs, runs it in CI). scripts/demo.tape records
# it for the README.
#
#   cargo build --release && scripts/demo.sh
#
#   1. One command starts Garmr: ephemeral mode (memory only), a pinned dev
#      key and a $1.00 daily cap.
#   2. A request goes through; the response says what it cost and what is
#      left of the budget.
#   3. A request that could cost more than is left is refused before it is
#      sent, with the reason and the reset time; the stub's count of answers
#      shows it never reached the provider.
#   4. The burst: 200 requests at once against the same $1.00 cap, the gateway
#      audit's own requests sent by its own burst code (scripts/demo-burst.py),
#      and what Garmr counted and the true cost against the cap.
#   5. Where to see it: GET /garmr/v1/budget and /metrics.
#
# Settings (environment):
#   GARMR_BIN    the binary to run                 [target/release/garmr]
#   DEMO_PORT    the gateway's port on 127.0.0.1   [8080]
#   DEMO_BURST   requests in the burst             [200]
#   DEMO_PAUSE   seconds to pause between beats    [0; the recording sets it]
#                (any other value than 0 also holds each caption for 2 s)
#
# Needs python3 3.11 or later (the audit's scenarios are TOML), curl and
# openssl, and DEMO_PORT free; the stub takes a port the system picks. The
# dev key is generated per run, kept in the environment and never printed.
# The gateway, the stub and the scratch directory are removed on every exit.
# Settings that would change the gateway it starts (a database, another
# config, a seed, a listen address) are cleared from its environment first.
# shellcheck disable=SC2016 # show's commands: literal text, expanded by eval
set -euo pipefail
umask 077

cd "$(dirname "$0")/.."

# The demo's gateway is ephemeral and configured only by this script.
unset DATABASE_URL DATABASE_URL_FILE GARMR_CONFIG GATEWAY_CONFIG GARMR_SEED_FILE \
  GARMR_LISTEN_ADDR PORT GARMR_DEV_KEY_FILE GARMR_METRICS_TOKEN GARMR_METRICS_TOKEN_FILE \
  GARMR_ADMIN_TOKEN GARMR_ADMIN_TOKEN_FILE OPENAI_API_KEY ANTHROPIC_API_KEY_FILE

GARMR_BIN="${GARMR_BIN:-target/release/garmr}"
PORT="${DEMO_PORT:-8080}"
BURST="${DEMO_BURST:-200}"
PAUSE="${DEMO_PAUSE:-0}"
CAP_USD="1.00"
READY_SECONDS=30

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

for tool in python3 curl openssl; do
  command -v "$tool" >/dev/null || fail "$tool is needed"
done
python3 -I -c 'import sys; sys.exit(sys.version_info < (3, 11))' \
  || fail "python3 3.11 or later is needed (for tomllib)"
[[ -x "$GARMR_BIN" ]] || fail "no Garmr binary at $GARMR_BIN: run cargo build --release, or set GARMR_BIN"
[[ "$PORT" =~ ^[0-9]+$ ]] || fail "DEMO_PORT must be a port number"
[[ "$BURST" =~ ^[1-9][0-9]*$ ]] || fail "DEMO_BURST must be a positive number"

work="$(mktemp -d)"
# shellcheck disable=SC2034 # read by the commands show evaluates
WORK="$work"
stub_pid=""
garmr_pid=""

stop() { # $1 = pid
  [[ -n "$1" ]] || return 0
  kill -TERM "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}

cleanup() {
  local status=$?
  stop "$garmr_pid"
  stop "$stub_pid"
  rm -rf -- "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

# Bold captions and dim commands on a terminal; plain text in a log.
if [[ -t 1 ]]; then bold=$'\033[1m' dim=$'\033[2m' plain=$'\033[0m'; else bold="" dim="" plain=""; fi

beat() { # $1 = the beat's caption
  sleep "$PAUSE"
  printf '\n%s%s%s\n' "$bold" "$1" "$plain"
}

# caption TEXT: a dim comment line saying what to look at next. A caption
# states no figure of its own: the figures on screen are the run's. Its line
# ends after the hold, so the cursor stays on it meanwhile: the tape's
# Wait+Line reads the cursor's line, and waits for the last caption.
if [[ "$PAUSE" == 0 ]]; then CAPTION_PAUSE=0; else CAPTION_PAUSE=2; fi
caption() {
  printf '%s# %s%s' "$dim" "$1" "$plain"
  sleep "$CAPTION_PAUSE"
  printf '\n'
}

# show CMD [OUT [ERR]]: prints the command as typed ($KEY stays $KEY), then runs
# it, its output to OUT if given (the beat then prints the lines it needs).
# CMD comes only from this file, single-quoted so the viewer reads $GW and
# $KEY rather than their values (hence SC2016, off for the file).
# A CMD ending in " &" runs in the background (its pid in $!), its stdout to
# OUT and its stderr to ERR.
show() {
  printf '%s$ %s%s\n' "$dim" "$1" "$plain"
  if [[ "$1" == *" &" ]]; then
    eval "${1% &}"' > "$2" 2> "$3" &'
  elif [[ -n "${2:-}" ]]; then
    eval "$1" > "$2"
  else
    eval "$1"
  fi
}

# header NAME FILE: the value of response header NAME in FILE (curl -si).
header() {
  tr -d '\r' < "$2" | awk -v name="$1" '
    tolower($0) ~ "^" tolower(name) ":" { sub(/^[^:]*: */, ""); print; exit }'
}

status_of() { # FILE: the HTTP status of a curl -si response
  head -n 1 "$1" | awk '{ print $2 }'
}

answers() { # how many answers the stub has given
  if [[ -f "$work/truth.jsonl" ]]; then wc -l < "$work/truth.jsonl" | tr -d ' '; else echo 0; fi
}

# The stub, on the audit's cache-heavy scenario, writing each answer's true
# cost to the truth file before sending it.
python3 -I scripts/stub-upstream.py --port 0 --scenario cache-heavy \
  --truth "$work/truth.jsonl" > "$work/stub.out" 2> "$work/stub.err" &
stub_pid=$!
for _ in $(seq 1 50); do
  grep -q '^stub-upstream listening on ' "$work/stub.out" 2>/dev/null && break
  sleep 0.1
done
stub_addr="$(sed -n 's/^stub-upstream listening on //p' "$work/stub.out")"
[[ -n "$stub_addr" ]] || fail "the stub did not start: $(cat "$work/stub.err")"
STUB="$stub_addr"

cat > "$work/garmr.toml" <<EOF
[server]
listen_addr = "127.0.0.1:$PORT"
single_port = true

[metrics]

[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "http://$STUB"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"
EOF

KEY="sk-garmr-$(openssl rand -hex 32)"
export KEY
GW="localhost:$PORT"
export GW

caption "Garmr: an open-source LLM gateway with dollar caps per member"
caption "No API key, nothing billed: the provider here is a local stub"

beat "1. One command starts Garmr: in memory, with a \$$CAP_USD daily cap"
# $WORK/garmr.toml points the anthropic provider at the stub ($STUB).
caption "One command: Garmr in memory, a stub provider, a small daily cap"
show 'GARMR_DEV_DAILY_USD=1.00 GARMR_DEV_KEY=$KEY GARMR_CONFIG=$WORK/garmr.toml \
  GARMR_ALLOW_EPHEMERAL=1 ANTHROPIC_API_KEY=stub-not-a-real-key "$GARMR_BIN" &' \
  "$work/garmr.log" "$work/banner"
garmr_pid=$!
ready=""
for _ in $(seq 1 $((READY_SECONDS * 10))); do
  if curl -fsS "http://$GW/readyz" >/dev/null 2>&1; then ready=1; break; fi
  kill -0 "$garmr_pid" 2>/dev/null || break
  sleep 0.1
done
[[ -n "$ready" ]] || fail "Garmr did not become ready: $(cat "$work/banner" "$work/garmr.log")"
caption "The banner says what it is: in memory, one provider, lost on restart"
grep -v '^$' "$work/banner"
grep -q 'ephemeral' "$work/banner" || fail "the banner does not say ephemeral"
grep -q 'never printed' "$work/banner" || fail "the banner does not say the key is never printed"

beat "2. A request goes through: what it cost, and what is left today"
caption "A normal request. Garmr prices it from the provider's reported usage"
show 'curl -si $GW/v1/messages -H "x-api-key: $KEY" -H "anthropic-version: 2023-06-01" \
  -H "content-type: application/json" \
  -d '"'"'{"model":"claude-haiku-5-5","max_tokens":64,"messages":[{"role":"user","content":"Hi"}]}'"'"'' "$work/one"
caption "What it cost, settled, and what this member has left today"
grep -iE '^(HTTP/|x-garmr-(cost|budget))' "$work/one" | tr -d '\r'
[[ "$(status_of "$work/one")" == 200 ]] || fail "the first request was not answered 200"
cost="$(header x-garmr-cost-usd "$work/one")"
[[ "$cost" =~ ^0\.[0-9]{6}$ && "$cost" != 0.000000 ]] || fail "no cost on the first request: '$cost'"
[[ "$(header x-garmr-cost-basis "$work/one")" == settled ]] || fail "the first request's cost is not settled"
[[ -n "$(header x-garmr-budget-remaining-usd "$work/one")" ]] || fail "no budget left on the first request"
[[ "$(answers)" == 1 ]] || fail "the stub should have answered once, not $(answers) times"

beat "3. A request that could cost more than is left is refused before it is sent"
before="$(answers)"
show 'curl -si $GW/v1/messages -H "x-api-key: $KEY" -H "anthropic-version: 2023-06-01" \
  -H "content-type: application/json" \
  -d '"'"'{"model":"claude-opus-5-5","max_tokens":64000,"messages":[{"role":"user","content":"Hi"}]}'"'"'' "$work/two"
caption "Refused before sending: the reason, and when the budget resets"
grep -iE '^(HTTP/|x-garmr-reason|x-should-retry)' "$work/two" | tr -d '\r'
tail -n 1 "$work/two" | python3 -I -c 'import json, sys
print(json.dumps(json.load(sys.stdin)["error"]["garmr"], indent=2))'
[[ "$(status_of "$work/two")" == 403 ]] || fail "the large request was not refused with 403"
[[ "$(header x-garmr-reason "$work/two")" == budget_exhausted ]] || fail "the refusal's reason is not budget_exhausted"
grep -q '"resets_at":"' "$work/two" || fail "the refusal has no resets_at"
[[ "$(header x-should-retry "$work/two")" == false ]] || fail "the refusal does not say x-should-retry: false"
after="$(answers)"
caption "The provider never saw it: the stub's count did not move"
echo "The stub's answers before and after: $before, $after: it never reached the provider."
[[ "$after" == "$before" ]] || fail "the refused request reached the stub"
caption "SDKs read x-should-retry: false and don't retry it"

beat "4. The burst: $BURST requests at once against the same \$$CAP_USD cap"
# shellcheck disable=SC2034 # read by the command show evaluates
BEFORE="$(answers)"
caption "All at once: one member, one cap, the gateway's spend in memory"
caption "Each request holds its estimate, at the dearest rates, first"
show 'DEMO_KEY=$KEY python3 -I scripts/demo-burst.py --port $PORT --burst $BURST \
  --truth $WORK/truth.jsonl --answers-before $BEFORE   # the burst code of scripts/audit/audit.py'
caption "Once the holds fill the cap, the rest are refused, never sent"
caption "Counted stays within the cap; true cost is at or under counted"
caption "Holds are cautious, so a burst leaves much of the cap unspent"
echo "The audit runs this burst with Postgres, strict and loose, in four usage"
echo "scenarios and both wire formats: scripts/audit/run.sh (results: docs/audit.md)."

beat "5. Where to see it: the budget endpoint and the metrics"
caption "Each member can ask what they have left: GET /garmr/v1/budget"
show 'curl -s $GW/garmr/v1/budget -H "x-api-key: $KEY"' "$work/budget"
python3 -I -c 'import json, sys
budgets = json.load(open(sys.argv[1]))["budgets"]
print(json.dumps([{k: b[k] for k in ("scope", "period", "limit_usd", "remaining_usd")} for b in budgets], indent=2))' \
  "$work/budget"
grep -q "\"limit_usd\":\"$CAP_USD\"" "$work/budget" || fail "the budget endpoint does not show the \$$CAP_USD cap"
caption "Operators get Prometheus metrics: spend and refusals by reason"
show 'curl -s $GW/metrics' "$work/metrics"
grep -E '^garmr_(requests_total|spend_usd_micros_total|admission_refusals_total\{reason="budget_exhausted"\}|store_mode)' \
  "$work/metrics"
grep -qE '^garmr_admission_refusals_total\{reason="budget_exhausted"\} [1-9]' "$work/metrics" \
  || fail "the metrics count no budget refusals"
grep -qE '^garmr_store_mode\{mode="ephemeral"\} 1$' "$work/metrics" \
  || fail "the metrics do not say ephemeral"

sleep "$PAUSE"
printf '\nEvery beat matched what the demo says. Ephemeral mode keeps all of it in\n'
printf 'memory, lost on restart; set DATABASE_URL to keep it in Postgres.\n\n'
caption "Run it yourself: scripts/demo.sh, in github.com/garmrhound/garmr"
caption "Apache-2.0. The README lists what it doesn't do yet."
