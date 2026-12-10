# Final bench for 5a slice 5 (#71), decision storage off, 2026-12-10: one durable cell misses by 0.01 ms

The final sixteen-pair acceptance run proposed on `engineering-20261210-default-off-bench` and agreed by the Reviewer: main as it now stands (535c6fe, with #68 and #69) against #71's head (b343976), decision storage off (the default). Its result was declared final before the first run, whatever it showed. **Seven of eight cells are within the bar; durable/strict messages misses it by 0.01 ms** (+0.67 ms, +5.1%, against a bar of 5% of 13.15 ms, 0.66 ms). Durable/loose messages, the cell that missed in `../2026-12-10-slice5-default-off/`, is within the bar here (−0.12 ms). Reported as measured: the count was fixed at sixteen before the first run, and no run was added or dropped after the result was seen.

- **Base:** 535c6fe (main, with #68 and #69).
- **Head:** b343976 (#71: its code at b4aa2da with main merged in, 36b181d, and the bisect's files, b343976).
- **Every output names the commit it measured:** all sixteen `base-NN.txt` print `commit 535c6fee66b2`; all sixteen `head-NN.txt` print `commit b343976fc4c2` (`grep 'commit ' *.txt`). Each side was a detached worktree at its commit; each side's release binary was built once beforehand with `GARMR_GIT_COMMIT` set to the checkout's `HEAD` and `garmr version` checked by hand.
- **Storage was off on the head side:** every head durable run printed `decisions: 0 decision records stored`. Both sides served `[admin]` in durable mode (head's `run.sh` copied into the base checkout, as in the earlier acceptances; base has no decision table).
- **Machine:** the same 2-core cloud sandbox (Intel Xeon @ 2.30GHz, Linux 6.18), Postgres 16 on the same host over TCP on 127.0.0.1 (the project uses 17), Python 3.13, Rust 1.97 with `--ignore-rust-version` (the sandbox cannot fetch 1.98, the crate's minimum).
- **Load:** `run.sh` defaults (3,000 timed requests per side and format, 4 connections, 300 warm-up, 3 rounds, stub delay 0), both modes, both strategies, both formats.
- **Order and scripts:** `pairs.sh` and `compare.py` from #71's head (as on main since #68). Odd pairs base then head, `strict` first; even pairs head then base, `loose` first. 30 s idle before every run, then until the 1-minute load average was at most 1; it was 0.79 to 1.00 before each run, median 0.97 (`order.txt`), the same load as the earlier full sessions. **All 32 runs exited 0**, no failed request.
- **Commands:**

```sh
BENCH_BUILD_FLAGS=--ignore-rust-version scripts/bench/pairs.sh ../bench/base ../bench/head 16 out
python3 scripts/bench/compare.py out --floor-ms 0.25
python3 scripts/bench/compare.py out --metric gateway_ms
```

Files: `base-NN.jsonl` and `head-NN.jsonl` are each run's raw result lines; `*.txt` is each run's printed output. The gateways' logs are not kept.

## Result

The bar (the 5a plan's Acceptance line, 2026-12-08): each cell's overhead p99 median no more than 5% or 0.25 ms slower than main's, whichever is larger. `compare.py` exits 2.

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 13.15 (12.59–14.18) | 13.82 (13.03–14.32) | +5.1% | **no** |
| durable/strict | chat | 16/16 | 12.79 (11.84–14.36) | 13.29 (12.81–14.33) | +3.9% | yes |
| durable/loose | messages | 16/16 | 3.17 (2.79–3.32) | 3.05 (2.90–3.40) | -4.0% | yes |
| durable/loose | chat | 16/16 | 3.37 (2.95–3.66) | 3.17 (2.95–3.45) | -5.8% | yes |
| ephemeral/strict | messages | 16/16 | 0.81 (0.59–0.96) | 0.66 (0.44–0.85) | -18.7% | yes |
| ephemeral/strict | chat | 16/16 | 0.62 (0.42–0.64) | 0.69 (0.49–0.78) | +10.0% | yes |
| ephemeral/loose | messages | 16/16 | 0.74 (0.66–0.80) | 0.67 (0.61–0.73) | -9.2% | yes |
| ephemeral/loose | chat | 16/16 | 0.76 (0.68–0.86) | 0.70 (0.65–0.79) | -6.8% | yes |

failed requests: 0 (base: 0, head: 0)
```

For completeness, gateway p99 (the latency a client sees; not the bar's measure):

```
gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 15.22 (14.40–16.43) | 16.08 (15.23–16.22) | +5.6% | **no** |
| durable/strict | chat | 16/16 | 15.09 (13.68–16.28) | 15.49 (14.89–16.32) | +2.6% | yes |
| durable/loose | messages | 16/16 | 5.12 (4.87–5.41) | 5.23 (5.07–5.62) | +2.2% | yes |
| durable/loose | chat | 16/16 | 5.36 (5.13–5.59) | 5.35 (5.01–5.50) | -0.1% | yes |
| ephemeral/strict | messages | 16/16 | 2.50 (2.26–2.70) | 2.41 (2.24–2.69) | -3.4% | yes |
| ephemeral/strict | chat | 16/16 | 2.52 (2.15–2.80) | 2.40 (2.11–2.70) | -4.6% | yes |
| ephemeral/loose | messages | 16/16 | 2.71 (2.41–2.81) | 2.54 (2.37–2.79) | -6.3% | yes |
| ephemeral/loose | chat | 16/16 | 2.55 (2.41–2.98) | 2.49 (2.31–2.67) | -2.5% | yes |

failed requests: 0 (base: 0, head: 0)
```

Every run met the PRD's absolute targets (p99 under 50 ms strict, under 10 ms loose).

Pair by pair (head minus base in the same pair, overhead p99): durable/strict messages slower in 9 of 16 pairs, paired median +0.33 ms; durable/strict chat 10 of 16, +0.63 ms; durable/loose messages 7 of 16, −0.06 ms; durable/loose chat 7 of 16, −0.08 ms.

## Reading

Acceptance point 4 (every cell within the bar) is not met as written: durable/strict messages is 0.01 ms over. The two durable/strict cells are slower on the head side by about 0.3 to 0.6 ms in the paired medians, on a 13 ms overhead where each side's interquartile range is about 1.5 ms wide; durable/strict messages was +0.04 ms in `../2026-12-10-slice5-default-off/`. Durable/loose messages, slower by about 0.3 ms in all three earlier full sessions, is not slower here (7 of 16 pairs). So across four full sessions a durable cell has been slower by roughly 0.3 to 0.7 ms each time, but not the same cell each time; this run cannot separate a small real cost of #71's code in durable mode from this machine's spread at that size, and no further run is proposed: this one was declared final. Whether #71 merges with it is Product's call on `engineering-20261210-default-off-bench`.
