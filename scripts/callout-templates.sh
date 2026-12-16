#!/usr/bin/env bash
# Starts both worked-example callout templates (FastAPI and Hono) on free
# loopback ports with a fresh 32-byte signing secret and runs
# `garmr callout test --secret-env CALLOUT_SIGNING_SECRET` against each.
#
# Usage:
#   scripts/callout-templates.sh [--fastapi-only | --hono-only | --check-files]
#
# Environment:
#   GARMR_BIN  Path to the garmr binary (default: built via `cargo build --bin garmr`)
set -euo pipefail

repo_root="$(cd "$(dirname "$0")/.." && pwd)"
fastapi_dir="$repo_root/examples/callouts/fastapi"
hono_dir="$repo_root/examples/callouts/hono"

mode="all"
while [ "$#" -gt 0 ]; do
  case "$1" in
    --fastapi-only) mode="fastapi"; shift ;;
    --hono-only) mode="hono"; shift ;;
    --check-files) mode="check-files"; shift ;;
    -h|--help)
      sed -n '2,10p' "$0" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "callout-templates.sh: unknown argument '$1'" >&2
      exit 64
      ;;
  esac
done

check_files() {
  local missing=0
  for f in \
    "$fastapi_dir/app.py" \
    "$fastapi_dir/requirements.txt" \
    "$fastapi_dir/README.md" \
    "$hono_dir/package.json" \
    "$hono_dir/package-lock.json" \
    "$hono_dir/server.mjs" \
    "$hono_dir/types.d.ts" \
    "$hono_dir/README.md"; do
    if [ ! -f "$f" ]; then
      echo "missing required template file: $f" >&2
      missing=1
    fi
  done
  if [ "$missing" -ne 0 ]; then
    exit 1
  fi
}

check_files
if [ "$mode" = "check-files" ]; then
  echo "ok: template files present"
  exit 0
fi

garmr_bin="${GARMR_BIN:-}"
if [ -z "$garmr_bin" ]; then
  target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
  garmr_bin="$target_dir/debug/garmr"
  if [ ! -x "$garmr_bin" ]; then
    cargo build --manifest-path "$repo_root/Cargo.toml" --bin garmr
  fi
fi
if [ ! -x "$garmr_bin" ]; then
  echo "callout-templates.sh: garmr binary not executable: $garmr_bin" >&2
  exit 1
fi

work="$(mktemp -d)"
server_pid=""
cleanup() {
  if [ -n "$server_pid" ] && kill -0 "$server_pid" 2>/dev/null; then
    kill "$server_pid" 2>/dev/null || true
    wait "$server_pid" 2>/dev/null || true
  fi
  rm -rf "$work"
}
trap cleanup EXIT

free_port() {
  python3 -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1]); s.close()'
}

wait_for_port() {
  local port="$1" log="$2"
  for _ in $(seq 1 60); do
    if python3 -c "import socket, sys; s = socket.socket(); s.settimeout(0.2); s.connect(('127.0.0.1', $port)); s.close()" 2>/dev/null; then
      return 0
    fi
    if ! kill -0 "$server_pid" 2>/dev/null; then
      echo "server exited early; log:" >&2
      cat "$log" >&2
      return 1
    fi
    sleep 0.25
  done
  echo "server did not open port $port in time; log:" >&2
  cat "$log" >&2
  return 1
}

fresh_secret() {
  python3 -c 'import secrets; print(secrets.token_hex(32))'
}

run_fastapi() {
  echo "=== FastAPI template ==="
  python3 -m venv "$work/venv"
  "$work/venv/bin/pip" install --quiet --disable-pip-version-check --require-hashes -r "$fastapi_dir/requirements.txt"
  local port secret
  port="$(free_port)"
  secret="$(fresh_secret)"
  (
    cd "$fastapi_dir"
    CALLOUT_SIGNING_SECRET="$secret" \
      "$work/venv/bin/uvicorn" app:app --host 127.0.0.1 --port "$port" --log-level warning
  ) >"$work/fastapi.log" 2>&1 &
  server_pid=$!
  wait_for_port "$port" "$work/fastapi.log"
  CALLOUT_SIGNING_SECRET="$secret" \
    NO_PROXY=127.0.0.1,localhost HTTP_PROXY= HTTPS_PROXY= http_proxy= https_proxy= \
    "$garmr_bin" callout test "http://127.0.0.1:${port}/v1/check" --secret-env CALLOUT_SIGNING_SECRET
  kill "$server_pid" 2>/dev/null || true
  wait "$server_pid" 2>/dev/null || true
  server_pid=""
}

run_hono() {
  echo "=== Hono template ==="
  mkdir -p "$work/hono"
  cp "$hono_dir/package.json" "$hono_dir/package-lock.json" "$hono_dir/server.mjs" "$hono_dir/types.d.ts" "$work/hono/"
  npm ci --silent --no-audit --no-fund --prefix "$work/hono"
  local port secret
  port="$(free_port)"
  secret="$(fresh_secret)"
  (
    cd "$work/hono"
    HOST=127.0.0.1 PORT="$port" CALLOUT_SIGNING_SECRET="$secret" node server.mjs
  ) >"$work/hono.log" 2>&1 &
  server_pid=$!
  wait_for_port "$port" "$work/hono.log"
  CALLOUT_SIGNING_SECRET="$secret" \
    NO_PROXY=127.0.0.1,localhost HTTP_PROXY= HTTPS_PROXY= http_proxy= https_proxy= \
    "$garmr_bin" callout test "http://127.0.0.1:${port}/v1/check" --secret-env CALLOUT_SIGNING_SECRET
  kill "$server_pid" 2>/dev/null || true
  wait "$server_pid" 2>/dev/null || true
  server_pid=""
}

if [ "$mode" = "all" ] || [ "$mode" = "fastapi" ]; then
  run_fastapi
fi
if [ "$mode" = "all" ] || [ "$mode" = "hono" ]; then
  run_hono
fi
echo "PASS: callout templates passed garmr callout test"
