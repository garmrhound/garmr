#!/usr/bin/env bash
# The fresh-clone check: the README's quickstart, run as written from a
# fresh clone, then one request with the dev key Garmr prints to stderr.
# With --release or --release-binary, the README's release forms instead:
# the published image or the static binary, the same request.
#
#   scripts/first-run.sh            # clones this checkout's HEAD (file://)
#   scripts/first-run.sh SOURCE     # clones SOURCE, a path or URL
#   scripts/first-run.sh --release          # the release image, no login
#   scripts/first-run.sh --release-binary   # the x86_64 Linux binary
#   scripts/first-run.sh --check-readme [FILE]   # only checks the README
#
# The quickstart from source (keep these three lines equal to the README's):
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
# The release forms (RELEASE_IMAGE and RELEASE_BINARY below, also kept
# equal to the README's lines) need no clone and no build. --release pulls
# the image with an empty Docker config, so no registry login is used, and
# fails if the registry refuses it; then runs the README's line with the
# same additions as above. --release-binary runs the README's download,
# check and chmod lines as written, then the binary with the config in the
# environment, the stub on loopback. The README's release tag moves with
# each release (the note at the top of .github/workflows/release.yml);
# keep these lines equal to it.
#
# It fails over MAX_COMMANDS quickstart commands (MAX_BINARY_COMMANDS for
# the binary form, whose download and check are lines of their own) or
# MAX_SECONDS from clone (or pull, or download) to answer; the image build (which tags `garmr`, as the quickstart does)
# is timed and reported separately, since its caching varies. Needs git,
# docker, python3 and curl, and port 8080 free on 127.0.0.1. The container,
# the stub and the clone are removed on every exit.
set -euo pipefail
umask 077

MAX_COMMANDS=3
MAX_BINARY_COMMANDS=5
MAX_SECONDS=300
READY_SECONDS=60
UPSTREAM_URL="https://github.com/garmrhound/garmr"
QUICKSTART=(
  "git clone $UPSTREAM_URL && cd garmr"
  "docker build -t garmr ."
  "docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr"
)
RELEASE_IMAGE=(
  "docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY ghcr.io/garmrhound/garmr:0.1.0"
)
RELEASE_BINARY=(
  "curl -fLO https://github.com/garmrhound/garmr/releases/download/v0.1.0/garmr-0.1.0-x86_64-unknown-linux-musl"
  "curl -fLO https://github.com/garmrhound/garmr/releases/download/v0.1.0/SHA256SUMS"
  "sha256sum --check --ignore-missing SHA256SUMS"
  "chmod +x garmr-0.1.0-x86_64-unknown-linux-musl"
  "./garmr-0.1.0-x86_64-unknown-linux-musl"
)
GATEWAY="http://127.0.0.1:8080"
CONFIG_IN_CONTAINER="/etc/garmr/first-run.toml"

# check_readme FILE: every QUICKSTART, RELEASE_IMAGE and RELEASE_BINARY
# line is a whole line of FILE.
check_readme() {
  local line
  for line in "${QUICKSTART[@]}" "${RELEASE_IMAGE[@]}" "${RELEASE_BINARY[@]}"; do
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
  echo "README quickstart matches QUICKSTART, RELEASE_IMAGE and RELEASE_BINARY"
  exit 0
fi

mode=source
flag="${1:-}"
case "$flag" in
  --release) mode=image; shift ;;
  --release-binary) mode=binary; shift ;;
esac
[[ "$mode" == source || -z "${1:-}" ]] || { echo "FAIL: $flag takes no argument" >&2; exit 64; }

case "$mode" in
  source) tools="git docker python3 curl" ;;
  image) tools="docker python3 curl" ;;
  binary) tools="python3 curl sha256sum" ;;
esac
for tool in $tools; do
  command -v "$tool" >/dev/null || { echo "FAIL: $tool is needed" >&2; exit 1; }
done
if [[ "$mode" == binary && "$(uname -s)-$(uname -m)" != Linux-x86_64 ]]; then
  echo "FAIL: --release-binary runs the x86_64 Linux binary: run it on x86_64 Linux" >&2
  exit 1
fi
scripts="$(cd "$(dirname "$0")" && pwd)"

if [[ "$mode" != source ]]; then
  source=""
elif [[ -n "${1:-}" && -d "$1" ]]; then
  source="$(cd "$1" && pwd)"  # resolved before the cd into the scratch directory
else
  source="${1:-file://$(git -C "$(dirname "$0")" rev-parse --show-toplevel)}"
fi
work="$(mktemp -d)"
container="garmr-first-run-$$"
stub_pid=""
logs_pid=""
gateway_pid=""

stop() { # $1 = pid
  [[ -n "$1" ]] || return 0
  kill -TERM "$1" 2>/dev/null || true
  wait "$1" 2>/dev/null || true
}

