#!/usr/bin/env bash
# The README's "Try it without a key" block, run as the README writes it:
# the `garmr` image against scripts/stub-upstream.py, then one request with
# the dev key Garmr prints to stderr, expecting 200 with the cost and
# budget headers.
#
#   scripts/readme-stub.sh                         # runs the block (needs the image)
#   scripts/readme-stub.sh --check-readme [FILE]   # only checks the README
#
# BLOCK below is the README's block, line for line; --check-readme fails
# when they differ, so a README-only change (which skips CI's First run
# job, where this runs) is still held to the tested block. The run uses
# BLOCK, never text read from the README.
#
# The block runs as written, in a scratch directory holding a copy of the
# stub, with one change, the one its own comment asks for on Linux: the
# stub listens on the Docker bridge's gateway (`--host ...`). On macOS it
# runs unchanged. Nothing else is added: no name, no -d, no extra flags.
#
# It needs the image `garmr` already built (CI's First run job builds it
# just before, through the quickstart's `docker build -t garmr .`), docker,
# python3 and curl, and ports 8080 and 8099 free on the host. The
# container, the stub and the scratch directory are removed on every exit.
# Locally it tests whatever image is tagged `garmr`, so rebuild it first;
# CI's runner starts with none. scripts/readme-stub-test.sh tests
# --check-readme.
set -euo pipefail
umask 077

READY_SECONDS=60
GATEWAY="http://127.0.0.1:8080"
HEADING="### Try it without a key"
STUB_LINE='python3 scripts/stub-upstream.py --port 8099 &'
# shellcheck disable=SC2016 # literal text, expanded by the block's own shell
LINUX_STUB_LINE='python3 scripts/stub-upstream.py --port 8099 --host "$(docker network inspect bridge --format '"'"'{{(index .IPAM.Config 0).Gateway}}'"'"')" &'

BLOCK="$(cat <<'BLOCK_END'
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
BLOCK_END
)"

# readme_block FILE: the first ```sh block after HEADING, without its fences.
readme_block() {
  awk -v heading="$HEADING" '
    $0 == heading { found = 1; next }
    found && !inside && $0 == "```sh" { inside = 1; next }
    inside && $0 == "```" { exit }
    inside { print }
  ' "$1"
}

check_readme() { # FILE
  [[ -f "$1" ]] || { echo "FAIL: no file $1" >&2; return 1; }
  local found
  found="$(readme_block "$1")"
  if [[ "$found" != "$BLOCK" ]]; then
    echo "FAIL: $1's '$HEADING' block differs from BLOCK in scripts/readme-stub.sh: keep them equal" >&2
    diff <(printf '%s\n' "$BLOCK") <(printf '%s\n' "$found") >&2 || true
    return 1
  fi
}

root="$(git -C "$(dirname "$0")" rev-parse --show-toplevel)"

if [[ "${1:-}" == --check-readme ]]; then
  check_readme "${2:-$root/README.md}"
  echo "README '$HEADING' block matches BLOCK"
  exit 0
fi

for tool in docker python3 curl; do
  command -v "$tool" >/dev/null || { echo "FAIL: $tool is needed" >&2; exit 1; }
done
docker image inspect garmr >/dev/null 2>&1 || { echo "FAIL: no image garmr: build it first (docker build -t garmr .)" >&2; exit 1; }
check_readme "$root/README.md"

script="$BLOCK"
if [[ "$(uname -s)" != Darwin ]]; then
  [[ "$script" == *"$STUB_LINE"* ]] || { echo "FAIL: BLOCK has no line '$STUB_LINE'" >&2; exit 1; }
  script="${script/"$STUB_LINE"/"$LINUX_STUB_LINE"}"
fi

containers() { docker ps -q --filter ancestor=garmr --filter publish=8080; }

# Before the cleanup trap, so a refusal here never removes a container this
# run didn't start; after it, any garmr container on 8080 is this run's.
if [[ -n "$(containers)" ]]; then
  echo "FAIL: a garmr container already publishes port 8080" >&2
  exit 1
fi

work="$(mktemp -d)"
mkdir "$work/scripts"
cp "$root/scripts/stub-upstream.py" "$work/scripts/"
printf '%s\n' "$script" >"$work/block.sh"
block_pid=""

cleanup() {
  local status=$?
  local ids
  if [[ -n "$block_pid" ]]; then
    kill -TERM -- "-$block_pid" 2>/dev/null || true # the block's process group: the stub too
    wait "$block_pid" 2>/dev/null || true
  fi
  ids="$(containers 2>/dev/null || true)"
  # shellcheck disable=SC2086 # one container ID per word
  [[ -z "$ids" ]] || docker rm -f $ids >/dev/null 2>&1 || true
  cd /
  rm -rf -- "$work"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  echo "FAIL: $*" >&2
  echo "--- the block's output (any key redacted) ---" >&2
  cat "$work/stderr" "$work/stdout" 2>/dev/null \
    | sed 's/sk-garmr-[0-9a-f]\{64\}/sk-garmr-<redacted>/g' >&2
  exit 1
}

dev_key() {
  sed -n 's/^ *\(sk-garmr-[0-9a-f]\{64\}\) *$/\1/p' "$work/stderr"
}

# Job control gives the block a process group of its own, so cleanup stops
# the backgrounded stub with it.
cd "$work"
set -m
bash block.sh </dev/null >"$work/stdout" 2>"$work/stderr" &
block_pid=$!
set +m

deadline=$((SECONDS + READY_SECONDS))
until curl -fsS -o /dev/null "$GATEWAY/readyz" 2>/dev/null && [[ -n "$(dev_key)" ]] \
  && grep -q '^stub-upstream listening on ' "$work/stdout"; do
  [[ $SECONDS -lt $deadline ]] || fail "not ready, or no dev key on stderr, after ${READY_SECONDS}s"
  kill -0 "$block_pid" 2>/dev/null || fail "the block exited"
  sleep 1
done

printf 'x-api-key: %s\n' "$(dev_key)" >"$work/key-header"
status="$(curl -sS -o "$work/body" -D "$work/headers" -w '%{http_code}' \
  "$GATEWAY/v1/messages" \
  -H "@$work/key-header" \
  -H "anthropic-version: 2023-06-01" \
  -H "content-type: application/json" \
  -d '{"model": "claude-haiku-5-5", "max_tokens": 16,
       "messages": [{"role": "user", "content": "Hello"}]}')"
[[ "$status" == 200 ]] || fail "the request got $status: $(cat "$work/body")"
for header in x-garmr-cost-usd x-garmr-cost-basis x-garmr-budget-remaining-usd x-garmr-store; do
  grep -qi "^$header:" "$work/headers" || fail "no $header header"
done
cost="$(sed -n 's/^x-garmr-cost-usd: *\([0-9.]*\).*$/\1/p' "$work/headers")"
remaining="$(sed -n 's/^x-garmr-budget-remaining-usd: *\([0-9.]*\).*$/\1/p' "$work/headers")"
echo "readme-stub: 200 from the stub through Garmr, cost \$${cost:-?}, budget left \$${remaining:-?}"
echo "readme-stub: ok"
