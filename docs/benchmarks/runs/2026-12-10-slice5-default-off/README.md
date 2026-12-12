# Confirming bench for 5a slice 5 (#71), decision storage off, 2026-12-10: one durable cell misses

The confirming sixteen-pair acceptance Product asked for on `engineering-20261210-decision-store-cost` (point 4 of "The store is opt-in" in the 5a plan): #71's head with the default config, so decision storage is off, against main. **Seven of eight cells are within the bar; durable/loose messages misses it by 0.08 ms** (+0.33 ms against a 0.25 ms floor). Reported as measured: the count was fixed at sixteen before the first run, and no run was added or dropped after the result was seen.

- **Base:** 276a28c (main, with #66).
- **Head:** b4aa2da (#71 with decision storage off by default, 467b16c, and `run.sh`'s commit stamp, b4aa2da).
- **Every output names the commit it measured.** `run.sh` at b4aa2da builds with `GARMR_GIT_COMMIT` set to its checkout's `HEAD` (no `GARMR_GIT_COMMIT` was exported for the pair), and each side was a detached worktree at its commit. All sixteen `base-NN.txt` print `commit 276a28c172fd`; all sixteen `head-NN.txt` print `commit b4aa2dabfd3e`. Before the runs, each side's release binary was built once the same way and `garmr version` checked by hand: `276a28c172fd` and `b4aa2dabfd3e`.
- **Storage was off on the head side:** every head durable run printed `decisions: 0 decision records stored`. Both sides served `[admin]` in durable mode (head's `run.sh` copied into the base checkout, as in the two earlier acceptances; base has no decision table and prints `decision records not read`).
- **Machine:** the same 2-core cloud sandbox (Intel Xeon @ 2.30GHz, Linux 6.18), Postgres 16 on the same host over TCP on 127.0.0.1 (the project uses 17), Python 3.13. Release builds with `BENCH_BUILD_FLAGS=--ignore-rust-version`: the sandbox has Rust 1.97 and cannot fetch 1.98, the crate's minimum.
- **Load:** `run.sh` defaults (3,000 timed requests per side and format, 4 connections, 300 warm-up, 3 rounds, stub delay 0), both modes, both strategies, both formats.
- **Order and scripts:** `pairs.sh` and `compare.py` from #68 (c26d7ae), as before. Odd pairs base then head, `strict` first; even pairs head then base, `loose` first. 30 s idle before every run, then until the 1-minute load average was at most 1; it was 0.75 to 1.23 before each run (`order.txt`). **All 32 runs exited 0**, no failed request.
- **Commands:**

```sh
BENCH_BUILD_FLAGS=--ignore-rust-version pairs.sh ../bench/base ../bench/head 16 out
python3 compare.py out --floor-ms 0.25
python3 compare.py out --metric gateway_ms
```

Files: `base-NN.jsonl` and `head-NN.jsonl` are each run's raw result lines; `*.txt` is each run's printed output. The gateways' logs are not kept.

## Result

The bar (the 5a plan's Acceptance line, 2026-12-08): each cell's overhead p99 median no more than 5% or 0.25 ms slower than main's, whichever is larger. `compare.py` exits 2.

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 12.82 (12.02–13.93) | 12.86 (12.28–13.76) | +0.3% | yes |
| durable/strict | chat | 16/16 | 12.79 (12.39–14.25) | 12.37 (11.79–13.09) | -3.3% | yes |
| durable/loose | messages | 16/16 | 3.08 (2.62–3.44) | 3.41 (3.12–3.68) | +10.7% | **no** |
| durable/loose | chat | 16/16 | 3.19 (2.98–3.45) | 3.29 (3.01–3.56) | +3.4% | yes |
| ephemeral/strict | messages | 16/16 | 0.66 (0.53–0.87) | 0.67 (0.53–0.91) | +1.4% | yes |
| ephemeral/strict | chat | 16/16 | 0.81 (0.56–0.92) | 0.74 (0.58–0.91) | -8.4% | yes |
| ephemeral/loose | messages | 16/16 | 0.65 (0.39–0.92) | 0.80 (0.65–0.93) | +23.2% | yes |
| ephemeral/loose | chat | 16/16 | 0.79 (0.52–0.87) | 0.63 (0.53–0.93) | -19.7% | yes |

failed requests: 0 (base: 0, head: 0)
```

For completeness, gateway p99 (the latency a client sees; not the bar's measure):

```
gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 14.75 (13.98–16.29) | 14.95 (13.96–15.67) | +1.3% | yes |
| durable/strict | chat | 16/16 | 14.95 (14.16–16.25) | 14.57 (13.62–14.75) | -2.5% | yes |
| durable/loose | messages | 16/16 | 5.18 (4.86–5.46) | 5.63 (5.54–5.90) | +8.7% | **no** |
| durable/loose | chat | 16/16 | 5.26 (4.98–5.56) | 5.31 (4.97–5.70) | +0.9% | yes |
| ephemeral/strict | messages | 16/16 | 2.61 (2.27–2.99) | 2.52 (2.36–2.65) | -3.5% | yes |
| ephemeral/strict | chat | 16/16 | 2.44 (2.30–2.77) | 2.55 (2.21–2.95) | +4.6% | yes |
| ephemeral/loose | messages | 16/16 | 2.24 (2.02–2.75) | 2.70 (2.24–2.84) | +20.6% | **no** |
| ephemeral/loose | chat | 16/16 | 2.56 (2.24–2.72) | 2.31 (2.10–2.94) | -9.8% | yes |

failed requests: 0 (base: 0, head: 0)
```

Every run met the PRD's absolute targets (p99 under 50 ms strict, under 10 ms loose).

## Reading

With storage off, the store's cost is gone: the three durable cells that missed with it on (durable/strict messages +1.04 ms, durable/loose +0.52 and +0.41 ms in `../2026-12-10-slice5-batched/`) are now +0.04 ms, +0.33 ms and +0.10 ms. One of them, durable/loose messages, still misses, by 0.08 ms over the floor; its interquartile ranges overlap (base 2.62–3.44 ms, head 3.12–3.68 ms), and the same path in chat is +0.10 ms. This folder can't say whether that is a cost of what remains on the default path (the alias check in the route phase, the per-request decision rows the recorder builds before the outbox, which storage off no longer needs) or this machine's spread at 3 ms; it is a miss of acceptance point 4 as written, and whether #71 merges with it, or after the remaining per-request work is cut and measured again, is Product's call.
