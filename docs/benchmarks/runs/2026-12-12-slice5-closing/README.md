# Closing bench for 5a slice 5, 2026-12-12: every cell within the bar

Slice 5's closing sixteen-pair acceptance run, after parts 3b and 3c (the hold at the dearest target, fallback before the first byte, and ADR 0006's retryable 503): main as it stands (8cd5c36, with #71, #74, #70, #50 and #72) against the slice's final head (7406dec, branch `m05a-task-05c-alias-check`, which carries #77 and #75). Declared final before the first run, whatever it showed. **All eight cells are within the bar.** Reported as measured: the count was fixed at sixteen before the first run, and no run was added or dropped after the result was seen.

Product's condition on `engineering-20261210-default-off-bench` asks this bench to report each cell against 535c6fe, the main before #71, as well; that comparison is its own sixteen-pair session, run straight after this one: [`../2026-12-12-slice5-closing-vs-535c6fe/`](../2026-12-12-slice5-closing-vs-535c6fe/README.md). It is reporting only; the bar is judged here, against main.

- **Base:** 8cd5c36 (main).
- **Head:** 7406dec (slice 5 parts 3b to 3c-ii-b-3: #77's 0f91635 with #75's fix, plus 73d6951 to 7406dec).
- **Every output names the commit it measured:** all sixteen `base-NN.txt` print `commit 8cd5c368a2ea`; all sixteen `head-NN.txt` print `commit 7406dec5520a` (`grep 'commit ' *.txt`). Each side was a detached worktree at its commit; each side's release binary was built once beforehand with `GARMR_GIT_COMMIT` set to the checkout's `HEAD` and `garmr version` checked by hand, and `pairs.sh` checked every run's stamp against its checkout.
- **Storage was off on both sides** (the default): every durable run printed `decisions: 0 decision records stored`. Both sides serve `[admin]` in durable mode with the same `run.sh` (identical on the two commits).
- **Machine:** the 2-core cloud sandbox (Intel Xeon Processor @ 2.30GHz, Linux 6.18), Postgres 16.15 on the same host over TCP on 127.0.0.1 (the project uses 17), Python 3.13, Rust 1.97 with `--ignore-rust-version` (the sandbox cannot fetch 1.98, the crate's minimum).
- **Load:** `run.sh` defaults (3,000 timed requests per side and format, 4 connections, 300 warm-up, 3 rounds, stub delay 0), both modes, both strategies, both formats.
- **Order and scripts:** `pairs.sh` and `compare.py` from the head (the same as main's). Odd pairs base then head, `strict` first; even pairs head then base, `loose` first. 30 s idle before every run, then until the 1-minute load average was at most 1; it was 0.69 to 1.00 before each run, median 0.96 (`order.txt`). **All 32 runs exited 0**, no failed request. 02:48 to 03:23 UTC.
- **Commands:**

```sh
RUSTUP_TOOLCHAIN=stable BENCH_BUILD_FLAGS=--ignore-rust-version scripts/bench/pairs.sh ../base ../head 16 out
python3 scripts/bench/compare.py out --floor-ms 0.25
python3 scripts/bench/compare.py out --metric gateway_ms
```

Files: `base-NN.jsonl` and `head-NN.jsonl` are each run's raw result lines; `*.txt` is each run's printed output. The gateways' logs are not kept.

## Result

The bar (the 5a plan's Acceptance line, 2026-12-08): each cell's overhead p99 median no more than 5% or 0.25 ms slower than main's, whichever is larger. `compare.py` exits 0.

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 12.43 (12.05–12.90) | 12.00 (11.44–12.45) | -3.5% | yes |
| durable/strict | chat | 16/16 | 11.93 (11.57–12.72) | 11.67 (10.85–12.91) | -2.2% | yes |
| durable/loose | messages | 16/16 | 3.15 (2.90–3.37) | 3.08 (2.74–3.36) | -2.1% | yes |
| durable/loose | chat | 16/16 | 2.98 (2.82–3.13) | 2.99 (2.76–3.50) | +0.5% | yes |
| ephemeral/strict | messages | 16/16 | 0.74 (0.52–0.94) | 0.63 (0.49–0.83) | -14.4% | yes |
| ephemeral/strict | chat | 16/16 | 0.69 (0.58–0.90) | 0.59 (0.42–0.73) | -14.8% | yes |
| ephemeral/loose | messages | 16/16 | 0.73 (0.61–0.85) | 0.64 (0.45–1.02) | -11.4% | yes |
| ephemeral/loose | chat | 16/16 | 0.61 (0.44–0.80) | 0.67 (0.40–0.88) | +9.6% | yes |

failed requests: 0 (base: 0, head: 0)
```

For completeness, gateway p99 (the latency a client sees; not the bar's measure, and judged at 5% with no floor). One cell is over 5% here, ephemeral/loose chat (+0.35 ms, with interquartile ranges that overlap almost entirely); its overhead, the bar's measure, is within the bar.

```
gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 14.56 (14.18–14.83) | 14.13 (13.49–14.58) | -2.9% | yes |
| durable/strict | chat | 16/16 | 13.76 (13.26–14.84) | 13.78 (12.47–14.95) | +0.1% | yes |
| durable/loose | messages | 16/16 | 5.19 (4.62–5.53) | 5.13 (4.69–5.51) | -1.1% | yes |
| durable/loose | chat | 16/16 | 4.95 (4.62–5.29) | 5.00 (4.46–5.41) | +1.0% | yes |
| ephemeral/strict | messages | 16/16 | 2.43 (2.10–2.61) | 2.36 (2.09–2.49) | -2.9% | yes |
| ephemeral/strict | chat | 16/16 | 2.40 (2.15–2.61) | 2.22 (2.05–2.38) | -7.5% | yes |
| ephemeral/loose | messages | 16/16 | 2.44 (2.18–2.65) | 2.04 (1.78–2.77) | -16.3% | yes |
| ephemeral/loose | chat | 16/16 | 2.02 (1.91–2.43) | 2.37 (1.90–2.68) | +17.1% | **no** |

failed requests: 0 (base: 0, head: 0)
```
