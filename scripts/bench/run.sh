#!/usr/bin/env bash
# The gateway-overhead benchmark (docs/benchmarks.md): a fixed load against
# Garmr in front of scripts/stub-upstream.py, compared with the same load
# straight to the stub. No real provider, no real key, no cost.
#
#   scripts/bench/run.sh                 # durable and ephemeral, strict and loose
#   BENCH_MODES=ephemeral BENCH_STRATEGIES=loose scripts/bench/run.sh
#
# Needs python3, psql, curl and cargo, and for durable mode the compose
# Postgres (or any Postgres whose user may create databases) at DATABASE_URL
# (default: the one in .cargo/config.toml). Each durable run creates a
# throwaway database per strategy (garmr_bench_<strategy>_<pid>) and drops it
# afterwards. Ephemeral mode loads the same seed into memory instead.
#
# Settings (environment):
#   BENCH_MODES       durable and/or ephemeral                   [durable ephemeral]
#   BENCH_STRATEGIES  strict and/or loose, the seed's org policy [strict loose]
#   BENCH_FORMATS     messages and/or chat                       [messages chat]
#   BENCH_REQUESTS    timed requests per side and format         [3000]
#   BENCH_CONCURRENCY client threads, one connection each        [4]
#   BENCH_WARMUP      untimed requests per side first            [300]
#   BENCH_ROUNDS      alternating direct/gateway rounds          [3]
#   BENCH_DELAY_MS    the stub's delay before each answer        [0]
#   BENCH_TWO_ZONE    1: durable runs set [database] two_zone_strict, so
#                     strict admits from memory within its claims; the
#                     label gains /two-zone                     [0]
#   BENCH_DECISION_DAYS durable runs set [database] decision_retention_days,
#                     so each request's decisions are stored (off, 0, by
#                     default); empty leaves the default            []
#   BENCH_CALLOUT     1: every run configures one `policy` callout,
#                     scripts/bench/callout.py on loopback, which allows
#                     every request; the label gains /callout, and the
#                     run measures what a callout costs (5c task 4)  [0]
#   BENCH_OUT         where the JSON lines go [target/bench/results-<time>.jsonl]
#                     (each run's gateway log is kept beside it)
#   BENCH_BUILD_FLAGS extra flags for the release build, such as
#                     --ignore-rust-version on a machine without the MSRV []
#
# Exit 0 if every run met its target, 2 if one missed, 1 on any failure.
set -euo pipefail
umask 077

cd "$(dirname "$0")/../.."
root="$(pwd)"

for tool in python3 psql curl cargo; do
  command -v "$tool" >/dev/null || { echo "FAIL: $tool is needed" >&2; exit 1; }
done

DATABASE_URL="${DATABASE_URL:-postgres://garmr:garmr-dev-only@127.0.0.1:5432/garmr}"
MODES="${BENCH_MODES:-durable ephemeral}"
STRATEGIES="${BENCH_STRATEGIES:-strict loose}"
FORMATS="${BENCH_FORMATS:-messages chat}"
REQUESTS="${BENCH_REQUESTS:-3000}"
CONCURRENCY="${BENCH_CONCURRENCY:-4}"
WARMUP="${BENCH_WARMUP:-300}"
ROUNDS="${BENCH_ROUNDS:-3}"
DELAY_MS="${BENCH_DELAY_MS:-0}"
TWO_ZONE="${BENCH_TWO_ZONE:-0}"
case "$TWO_ZONE" in 0 | 1) ;; *) echo "FAIL: BENCH_TWO_ZONE is 0 or 1" >&2; exit 1 ;; esac
DECISION_DAYS="${BENCH_DECISION_DAYS:-}"
CALLOUT="${BENCH_CALLOUT:-0}"
case "$CALLOUT" in 0 | 1) ;; *) echo "FAIL: BENCH_CALLOUT is 0 or 1" >&2; exit 1 ;; esac
[[ -z "$DECISION_DAYS" || "$DECISION_DAYS" =~ ^[0-9]{1,2}$ ]] \
  || { echo "FAIL: BENCH_DECISION_DAYS is empty or a whole number from 0 to 90" >&2; exit 1; }
