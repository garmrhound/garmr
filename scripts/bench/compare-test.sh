#!/usr/bin/env bash
# Tests scripts/bench/compare.py's verdict and scripts/bench/pairs.sh's refusals
# (a used folder, a side measured at another commit), on fixture folders and
# git checkouts under a temporary directory, removed on exit; the checkout is
# never touched. Needs python3 and git. Runs under macOS's bash 3.2.
#
#   scripts/bench/compare-test.sh
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
compare="$here/compare.py"
pairs="$here/pairs.sh"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
failures=0

# run_line <p99 overhead ms> [failures]: one run.sh result line, one cell.
run_line() {
  printf '{"label": "durable/strict", "format": "messages", "failures": %s, "overhead_ms": {"p50": 1.0, "p90": 1.0, "p99": %s}, "gateway_ms": {"p50": 2.0, "p90": 2.0, "p99": 3.0}}\n' "${2:-0}" "$1"
}

# folder <name> <pairs> <base p99s> <head p99s> [base failures]: a folder as
# pairs.sh leaves it, its order.txt naming <pairs> pairs and one run started
# per side per pair; one .jsonl per p99 value given.
folder() {
  local dir="$work/$1" n=0 v
  mkdir -p "$dir"
  {
    echo "pairs: $2, base 000000000000, head 111111111111"
    echo "settle: 0s idle"
    for n in $(seq 1 "$2"); do
      printf '== pair %02d side base\n   exit 0\n== pair %02d side head\n   exit 0\n' "$n" "$n"
    done
    echo "done"
  } > "$dir/order.txt"
  n=0
  for v in $3; do n=$((n + 1)); run_line "$v" "${5:-0}" > "$dir/base-$(printf '%02d' "$n").jsonl"; done
  n=0
  for v in $4; do n=$((n + 1)); run_line "$v" > "$dir/head-$(printf '%02d' "$n").jsonl"; done
  echo "$dir"
}

# expect <name> <exit status> <text the output must contain> -- <compare.py args...>
expect() {
  local name="$1" want="$2" text="$3" got=0 out
  shift 4
  out="$(python3 -I "$compare" "$@" 2>&1)" || got=$?
  if [[ "$got" != "$want" ]]; then
    echo "FAIL: $name: exit $got, expected $want"; echo "$out" | sed 's/^/    /'; failures=$((failures + 1))
  elif [[ -n "$text" && "$out" != *"$text"* ]]; then
    echo "FAIL: $name: output lacks '$text'"; echo "$out" | sed 's/^/    /'; failures=$((failures + 1))
  else
    echo "ok: $name"
  fi
}

d="$(folder within-pct 3 "10.0 10.0 10.0" "10.4 10.4 10.4")"
expect "within 5% of base passes" 0 "| yes |" -- "$d"

d="$(folder floor-only 3 "1.0 1.0 1.0" "1.2 1.2 1.2")"
expect "20% slower misses with no floor" 2 "**no**" -- "$d"
expect "20% slower within a 0.25 ms floor passes" 0 "| yes |" -- "$d" --floor-ms 0.25

d="$(folder miss 3 "10.0 10.0 10.0" "11.0 11.0 11.0")"
expect "10% slower misses" 2 "**no**" -- "$d"

d="$(folder faster 3 "10.0 10.0 10.0" "5.0 5.0 5.0")"
expect "any amount faster passes" 0 "-50.0%" -- "$d"

d="$(folder negative-base 3 "-0.20 -0.20 -0.20" "0.30 0.30 0.30")"
expect "a slowdown from a negative base prints as a rise" 2 "+250.0%" -- "$d"

d="$(folder mixed 1 "10.0 10.0 10.0" "10.0 10.0 10.0")"
expect "more runs than order.txt names is refused" 1 "order.txt names 1 pair" -- "$d"

d="$(folder one-side-short 3 "10.0 10.0 10.0" "10.0 10.0")"
expect "a side with a run missing is refused" 1 "head has 2 runs" -- "$d"

