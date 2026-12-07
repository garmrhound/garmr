#!/usr/bin/env bash
# Sixteen interleaved pairs, count fixed before the first run.
# Run from a folder holding two worktrees: bench-base at c349358 and bench-head
# at 2566517, each with its release binary built. Results go to ./runs.
set -u
export RUSTUP_TOOLCHAIN=stable
export DATABASE_URL=postgres://garmr:garmr-dev-only@127.0.0.1:5432/garmr
out="$PWD/runs"; mkdir -p "$out"
for i in $(seq -w 1 16); do
  n=$((10#$i))
  if (( n % 2 )); then order="base head"; strat="strict loose"; else order="head base"; strat="loose strict"; fi
  for side in $order; do
    echo "== pair $i side $side strategies '$strat' start $(date -u +%FT%TZ)"
    ( cd "bench-$side" && BENCH_STRATEGIES="$strat" BENCH_OUT="$out/$side-$i.jsonl" scripts/bench/run.sh > "$out/$side-$i.log" 2>&1 ); echo "   exit $?  end $(date -u +%FT%TZ)"
  done
done
echo DONE
