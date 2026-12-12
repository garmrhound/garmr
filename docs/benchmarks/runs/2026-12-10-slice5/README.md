# Bench acceptance for 5a slice 5 (#71), 2026-12-10: misses in the durable cells

Sixteen interleaved pairs, the count fixed before the first run, all eight cells, raw lines kept. **The result misses the bar in all four durable cells**; the ephemeral cells are within it. It is reported as measured: no run was added or dropped after it was seen.

- **Base:** 276a28c (main, with #66).
- **Head:** 559c382 (#71: aliases and the decision lookup, with the review fixes of 2026-12-10).
- **Machine:** a 2-core cloud sandbox (Intel Xeon @ 2.30GHz, Linux 6.18), Postgres 16.15 on the same host over TCP on 127.0.0.1 (the project uses 17), Python 3.13. Release builds, one per side, built before the first run, with `BENCH_BUILD_FLAGS=--ignore-rust-version`: the sandbox has Rust 1.97 and cannot fetch 1.98, the crate's minimum.
- **Load:** `scripts/bench/run.sh` defaults (3,000 timed requests per side and format, 4 connections, 300 warm-up, 3 rounds, stub delay 0), both modes, both strategies, both formats.
- **The decision insert was on.** Head's `run.sh` serves `[admin]` in durable mode, so every request's decisions are stored (`decision_retention_days` defaults to 7). Every head run printed `decisions: 6600 decision records stored` per durable strategy (2 × 3,300 requests). **One local change on the base side:** head's `run.sh` was copied into the base checkout, so both sides ran the same configuration, `[admin]` included; base has no decision table, and its runs print `decision records not read`.
- **Order and scripts:** `pairs.sh` and `compare.py` from #68 (branch `bench-compare-review-fixes` at c26d7ae, which the Reviewer asked for on the base side: it refuses a folder already holding results and fails a comparison with failed requests). Odd pairs base then head, `strict` first; even pairs head then base, `loose` first. 30 s idle before every run, then until the 1-minute load average was at most 1 (it was 0.63 to 1.00 before each run). `order.txt` has each run's start, end and exit status: **all 32 exited 0**.
- **Commands:**

```sh
BENCH_BUILD_FLAGS=--ignore-rust-version pairs.sh ../bench-base ../bench-head 16 docs/benchmarks/runs/2026-12-10-slice5
python3 compare.py docs/benchmarks/runs/2026-12-10-slice5 --floor-ms 0.25
python3 compare.py docs/benchmarks/runs/2026-12-10-slice5 --metric gateway_ms
```

Files: `base-NN.jsonl` and `head-NN.jsonl` are each run's raw result lines; `*.txt` is each run's printed output, which names the commit measured. The gateways' logs (about 840 MB) are not kept.

## Result

The bar (the 5a plan's Acceptance line, 2026-12-08): each cell's overhead p99 median no more than 5% or 0.25 ms slower than main's, whichever is larger. `compare.py` exits 2.

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 11.30 (10.32–12.75) | 12.90 (12.33–13.55) | +14.2% | **no** |
| durable/strict | chat | 16/16 | 11.35 (9.69–12.02) | 12.22 (11.32–13.45) | +7.7% | **no** |
| durable/loose | messages | 16/16 | 3.12 (2.61–3.23) | 3.77 (3.51–4.08) | +20.9% | **no** |
| durable/loose | chat | 16/16 | 2.80 (2.67–3.18) | 3.69 (3.42–3.92) | +31.6% | **no** |
| ephemeral/strict | messages | 16/16 | 0.54 (0.46–0.71) | 0.55 (0.42–0.88) | +0.6% | yes |
| ephemeral/strict | chat | 16/16 | 0.55 (0.43–0.61) | 0.55 (0.46–0.69) | +1.4% | yes |
| ephemeral/loose | messages | 16/16 | 0.52 (0.42–0.75) | 0.52 (0.40–0.78) | -0.9% | yes |
| ephemeral/loose | chat | 16/16 | 0.48 (0.41–0.61) | 0.47 (0.32–0.67) | -3.2% | yes |

failed requests: 0 (base: 0, head: 0)
```

For completeness, gateway p99 (the latency a client sees; not the bar's measure):

```
gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 13.71 (11.81–14.43) | 15.19 (13.94–15.89) | +10.8% | **no** |
| durable/strict | chat | 16/16 | 13.42 (11.42–13.77) | 14.44 (13.32–15.05) | +7.6% | **no** |
| durable/loose | messages | 16/16 | 4.81 (4.36–4.99) | 5.87 (5.47–6.10) | +22.0% | **no** |
| durable/loose | chat | 16/16 | 4.59 (4.14–4.75) | 5.55 (5.11–5.83) | +21.0% | **no** |
| ephemeral/strict | messages | 16/16 | 2.28 (1.67–2.58) | 2.48 (1.99–2.76) | +8.7% | **no** |
| ephemeral/strict | chat | 16/16 | 1.87 (1.75–2.37) | 2.19 (1.86–2.67) | +16.8% | **no** |
| ephemeral/loose | messages | 16/16 | 1.91 (1.63–2.27) | 2.11 (1.78–2.53) | +10.4% | **no** |
| ephemeral/loose | chat | 16/16 | 1.95 (1.63–2.37) | 2.12 (1.75–2.52) | +8.5% | **no** |

failed requests: 0 (base: 0, head: 0)
```

Every run met the PRD's absolute targets (p99 under 50 ms strict, under 10 ms loose): head's slowest median gateway p99 is 15.19 ms (durable/strict messages) and 5.87 ms (durable/loose messages).

## Why, and what follows

The durable cells' interquartile ranges do not overlap in durable/loose (base 2.61–3.23 ms, head 3.42–4.08 ms, messages), so this is a cost, not noise. The ephemeral cells, which run the same new route phase and the same per-request decision rows but store nothing, are within 3%: the cost is storing them. A diagnostic run the same day, not an acceptance, in `diagnostic-retention-0/` (four pairs, durable only, both sides at 559c382; "base" stores decisions as above, "head" adds `decision_retention_days = 0`, so it stores none; the same `pairs.sh`, all eight runs exited 0) put the storing side 1.0 to 1.1 ms behind in durable/strict and 0.1 to 0.4 ms in durable/loose:

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 4/4 | 12.67 (12.03–13.35) | 11.65 (10.81–12.58) | -8.0% | yes |
| durable/strict | chat | 4/4 | 12.08 (11.63–12.42) | 10.98 (10.41–11.47) | -9.1% | yes |
| durable/loose | messages | 4/4 | 3.34 (3.11–3.56) | 3.22 (2.96–3.37) | -3.5% | yes |
| durable/loose | chat | 4/4 | 3.13 (2.92–3.25) | 2.69 (2.50–2.89) | -14.0% | yes |

failed requests: 0 (base: 0, head: 0)
```

The cause: the writer took only what was already queued, so under steady load nearly every request was its own `INSERT` and its own commit, each waiting for a WAL flush on the same 2-core machine as the ledger's. The fix, in the next commit on #71: the writer gathers up to 50 ms of requests into one insert and commits without waiting for the flush (`synchronous_commit = off` on its own session; the rows are best-effort, the ledger's commits are unchanged). That commit gets its own sixteen-pair acceptance, in a folder of its own.
