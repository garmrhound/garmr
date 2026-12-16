#!/usr/bin/env bash
# Offline self-test for scripts/callout-templates.sh (syntax, CLI flags,
# required template files, and missing-binary refusal). Needs no network.
#
#   scripts/callout-templates-test.sh
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/callout-templates.sh"
failures=0

check() {
  local name="$1" want="$2"
  shift 2
  local got=pass
  "$@" >/dev/null 2>&1 || got=fail
  if [ "$got" = "$want" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: expected $want, got $got"
    failures=$((failures + 1))
  fi
}

check "script syntax is valid bash" pass bash -n "$script"
check "--help exits 0" pass "$script" --help
check "--check-files passes on this checkout" pass "$script" --check-files
check "unknown flag fails" fail "$script" --nope
check "non-executable GARMR_BIN fails" fail env GARMR_BIN=/nonexistent/garmr "$script" --fastapi-only

if [ "$failures" -ne 0 ]; then
  echo "$failures failed"
  exit 1
fi
echo "all passed"
