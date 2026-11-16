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
#   AUDIT_OUT          results.jsonl, truth files, logs           [target/audit/<time>]
#   AUDIT_DOC          the doc whose results block is rewritten   [docs/audit.md]
#                      (set it empty to leave the doc alone; a run that sets
#                      any setting above leaves it alone unless AUDIT_DOC is set)
#   AUDIT_PREVIOUS     an earlier results.jsonl this run must agree with
#
# Exit 0 if every acceptance criterion was met, 2 if one was not, 1 on any
# failure. SIGINT, SIGTERM and SIGHUP stop the audit cleanly: the gateway and
# stub are stopped and the throwaway database dropped before it exits.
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

# A partial or resized run must not replace the published results: the doc
# is rewritten by default only when no workload setting is given.
if [[ -z "${AUDIT_DOC+set}" ]]; then
  for name in AUDIT_SCENARIOS AUDIT_STRATEGIES AUDIT_FORMATS AUDIT_BURST AUDIT_STEADY \
    AUDIT_CONCURRENCY AUDIT_MEMBERS; do
    if [[ -n "${!name:-}" ]]; then DOC=""; fi
  done
  if [[ -z "$DOC" ]]; then
    echo "== a partial run: docs/audit.md is left alone (AUDIT_DOC=docs/audit.md writes it)" >&2
  fi
fi

# Inputs are checked now, not after a run of several minutes.
if [[ -n "$DOC" ]]; then
  [[ -f "$DOC" ]] || fail "AUDIT_DOC: no such file: $DOC"
  for marker in '<!-- audit:results:start -->' '<!-- audit:results:end -->'; do
    [[ "$(grep -c -F -- "$marker" "$DOC" || true)" == 1 ]] || fail "$DOC needs one $marker line"
  done
fi
if [[ -n "${AUDIT_PREVIOUS:-}" ]]; then
  [[ -f "$AUDIT_PREVIOUS" ]] || fail "AUDIT_PREVIOUS: no such file: $AUDIT_PREVIOUS"
  python3 -I scripts/audit/audit.py compare "$AUDIT_PREVIOUS" "$AUDIT_PREVIOUS" >/dev/null \
    || fail "AUDIT_PREVIOUS is not a results file of this audit: $AUDIT_PREVIOUS"
fi

mkdir -p "$OUT"
echo "== building garmr (release)"
if ! cargo build --release --locked --bin garmr >"$OUT/build.log" 2>&1; then
  tail -n 30 "$OUT/build.log" >&2
  fail "cargo build --release failed (the whole log: $OUT/build.log)"
fi

# The audit runs in the background so a signal to this script reaches it:
# it then stops the gateway and stub and drops its database before exiting.
# (A background job ignores Ctrl-C; the trap passes it on as SIGTERM.)
echo "== auditing (results in $OUT)"
python3 -I scripts/audit/audit.py run --garmr "$(pwd)/target/release/garmr" --out "$OUT" \
  --scenarios "${SCENARIOS// /,}" --strategies "${STRATEGIES// /,}" \
  --formats "${FORMATS// /,}" --burst "${AUDIT_BURST:-200}" \
  --steady "${AUDIT_STEADY:-1000}" --concurrency "${AUDIT_CONCURRENCY:-16}" \
  --members "${AUDIT_MEMBERS:-10}" &
audit_pid=$!
trap 'kill -TERM "$audit_pid" 2>/dev/null || true' TERM INT HUP
run_status=0
wait "$audit_pid" || run_status=$?
# A trapped signal ends `wait` early: wait again while the audit cleans up.
while kill -0 "$audit_pid" 2>/dev/null; do
  run_status=0
  wait "$audit_pid" || run_status=$?
done
trap - TERM INT HUP
[[ "$run_status" -eq 0 ]] || fail "the audit run failed (status $run_status; see $OUT)"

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