d="$(folder empty-run 3 "10.0 10.0 10.0" "10.0 10.0 10.0")"
: > "$d/head-03.jsonl"
expect "a run that left no lines is refused" 1 "head has 2 runs" -- "$d"

d="$(folder no-order 2 "10.0 10.0" "10.0 10.0")"
rm "$d/order.txt"
expect "a folder without order.txt is refused" 1 "order.txt" -- "$d"

d="$(folder failed-requests 3 "10.0 10.0 10.0" "10.0 10.0 10.0" 6)"
expect "failed requests fail the comparison, naming the side" 2 "base: 18" -- "$d"

# checkout <name> <run.sh's commit line>: a git checkout holding a run.sh
# that prints the line run.sh prints from `garmr version` and exits 0.
checkout() {
  local dir="$work/$1"
  mkdir -p "$dir/scripts/bench"
  printf '#!/bin/sh\necho "garmr: 0.0.0, commit %s"\n' "$2" > "$dir/scripts/bench/run.sh"
  chmod +x "$dir/scripts/bench/run.sh"
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$dir" init -q
  GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1 git -C "$dir" \
    -c user.name=bench -c user.email=bench@example.invalid commit -q --allow-empty -m fixture
}
# The real stamp: the commit the run's own checkout is at.
checkout checkout '$(git rev-parse --short=12 HEAD)'
# A stale stamp: a binary built at another commit.
checkout stale 000000000000

# pairs.sh refuses a folder that already holds results, before any run.
d="$(folder used 1 "10.0" "10.0")"
got=0
out="$(BENCH_SETTLE_SECS=0 BENCH_SETTLE_LOAD= "$pairs" "$work/checkout" "$work/checkout" 1 "$d" 2>&1)" || got=$?
if [[ "$got" == 1 && "$out" == *"already holds"* && "$(head -1 "$d/order.txt")" == "pairs: 1, base 000000000000, head 111111111111" ]]; then
  echo "ok: pairs.sh refuses a used folder and leaves it alone"
else
  echo "FAIL: pairs.sh on a used folder: exit $got: $out"; failures=$((failures + 1))
fi

got=0
out="$(BENCH_SETTLE_LOAD=abc "$pairs" "$work/checkout" "$work/checkout" 1 "$work/fresh" 2>&1)" || got=$?
if [[ "$got" == 1 && "$out" == *"BENCH_SETTLE_LOAD"* ]]; then
  echo "ok: pairs.sh refuses a BENCH_SETTLE_LOAD that is not a number"
else
  echo "FAIL: pairs.sh with BENCH_SETTLE_LOAD=abc: exit $got: $out"; failures=$((failures + 1))
fi

got=0
out="$(BENCH_SETTLE_SECS=0 BENCH_SETTLE_LOAD= "$pairs" "$work/checkout" "$work/checkout" 1 "$work/fresh2" 2>&1)" || got=$?
if [[ "$got" == 0 && -f "$work/fresh2/order.txt" ]]; then
  echo "ok: pairs.sh runs into a new folder"
else
  echo "FAIL: pairs.sh into a new folder: exit $got: $out"; failures=$((failures + 1))
fi

# pairs.sh stops at a side whose binary names a commit its checkout is not at.
got=0
out="$(BENCH_SETTLE_SECS=0 BENCH_SETTLE_LOAD= "$pairs" "$work/stale" "$work/checkout" 2 "$work/stamped" 2>&1)" || got=$?
if [[ "$got" == 1 && "$out" == *"names commit 000000000000"* ]] \
  && grep -q "stamp mismatch: checkout [0-9a-f]\{12\}, binary 000000000000" "$work/stamped/order.txt" \
  && [[ ! -e "$work/stamped/head-01.txt" ]]; then
  echo "ok: pairs.sh stops at a side measured at another commit"
else
  echo "FAIL: pairs.sh with a stale stamp: exit $got: $out"; failures=$((failures + 1))
fi

if ((failures)); then
  echo "$failures failed"
  exit 1
fi
echo "all passed"
