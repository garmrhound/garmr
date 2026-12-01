#!/usr/bin/env bash
# Tests scripts/readme-stub.sh --check-readme (the README comparison alone,
# which CI's docs-scans job runs) against README files written to a
# temporary directory, removed on exit, and against this checkout's README.
# Needs no Docker or network.
#
#   scripts/readme-stub-test.sh
set -euo pipefail

script="$(cd "$(dirname "$0")" && pwd)/readme-stub.sh"
readme="$(cd "$(dirname "$0")/.." && pwd)/README.md"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
failures=0

# expect <name> <want: pass|fail> <file>
expect() {
  local name="$1" want="$2" file="$3" got=pass
  "$script" --check-readme "$file" >/dev/null 2>&1 || got=fail
  if [ "$got" = "$want" ]; then
    echo "ok   $name"
  else
    echo "FAIL $name: expected $want, got $got"
    failures=$((failures + 1))
  fi
}

# The tested block, cut from this checkout's README.
block="$(awk '
  $0 == "### Try it without a key" { found = 1; next }
  found && !inside && $0 == "```sh" { inside = 1; next }
  inside && $0 == "```" { exit }
  inside { print }
' "$readme")"
[ -n "$block" ] || { echo "FAIL no block in $readme"; exit 1; }

# write <file> <block text>: a README with the heading, prose and the block.
write() {
  { echo "# Title"; echo; echo "### Try it without a key"; echo; echo "Some prose."; echo
    echo '```sh'; printf '%s\n' "$2"; echo '```'; echo; echo "## Next"; } >"$1"
}

write "$work/same.md" "$block"
expect "a README with the block passes" pass "$work/same.md"

write "$work/changed.md" "${block/--rm -p/--rm -d -p}"
expect "a README with a changed line fails" fail "$work/changed.md"

write "$work/extra.md" "$block
echo one more line"
expect "a README with an extra line fails" fail "$work/extra.md"

write "$work/short.md" "$(printf '%s\n' "$block" | sed '$d')"
expect "a README missing the last line fails" fail "$work/short.md"

{ echo "# Title"; echo '```sh'; printf '%s\n' "$block"; echo '```'; } >"$work/no-heading.md"
expect "the block must sit under its heading" fail "$work/no-heading.md"

expect "a missing file fails" fail "$work/nope.md"
expect "this checkout's README passes" pass "$readme"

if [ "$failures" -ne 0 ]; then
  echo "$failures failed"
  exit 1
fi
echo "all passed"
