#!/usr/bin/env bash
# The fresh-clone check: the README's quickstart, run as written from a
# fresh clone, then one request with the dev key Garmr prints to stderr.
#
#   scripts/first-run.sh            # clones this checkout's HEAD (file://)
#   scripts/first-run.sh SOURCE     # clones SOURCE, a path or URL
#   scripts/first-run.sh --check-readme [FILE]   # only checks the README
#
# The quickstart (keep these three lines equal to the README's):
#
#   git clone https://github.com/garmrhound/garmr && cd garmr
#   docker build -t garmr .
#   docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr
#
# Each line runs as written, with these changes so it is offline and free:
# the clone is of SOURCE (committed work only), into ./garmr; and `docker
# run` also gets -d and a name, plus a mounted config (GARMR_CONFIG, and
# GARMR_ALLOW_EPHEMERAL=1, which a config file without a database needs)
# whose anthropic provider points at scripts/stub-upstream.py on the host.
# Garmr has no variable for a provider's base URL. ANTHROPIC_API_KEY is a
# dummy: no real provider is called.
#
# It fails over MAX_COMMANDS quickstart commands or MAX_SECONDS from clone
# to answer; the image build (which tags `garmr`, as the quickstart does)
# is timed and reported separately, since its caching varies. Needs git,
# docker, python3 and curl, and port 8080 free on 127.0.0.1. The container,
# the stub and the clone are removed on every exit.
set -euo pipefail
umask 077

MAX_COMMANDS=3
MAX_SECONDS=300
READY_SECONDS=60
UPSTREAM_URL="https://github.com/garmrhound/garmr"
QUICKSTART=(
  "git clone $UPSTREAM_URL && cd garmr"
  "docker build -t garmr ."
  "docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr"
)
GATEWAY="http://127.0.0.1:8080"
CONFIG_IN_CONTAINER="/etc/garmr/first-run.toml"

# check_readme FILE: every QUICKSTART line is a whole line of FILE.
check_readme() {
  local line
  for line in "${QUICKSTART[@]}"; do
    if ! grep -Fqx -- "$line" "$1"; then
      echo "FAIL: $1's quickstart no longer has the line '$line': keep QUICKSTART equal to it" >&2
      return 1
    fi
  done
}

# --check-readme [FILE]: only the README comparison, with no Docker, clone
# or network (FILE defaults to this checkout's README.md). CI's docs-scans
# job runs it, so a README-only change, which skips the First run job, is
# still held to the tested quickstart. scripts/first-run-test.sh tests it.
if [[ "${1:-}" == --check-readme ]]; then
  readme="${2:-$(git -C "$(dirname "$0")" rev-parse --show-toplevel)/README.md}"
  check_readme "$readme"
  echo "README quickstart matches QUICKSTART"
  exit 0
fi

for tool in git docker python3 curl; do
  command -v "$tool" >/dev/null || { echo "FAIL: $tool is needed" >&2; exit 1; }
done

if [[ -n "${1:-}" && -d "$1" ]]; then
  source="$(cd "$1" && pwd)"  # resolved before the cd into the scratch directory
else
  source="${1:-file://$(git -C "$(dirname "$0")" rev-parse --show-toplevel)}"
fi
work="$(mktemp -d)"
container="garmr-first-run-$$"
stub_pid=""
logs_pid=""

