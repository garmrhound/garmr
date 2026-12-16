#!/usr/bin/env bash
# Renders every ```mermaid block in the docs with Mermaid's own CLI and
# fails on the first that doesn't parse. Catches broken syntax, not a
# diagram that renders but is wrong: read those against the code.
#
#   scripts/check-diagrams.sh            # check README.md and docs/**/*.md (not docs/adr/ or docs/benchmarks/runs/)
#   KEEP_SVG=dir scripts/check-diagrams.sh   # also keep the rendered SVGs
#
# Needs Node (npx). The first run downloads mermaid-cli and a headless
# Chromium (about 150 MB) into npm's cache.
set -euo pipefail
umask 077

MERMAID_CLI="@mermaid-js/mermaid-cli@11.17.0"   # pinned; bump deliberately

command -v npx >/dev/null || { echo "FAIL: npx (Node) is needed" >&2; exit 1; }
cd "$(dirname "$0")/.."

work="$(mktemp -d)"
trap 'rm -r -- "$work"' EXIT
out="${KEEP_SVG:-$work/svg}"
mkdir -p "$out"

# Split each Markdown file's mermaid blocks into numbered .mmd files.
count=0
# Every page in docs/, subfolders included, but the accepted ADRs and the
# benchmark runs' raw notes, which are kept as written.
while IFS= read -r -d '' doc; do
  # The file's path, so pages of one name in two folders don't collide.
  base="$(printf '%s' "${doc%.md}" | tr '/' '_')"
  awk -v dir="$work" -v base="$base" '
    /^```mermaid[[:space:]]*$/ { n++; file = sprintf("%s/%s-%02d.mmd", dir, base, n); inside = 1; next }
    inside && /^```[[:space:]]*$/ { inside = 0; close(file); next }
    inside { print > file }
  ' "$doc"
done < <(find README.md docs -name '*.md' -not -path 'docs/adr/*' -not -path 'docs/benchmarks/runs/*' -print0 | sort -z)

failed=0
for diagram in "$work"/*.mmd; do
  [[ -f "$diagram" ]] || continue
  count=$((count + 1))
  name="$(basename "$diagram" .mmd)"
  if npx --yes "$MERMAID_CLI" --quiet -i "$diagram" -o "$out/$name.svg" >"$work/$name.log" 2>&1; then
    echo "ok: $name"
  else
    failed=$((failed + 1))
    echo "FAIL: $name" >&2
    sed 's/^/    /' "$work/$name.log" | head -20 >&2
  fi
done

[[ "$count" -gt 0 ]] || { echo "FAIL: no mermaid blocks found" >&2; exit 1; }
if [[ "$failed" -gt 0 ]]; then
  echo "FAIL: $failed of $count diagrams don't render" >&2
  exit 1
fi
echo "PASS: all $count diagrams render${KEEP_SVG:+ (SVGs in $KEEP_SVG)}"
