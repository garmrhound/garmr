#!/usr/bin/env bash
# Tests scripts/first-run.sh --check-readme (the README comparison alone,
# which CI's docs-scans job runs) against README files written to a
# temporary directory, removed on exit, and against this checkout's README.
# Needs no Docker or network. Runs under macOS's bash 3.2.
#
#   scripts/first-run-test.sh
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/first-run.sh"
readme="$(cd "$(dirname "$0")/.." && pwd)/README.md"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
failures=0

lines=(
  "git clone https://github.com/garmrhound/garmr && cd garmr"
  "docker build -t garmr ."
  "docker run --rm -p 127.0.0.1:8080:8080 -e ANTHROPIC_API_KEY garmr"
)

# expect <name> <want: pass|fail> <file>
expect() {
  local name="$1" want="$2" file="$3" got=pass
  "$script" --check-readme "$file" > /dev/null 2>&1 || got=fail
  if [ "$got" = "$want" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: expected $want, got $got"
    failures=$((failures + 1))
  fi
}

{ echo "# Title"; echo '```sh'; printf '%s\n' "${lines[@]}"; echo '```'; } > "$work/same.md"
expect "a README with every quickstart line passes" pass "$work/same.md"

{ printf '%s\n' "${lines[0]}" "${lines[2]}"; } > "$work/missing.md"
expect "a README missing a line fails" fail "$work/missing.md"

{ printf '%s\n' "${lines[0]}" "docker build -t garmr:latest ." "${lines[2]}"; } > "$work/changed.md"
expect "a README with a changed line fails" fail "$work/changed.md"

{ printf '%s\n' "${lines[0]}" "  ${lines[1]}" "${lines[2]}"; } > "$work/indented.md"
expect "a line must match whole, not inside another" fail "$work/indented.md"

expect "a missing file fails" fail "$work/nope.md"
expect "this checkout's README passes" pass "$readme"

if [ "$failures" -ne 0 ]; then
  echo "$failures failed"
  exit 1
fi
echo "all passed"
