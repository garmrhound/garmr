#!/usr/bin/env bash
# Interleaved pairs of scripts/bench/run.sh on two checkouts, the measurement
# every bench acceptance uses (the 5a plan's Acceptance line; docs/benchmarks.md,
# "Comparing two commits"). Compare the result with scripts/bench/compare.py.
#
#   scripts/bench/pairs.sh BASE_DIR HEAD_DIR PAIRS OUT_DIR
#
# BASE_DIR and HEAD_DIR are two checkouts (worktrees) of Garmr, each at the
# commit to measure; each run builds its own release binary first. PAIRS is
# the number of pairs, fixed before the first run and never raised after a
# result is seen. Odd pairs run base then head, even pairs head then base, and
# the strategies' order flips with them. OUT_DIR gets <side>-NN.jsonl (raw
# lines), <side>-NN.txt (each run's printed table, machine, load averages and
# the garmr version measured) and order.txt (when each run started and ended,
# its exit status, and the load average just before it).
#
# Settings (environment):
#   BENCH_SETTLE_SECS     idle seconds before every run, so one run's tail
#                         does not load the next                           [30]
#   BENCH_SETTLE_LOAD     after the idle time, wait (up to BENCH_SETTLE_SECS
#                         more) until the 1-minute load average is at or below
#                         this; empty to skip                         [cores / 2]
#   BENCH_STRATEGIES      as run.sh's; odd pairs run them in the order given,
#                         even pairs reversed                    [strict loose]
# Everything else (BENCH_MODES, BENCH_REQUESTS, DATABASE_URL, BENCH_BUILD_FLAGS
# and the rest) is passed through to run.sh unchanged. run.sh also keeps each
# run's gateway logs beside its .jsonl (*.gateway.log, hundreds of MB over a
# full set): delete them before committing the folder.
#
# OUT_DIR must hold no results yet: a folder with order.txt or any <side>-*
# file is refused before anything runs, so two sets are never mixed.
#
# Each run's output must name the commit its checkout is at (run.sh's
# "garmr: <version>, commit <commit>" line, from `garmr version`): a side
# whose binary names another commit, or none, was not the code its checkout
# holds, so the set stops there, says so in order.txt and exits 1.
#
# Exit 0 when every run exited 0 or 2 (a missed absolute target is reported in
# the run's output, not here), 1 otherwise or on bad usage.
set -euo pipefail
umask 077

usage() {
  echo "usage: scripts/bench/pairs.sh BASE_DIR HEAD_DIR PAIRS OUT_DIR" >&2
  exit 1
}
[[ $# -eq 4 ]] || usage
base_dir="$(cd "$1" && pwd)" || usage
head_dir="$(cd "$2" && pwd)" || usage
pairs="$3"
[[ "$pairs" =~ ^[1-9][0-9]?$ ]] || { echo "FAIL: PAIRS is a whole number from 1 to 99" >&2; exit 1; }
mkdir -p "$4"
out="$(cd "$4" && pwd)"
for used in "$out"/order.txt "$out"/base-* "$out"/head-*; do
  if [[ -e "$used" ]]; then
    echo "FAIL: $4 already holds results ($(basename "$used")); use a new folder, results are never mixed" >&2
    exit 1
  fi
done
for dir in "$base_dir" "$head_dir"; do
  [[ -x "$dir/scripts/bench/run.sh" ]] || { echo "FAIL: $dir has no scripts/bench/run.sh" >&2; exit 1; }
done

cores="$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2)"
SETTLE_SECS="${BENCH_SETTLE_SECS:-30}"
SETTLE_LOAD="${BENCH_SETTLE_LOAD-$(awk -v c="$cores" 'BEGIN { print c / 2 }')}"
[[ "$SETTLE_SECS" =~ ^[0-9]+$ ]] || { echo "FAIL: BENCH_SETTLE_SECS is a whole number" >&2; exit 1; }
[[ -z "$SETTLE_LOAD" || "$SETTLE_LOAD" =~ ^[0-9]+(\.[0-9]+)?$ ]] || { echo "FAIL: BENCH_SETTLE_LOAD is a number, or empty to skip" >&2; exit 1; }
forward="${BENCH_STRATEGIES:-strict loose}"
reverse="$(echo "$forward" | awk '{ for (i = NF; i > 0; i--) printf "%s%s", $i, (i > 1 ? " " : "") }')"

# The commit a side's checkout is at, as `garmr version` prints it (12 hex
# digits), or "unknown" outside git.
checkout_commit() { git -C "$1" rev-parse --short=12 HEAD 2>/dev/null || echo unknown; }

# The commit a run's output says its binary was built from, or "unknown".
measured_commit() {
  sed -n 's/^garmr: .*, commit \([0-9a-f]*\)$/\1/p' "$1" | tail -1 | grep . || echo unknown
}

load1() { uptime | sed 's/.*load average[s]*: //' | cut -d, -f1 | tr -d ' '; }

settle() {
  sleep "$SETTLE_SECS"
  [[ -n "$SETTLE_LOAD" ]] || return 0
  local waited=0
  while awk -v l="$(load1)" -v t="$SETTLE_LOAD" 'BEGIN { exit !(l > t) }' \
    && ((waited < SETTLE_SECS)); do
    sleep 1
    waited=$((waited + 1))
  done
}

failed=0
{
  # Commits, not paths: the folder is committed, and a path can name a person.
  echo "pairs: $pairs, base $(checkout_commit "$base_dir"), head $(checkout_commit "$head_dir")"
  echo "settle: ${SETTLE_SECS}s idle, then until the 1-minute load is at most ${SETTLE_LOAD:-(not checked)} (up to ${SETTLE_SECS}s more)"
} >"$out/order.txt"
for n in $(seq 1 "$pairs"); do
  i="$(printf '%02d' "$n")"
  if ((n % 2)); then sides="base head"; strategies="$forward"; else sides="head base"; strategies="$reverse"; fi
  for side in $sides; do
    dir="$base_dir"
    if [[ "$side" == head ]]; then dir="$head_dir"; fi
    settle
    echo "== pair $i side $side strategies '$strategies' load1 $(load1) start $(date -u +%FT%TZ)" >>"$out/order.txt"
    status=0
    (cd "$dir" && BENCH_STRATEGIES="$strategies" BENCH_OUT="$out/$side-$i.jsonl" \
      scripts/bench/run.sh >"$out/$side-$i.txt" 2>&1) || status=$?
    echo "   exit $status end $(date -u +%FT%TZ)" >>"$out/order.txt"
    case "$status" in 0 | 2) ;; *) failed=1; continue ;; esac
    # A stale stamp measures other code under this side's name: stop.
    expected="$(checkout_commit "$dir")"
    measured="$(measured_commit "$out/$side-$i.txt")"
    if [[ "$expected" == unknown || "$measured" != "$expected" ]]; then
      echo "   stamp mismatch: checkout $expected, binary $measured" >>"$out/order.txt"
      echo "FAIL: pair $i side $side: the binary names commit $measured, its checkout is at $expected; stopped" >&2
      exit 1
    fi
  done
done
echo "done" >>"$out/order.txt"
exit "$failed"