mkdir -p target/bench
OUT="${BENCH_OUT:-target/bench/results-$(date +%Y%m%dT%H%M%S).jsonl}"
: >"$OUT"

work="$(mktemp -d)"
stub_pid=""
callout_pid=""
gateway_pid=""
database=""

stop() { # $1 = pid; SIGTERM, then wait for it
  [[ -n "$1" ]] || return 0
  kill -TERM "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}

# psql against DATABASE_URL's server with the password in PGPASSWORD, not
# in argv, where any local user could read it in `ps`. A percent-encoded
# password isn't decoded: use a plain one, or leave it out of the URL and
# set PGPASSWORD yourself.
psql_admin() {
  local url="$DATABASE_URL"
  if [[ "$url" =~ ^(postgres(ql)?://[^:/@]+):([^@]*)@(.*)$ ]]; then
    PGPASSWORD="${BASH_REMATCH[3]}" psql -q "${BASH_REMATCH[1]}@${BASH_REMATCH[4]}" "$@"
  else
    psql -q "$url" "$@"
  fi
}

drop_database() {
  [[ -n "$database" ]] || return 0
  psql_admin -c "DROP DATABASE IF EXISTS $database WITH (FORCE)" >/dev/null 2>&1 \
    || echo "WARN: could not drop database $database" >&2
  database=""
}

cleanup() {
  stop "$gateway_pid"
  stop "$stub_pid"
  stop "$callout_pid"
  drop_database
  rm -r -- "$work"
}
trap cleanup EXIT

fail() {
  echo "FAIL: $*" >&2
  if [[ -f "$work/gateway.log" ]]; then
    echo "-- gateway warnings and errors:" >&2
    grep -E '"level":"(WARN|ERROR)"' "$work/gateway.log" >&2 || true
  fi
  exit 1
}

database_url() { # $1 = database: DATABASE_URL's server, its query kept
  local base="${DATABASE_URL%%\?*}" query=""
  if [[ "$DATABASE_URL" == *\?* ]]; then query="?${DATABASE_URL#*\?}"; fi
  printf '%s/%s%s' "${base%/*}" "$1" "$query"
}

free_port() {
  python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}

wait_for() { # $1 = URL; up to 30 s
  for _ in $(seq 150); do
    curl -sf --noproxy '*' -o /dev/null "$1" && return 0
    sleep 0.2
  done
  return 1
}

machine() { # the hardware the numbers came from
  if command -v sysctl >/dev/null && sysctl -n machdep.cpu.brand_string >/dev/null 2>&1; then
    echo "cpu: $(sysctl -n machdep.cpu.brand_string), $(sysctl -n hw.ncpu) cores," \
      "$(($(sysctl -n hw.memsize) / 1073741824)) GiB, $(uname -sr)"
  else
    echo "cpu: $(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | cut -d: -f2-)," \
      "$(getconf _NPROCESSORS_ONLN) cores, $(uname -sr)"
  fi
}

load_averages() {
  uptime | sed 's/.*load average[s]*: //'
}

echo "== building garmr (release)"
# shellcheck disable=SC2086 # BENCH_BUILD_FLAGS is a list of flags
# The checkout's own commit, passed in so `garmr version` names what was
# measured: build.rs's git fallback can keep a stale stamp when a packed
# branch ref moves. A GARMR_GIT_COMMIT already set wins.
GARMR_GIT_COMMIT="${GARMR_GIT_COMMIT:-$(git rev-parse HEAD 2>/dev/null || true)}" \
  cargo build --release --locked ${BENCH_BUILD_FLAGS:-} --bin garmr >/dev/null 2>&1 \
  || fail "cargo build --release failed"
garmr="$root/target/release/garmr"

echo "== starting the stub upstream"
python3 scripts/stub-upstream.py --port 0 --delay-ms "$DELAY_MS" >"$work/stub.out" 2>"$work/stub.err" &
stub_pid=$!
stub_port=""
for _ in $(seq 100); do
  stub_port="$(sed -n 's/^stub-upstream listening on 127\.0\.0\.1:\([0-9]*\)$/\1/p' "$work/stub.out")"
  [[ -n "$stub_port" ]] && break
  sleep 0.1
done
[[ -n "$stub_port" ]] || fail "the stub did not start: $(cat "$work/stub.err")"
stub="http://127.0.0.1:$stub_port"

callout=""
if [[ "$CALLOUT" == 1 ]]; then
  echo "== starting the loopback callout"
  python3 -I scripts/bench/callout.py --port 0 >"$work/callout.out" 2>"$work/callout.err" &
  callout_pid=$!
  callout_port=""
  for _ in $(seq 100); do
    callout_port="$(sed -n 's/^callout listening on 127\.0\.0\.1:\([0-9]*\)$/\1/p' "$work/callout.out")"
    [[ -n "$callout_port" ]] && break
    sleep 0.1
  done
  [[ -n "$callout_port" ]] || fail "the callout did not start: $(cat "$work/callout.err")"
  callout="http://127.0.0.1:$callout_port/check"
fi
load_before="$(load_averages)"

# A throwaway gateway key for this run, kept in a file (never in argv).
python3 - "$work/key" "$work/key.sha256" <<'PY'
import hashlib, secrets, sys
key = "sk-garmr-" + secrets.token_hex(32)
open(sys.argv[1], "w").write(key)
open(sys.argv[2], "w").write(hashlib.sha256(key.encode()).hexdigest())
PY

write_seed() { # $1 = enforcement
  cat >"$work/seed.toml" <<EOF
[[orgs]]
slug = "bench"
name = "Bench"

[[teams]]
org = "bench"
slug = "load"
name = "Load"

[[members]]
org = "bench"
slug = "runner"
display_name = "Runner"

[[memberships]]
org = "bench"
team = "load"
member = "runner"

[[keys]]
org = "bench"
team = "load"
member = "runner"
label = "bench"
key_sha256 = "$(cat "$work/key.sha256")"

# Generous limits: the run must never be refused, but every budget level
# (org, team, member) is checked and counted, as in production.
[[budgets]]
org = "bench"
scope = "org"
period = "monthly"
limit_usd = "1000000.00"

[[budgets]]
org = "bench"
scope = "team"
team = "load"
period = "daily"
limit_usd = "100000.00"

[[budgets]]
org = "bench"
scope = "member"
team = "load"
member = "runner"
period = "daily"
limit_usd = "100000.00"

[[policies]]
org = "bench"
enforcement = "$1"
EOF
}

write_config() { # $1 = gateway port, $2 = mode
  cat >"$work/garmr.toml" <<EOF
[server]
listen_addr = "127.0.0.1:$1"

[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "$stub"
catalog = "anthropic"

[[providers]]
slug = "openai"
format = "openai_chat"
base_url = "$stub/v1"
catalog = "openai"
EOF
  # One metadata-only policy callout on loopback (http is allowed there for
  # a metadata entry), with the bench's own generous timeout.
  if [[ -n "$callout" ]]; then
    printf '\n[[extensions]]\nname = "bench"\nslot = "policy"\nurl = "%s"\ntimeout_ms = 1000\n' \
      "$callout" >>"$work/garmr.toml"
  fi
  # Durable mode reads the seed from the config, ephemeral from GARMR_SEED_FILE.
  # Durable mode also serves the admin API, as a production gateway with
  # [admin] does. Decision storage is off by default (decision_retention_days
  # 0); BENCH_DECISION_DAYS above 0 turns it on, to measure what it costs.
  if [[ "$2" == durable ]]; then
    printf '\n[admin]\nlisten_addr = "127.0.0.1:%s"\n' "$(free_port)" >>"$work/garmr.toml"
    printf '\n[database]\nseed_file = "%s"\n' "$work/seed.toml" >>"$work/garmr.toml"
    if [[ "$TWO_ZONE" == 1 ]]; then
      printf 'two_zone_strict = true\n' >>"$work/garmr.toml"
    fi
    if [[ -n "$DECISION_DAYS" ]]; then
      printf 'decision_retention_days = %s\n' "$DECISION_DAYS" >>"$work/garmr.toml"
    fi
  fi
}

start_gateway() { # $1 = mode, $2 = strategy; sets gateway_pid and gateway_port
  local store
  write_seed "$2"
  gateway_port="$(free_port)"
  write_config "$gateway_port" "$1"
  if [[ "$1" == durable ]]; then
    database="garmr_bench_${2}_$$"
    psql_admin -c "CREATE DATABASE $database" >/dev/null \
      || fail "cannot create database $database (is Postgres up, may the user create databases?)"
    # A throwaway token for this run's admin API, never printed.
    store=("DATABASE_URL=$(database_url "$database")"
      "GARMR_ADMIN_TOKEN=$(python3 -c 'import secrets; print(secrets.token_hex(32))')")
  else
    # No DATABASE_URL: the seed's keys, budgets and policy, held in memory.
    store=(GARMR_ALLOW_EPHEMERAL=1 "GARMR_SEED_FILE=$work/seed.toml")
  fi
  # Only what Garmr needs: never a real provider key from this shell.
  env -i PATH="$PATH" GARMR_CONFIG="$work/garmr.toml" "${store[@]}" \
    ANTHROPIC_API_KEY="sk-ant-stub-not-a-real-key" RUST_LOG=info \
    "$garmr" >"$work/gateway.log" 2>&1 &
  gateway_pid=$!
  wait_for "http://127.0.0.1:$gateway_port/healthz" || fail "the gateway did not start"
}

for mode in $MODES; do
  for strategy in $STRATEGIES; do
    case "$strategy" in strict | loose) ;; *) fail "unknown strategy $strategy" ;; esac
    echo "== $mode, $strategy"
    case "$mode" in durable | ephemeral) ;; *) fail "unknown mode $mode" ;; esac
    start_gateway "$mode" "$strategy"
    label="$mode/$strategy"
    if [[ "$TWO_ZONE" == 1 && "$mode" == durable ]]; then
      label="$label/two-zone"
    fi
    if [[ "$CALLOUT" == 1 ]]; then
      label="$label/callout"
    fi
    for format in $FORMATS; do
      python3 scripts/bench/load.py measure --stub "$stub" \
        --gateway "http://127.0.0.1:$gateway_port" --format "$format" \
        --key-file "$work/key" --requests "$REQUESTS" --concurrency "$CONCURRENCY" \
        --warmup "$WARMUP" --rounds "$ROUNDS" --label "$label" >>"$OUT" \
        || fail "the $format load against $mode/$strategy failed"
    done
    stop "$gateway_pid"
    gateway_pid=""
    if [[ "$label" == */two-zone ]]; then
      # How many timed and warmup requests the far zone admitted from memory.
      far="$(DATABASE_URL="$(database_url "$database")" psql_admin -tAc \
        "SELECT count(*) FILTER (WHERE 'far_zone' = ANY(flags)) || ' of ' || count(*)
           FROM ledger_entries WHERE kind = 'reserve'")"
      echo "far zone: $far reserves admitted from memory"
    fi
    if [[ "$mode" == durable ]]; then
      # Decision rows stored (slice 5): a commit without the table says so.
      stored="$(DATABASE_URL="$(database_url "$database")" psql_admin -tAc \
        "SELECT CASE WHEN to_regclass('request_decisions') IS NULL THEN 'no decision store'
                ELSE (SELECT count(*) FROM request_decisions) || ' decision records stored' END" \
        2>/dev/null || echo "decision records not read")"
      echo "decisions: $stored"
    fi
    # Garmr's log holds no keys or prompts; kept for a run that failed.
    cp "$work/gateway.log" "${OUT%.jsonl}.$mode-$strategy.gateway.log"
    drop_database
  done
done

echo "== machine"
machine
# The build measured, so a run's printed output names its own commit.
echo "garmr: $("$garmr" version 2>/dev/null | awk '/^garmr /{v=$2} /^commit /{c=$2} END{print (v ? v : "unknown") ", commit " (c ? c : "unknown")}')"
echo "load averages before: $load_before"
echo "load averages after:  $(load_averages)"
echo "== results ($OUT)"
python3 scripts/bench/load.py report "$OUT"