stop() { # $1 = pid
  [[ -n "$1" ]] || return 0
  kill -TERM "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}

cleanup() {
  local status=$?
  docker rm -f "$container" >/dev/null 2>&1 || true
  stop "$logs_pid"
  stop "$stub_pid"
  cd /
  rm -rf -- "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  echo "FAIL: $*" >&2
  if [[ -s "$work/stderr" || -s "$work/stdout" ]]; then
    echo "--- the gateway's output (any key redacted) ---" >&2
    cat "$work/stderr" "$work/stdout" 2>/dev/null \
      | sed 's/sk-garmr-[0-9a-f]\{64\}/sk-garmr-<redacted>/g' >&2
  fi
  exit 1
}

commands=0
step() { # $1 = the command to run, from QUICKSTART
  commands=$((commands + 1))
  echo "+ $1" >&2
  eval "$1"
}

# The host address the container reaches as host.docker.internal: Docker
# Desktop forwards it to the host's loopback; on Linux it is the bridge's
# gateway, so the stub listens there.
stub_host() {
  if [[ -n "${FIRST_RUN_STUB_HOST:-}" ]]; then
    echo "$FIRST_RUN_STUB_HOST"
  elif [[ "$(uname -s)" == Darwin ]]; then
    echo 127.0.0.1
  else
    docker network inspect bridge --format '{{(index .IPAM.Config 0).Gateway}}'
  fi
}

start_stub() { # sets stub_pid and stub_port
  : >"$work/stub.out"
  python3 scripts/stub-upstream.py --host "$(stub_host)" --port 0 >"$work/stub.out" &
  stub_pid=$!
  local tries=0
  stub_port=""
  while [[ -z "$stub_port" ]]; do
    stub_port="$(sed -n 's/^stub-upstream listening on .*:\([0-9][0-9]*\)$/\1/p' "$work/stub.out")"
    tries=$((tries + 1))
    [[ $tries -le 50 ]] || fail "the stub did not start"
    [[ -n "$stub_port" ]] || sleep 0.1
  done
}

write_config() {
  cat >"$work/first-run.toml" <<EOF
# scripts/first-run.sh: the anthropic provider, pointed at the stub.
[server]
listen_addr = "127.0.0.1:8080"

[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "http://host.docker.internal:$stub_port"
api_key_env = "ANTHROPIC_API_KEY"
catalog = "anthropic"
allow_cleartext = true
EOF
  chmod 644 "$work/first-run.toml" # read by the image's nonroot user
}

dev_key() {
  sed -n 's/^ *\(sk-garmr-[0-9a-f]\{64\}\) *$/\1/p' "$work/stderr"
}

wait_ready() { # ready, and the dev key read from stderr
  local deadline=$((SECONDS + READY_SECONDS))
  until curl -fsS -o /dev/null "$GATEWAY/readyz" 2>/dev/null && [[ -n "$(dev_key)" ]]; do
    [[ $SECONDS -lt $deadline ]] || fail "not ready, or no dev key on stderr, after ${READY_SECONDS}s"
    docker inspect "$container" >/dev/null 2>&1 || fail "the container stopped"
    sleep 1
  done
}

export ANTHROPIC_API_KEY="dummy-first-run-key"
cd "$work"
started=$SECONDS

# 1. Clone, into ./garmr whatever SOURCE is called.
clone="${QUICKSTART[0]}"
rest="${clone#"git clone $UPSTREAM_URL"}"
[[ "$rest" != "$clone" ]] || fail "the clone line no longer starts with git clone $UPSTREAM_URL"
step "git clone $(printf '%q' "$source") garmr$rest"
check_readme README.md || fail "README.md and QUICKSTART differ"
start_stub

# 2. Build, timed on its own.
build_started=$SECONDS
step "${QUICKSTART[1]}"
build_seconds=$((SECONDS - build_started))

# 3. Run, detached, with the stub's config mounted.
write_config
run="${QUICKSTART[2]}"
rest="${run#docker run}"
[[ "$rest" != "$run" ]] || fail "the run line no longer starts with docker run"
harness="-d --name $container --add-host host.docker.internal:host-gateway"
harness+=" -v $(printf '%q' "$work/first-run.toml"):$CONFIG_IN_CONTAINER:ro"
harness+=" -e GARMR_CONFIG=$CONFIG_IN_CONTAINER -e GARMR_ALLOW_EPHEMERAL=1"
step "docker run $harness$rest" >/dev/null
docker logs -f "$container" >"$work/stdout" 2>"$work/stderr" &
logs_pid=$!
wait_ready

# The request, with the dev key from the container's stderr.
printf 'x-api-key: %s\n' "$(dev_key)" >"$work/key-header"
status="$(curl -sS -o "$work/body" -D "$work/headers" -w '%{http_code}' \
  "$GATEWAY/v1/messages" \
  -H "@$work/key-header" \
  -H "anthropic-version: 2023-06-01" \
  -H "content-type: application/json" \
  -d '{"model": "claude-haiku-5-5", "max_tokens": 16,
       "messages": [{"role": "user", "content": "Hello"}]}')"
[[ "$status" == 200 ]] || fail "the request got $status: $(cat "$work/body")"
grep -qi '^x-garmr-store: ephemeral' "$work/headers" || fail "no x-garmr-store: ephemeral header"
cost="$(sed -n 's/^x-garmr-cost-usd: *\([0-9.]*\).*$/\1/p' "$work/headers")"

elapsed=$((SECONDS - started - build_seconds))
echo "first-run: 200 from the stub through Garmr, cost \$${cost:-?}"
echo "first-run: image build ${build_seconds}s (not counted)"
echo "first-run: $commands commands (at most $MAX_COMMANDS), ${elapsed}s without the build (at most ${MAX_SECONDS}s)"
[[ $commands -le $MAX_COMMANDS ]] || fail "the quickstart takes $commands commands"
[[ $elapsed -le $MAX_SECONDS ]] || fail "the quickstart took ${elapsed}s"
echo "first-run: ok"