cleanup() {
  local status=$?
  if [[ "$mode" != binary ]]; then
    docker rm -f "$container" >/dev/null 2>&1 || true
  fi
  stop "$gateway_pid"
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
  if [[ "$mode" == binary ]]; then
    echo 127.0.0.1
  elif [[ -n "${FIRST_RUN_STUB_HOST:-}" ]]; then
    echo "$FIRST_RUN_STUB_HOST"
  elif [[ "$(uname -s)" == Darwin ]]; then
    echo 127.0.0.1
  else
    docker network inspect bridge --format '{{(index .IPAM.Config 0).Gateway}}'
  fi
}

start_stub() { # sets stub_pid and stub_port
  : >"$work/stub.out"
  # From the clone in the source form, else from this checkout.
  local stub=scripts/stub-upstream.py
  [[ "$mode" == source ]] || stub="$scripts/stub-upstream.py"
  python3 "$stub" --host "$(stub_host)" --port 0 >"$work/stub.out" &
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
  local host=host.docker.internal
  [[ "$mode" != binary ]] || host=127.0.0.1
  cat >"$work/first-run.toml" <<EOF
# scripts/first-run.sh: the anthropic provider, pointed at the stub.
[server]
listen_addr = "127.0.0.1:8080"

[[providers]]
slug = "anthropic"
format = "anthropic_messages"
base_url = "http://$host:$stub_port"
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
    if [[ "$mode" == binary ]]; then
      kill -0 "$gateway_pid" 2>/dev/null || fail "the binary stopped"
    else
      docker inspect "$container" >/dev/null 2>&1 || fail "the container stopped"
    fi
    sleep 1
  done
}

export ANTHROPIC_API_KEY="dummy-first-run-key"
cd "$work"
started=$SECONDS
build_seconds=0
max_commands=$MAX_COMMANDS
run_harness() { # $1 = the README's docker run line: run it detached, with the stub's config
  local run="$1" rest harness
  rest="${run#docker run}"
  [[ "$rest" != "$run" ]] || fail "the run line no longer starts with docker run"
  harness="-d --name $container --add-host host.docker.internal:host-gateway"
  harness+=" -v $(printf '%q' "$work/first-run.toml"):$CONFIG_IN_CONTAINER:ro"
  harness+=" -e GARMR_CONFIG=$CONFIG_IN_CONTAINER -e GARMR_ALLOW_EPHEMERAL=1"
  step "docker run $harness$rest" >/dev/null
  docker logs -f "$container" >"$work/stdout" 2>"$work/stderr" &
  logs_pid=$!
}

case "$mode" in
  source)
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
    run_harness "${QUICKSTART[2]}"
    ;;
  image)
    # The pull first, with an empty Docker config, so a registry login on
    # this machine can't make a private image look public. Not a README
    # line (its docker run pulls), so not counted, but inside the time.
    # The whole form runs under it, pinned to the daemon the current Docker
    # context names (an empty config forgets the context), so the run
    # can't pull again with credentials either.
    image="${RELEASE_IMAGE[0]##* }"
    if [[ -z "${DOCKER_HOST:-}" ]]; then
      DOCKER_HOST="$(docker context inspect --format '{{.Endpoints.docker.Host}}')"
      export DOCKER_HOST
    fi
    mkdir -m 700 "$work/docker-config"
    export DOCKER_CONFIG="$work/docker-config"
    docker pull --quiet "$image" >/dev/null \
      || fail "docker pull $image with no login failed: is the package public?"
    start_stub
    write_config
    run_harness "${RELEASE_IMAGE[0]}"
    ;;
  binary)
    max_commands=$MAX_BINARY_COMMANDS
    for line in "${RELEASE_BINARY[@]:0:${#RELEASE_BINARY[@]}-1}"; do
      step "$line" >/dev/null
    done
    start_stub
    write_config
    run="${RELEASE_BINARY[${#RELEASE_BINARY[@]}-1]}"
    step "GARMR_CONFIG=$(printf '%q' "$work/first-run.toml") GARMR_ALLOW_EPHEMERAL=1 $run >$(printf '%q' "$work/stdout") 2>$(printf '%q' "$work/stderr") &"
    gateway_pid=$!
    ;;
esac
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
echo "first-run ($mode): 200 from the stub through Garmr, cost \$${cost:-?}"
[[ "$mode" != source ]] || echo "first-run: image build ${build_seconds}s (not counted)"
echo "first-run ($mode): $commands commands (at most $max_commands), ${elapsed}s without the build (at most ${MAX_SECONDS}s)"
[[ $commands -le $max_commands ]] || fail "the quickstart takes $commands commands"
[[ $elapsed -le $MAX_SECONDS ]] || fail "the quickstart took ${elapsed}s"
echo "first-run: ok"
