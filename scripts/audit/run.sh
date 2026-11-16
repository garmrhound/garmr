#!/usr/bin/env bash
# The gateway audit, part one (docs/audit.md): how far spend goes past a cap
# under a burst, and how close Garmr's recorded cost is to the true cost,
# with Garmr in front of scripts/stub-upstream.py's usage scenarios. No real
# provider, no real key, no cost.
#
#   scripts/audit/run.sh                  # every scenario, strict and loose, both formats
#   AUDIT_SCENARIOS=cache-heavy AUDIT_DOC= scripts/audit/run.sh
#
# Needs python3 3.11 or later (tomllib), psql and cargo, and the compose
# Postgres (or any Postgres whose user may create databases) at
# DATABASE_URL (default: the one in .cargo/config.toml). Each scenario and
# strategy gets a throwaway database (garmr_audit_<scenario>_<strategy>_<pid>),
# dropped afterwards.
#
# Settings (environment):
#   AUDIT_SCENARIOS    cache-heavy reasoning over-estimate no-final-usage
#   AUDIT_STRATEGIES   the org's enforcement: strict and/or loose [strict loose]
#   AUDIT_FORMATS      messages and/or chat                       [messages chat]
#   AUDIT_BURST        requests at once against the $1.00 cap     [200]
#   AUDIT_STEADY       requests in the steady load                [1000]
#   AUDIT_CONCURRENCY  the steady load's requests at a time       [16]
#   AUDIT_MEMBERS      members sharing the steady load            [10]
#   AUDIT_OUT          results.jsonl, truth files, gateway logs   [target/audit/<time>]
#   AUDIT_DOC          the doc whose results block is rewritten   [docs/audit.md]
#                      (set it empty to leave the doc alone)
#   AUDIT_PREVIOUS     an earlier results.jsonl this run must agree with
#
# Exit 0 if every acceptance criterion was met, 2 if one was not, 1 on any
# failure.
set -euo pipefail
umask 077

cd "$(dirname "$0")/../.."

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

for tool in python3 psql cargo; do
  command -v "$tool" >/dev/null || fail "$tool is needed"
done
python3 -I -c 'import sys; sys.exit(sys.version_info < (3, 11))' \
  || fail "python3 3.11 or later is needed (for tomllib)"

DATABASE_URL="${DATABASE_URL:-postgres://garmr:garmr-dev-only@127.0.0.1:5432/garmr}"
export DATABASE_URL
SCENARIOS="${AUDIT_SCENARIOS:-cache-heavy reasoning over-estimate no-final-usage}"
STRATEGIES="${AUDIT_STRATEGIES:-strict loose}"
FORMATS="${AUDIT_FORMATS:-messages chat}"
OUT="${AUDIT_OUT:-target/audit/$(date +%Y%m%dT%H%M%S)}"
DOC="${AUDIT_DOC-docs/audit.md}"

# psql against DATABASE_URL with the password in PGPASSWORD, not in argv,
# as scripts/bench/run.sh does.
psql_admin() {
  local url="$DATABASE_URL"
  if [[ "$url" =~ ^(postgres(ql)?://[^:/@]+):([^@]*)@(.*)$ ]]; then
    PGPASSWORD="${BASH_REMATCH[3]}" psql -X -q "${BASH_REMATCH[1]}@${BASH_REMATCH[4]}" "$@"
  else
    psql -X -q "$url" "$@"
  fi
}

psql_admin -c 'SELECT 1' >/dev/null 2>&1 \
  || fail "no Postgres at DATABASE_URL (docker compose up -d --wait postgres)"

echo "== building garmr (release)"
cargo build --release --locked --bin garmr >/dev/null 2>&1 || fail "cargo build --release failed"

echo "== auditing (results in $OUT)"
python3 -I scripts/audit/audit.py run --garmr "$(pwd)/target/release/garmr" --out "$OUT" \
  --scenarios "${SCENARIOS// /,}" --strategies "${STRATEGIES// /,}" \
  --formats "${FORMATS// /,}" --burst "${AUDIT_BURST:-200}" \
  --steady "${AUDIT_STEADY:-1000}" --concurrency "${AUDIT_CONCURRENCY:-16}" \
  --members "${AUDIT_MEMBERS:-10}" || fail "the audit run failed (see $OUT)"

report_args=("$OUT/results.jsonl")
if [[ -n "$DOC" ]]; then report_args+=(--doc "$DOC"); fi
if [[ -n "${AUDIT_PREVIOUS:-}" ]]; then report_args+=(--previous "$AUDIT_PREVIOUS"); fi
status=0
python3 -I scripts/audit/audit.py report "${report_args[@]}" || status=$?
if [[ "$status" -eq 0 ]]; then
  echo "== every acceptance criterion met" >&2
elif [[ "$status" -eq 2 ]]; then
  echo "== a criterion was NOT met: see the tables (a gap to report, then fix)" >&2
fi
exit "$status"
