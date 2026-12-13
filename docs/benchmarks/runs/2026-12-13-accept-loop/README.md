# The accept loop against main, 2026-12-13 (the acceptance)

The accept loop's plan asks for a sixteen-pair bench against the 2026-12-08 bar, every cell reported against `main` and against 535c6fe. This is the session against `main`. It was declared final (sixteen pairs, `run.sh` defaults) before its first run, and no run was added or dropped after the result was seen. The session against 535c6fe ran straight after it on the same machine: [`../2026-12-13-accept-loop-vs-535c6fe/`](../2026-12-13-accept-loop-vs-535c6fe/README.md).

**Result: all eight cells are within the bar** (no more than 5% slower or 0.25 ms, whichever is larger). The largest change is durable/loose messages, +0.18 ms (+5.5%), inside the 0.25 ms floor. No request failed.

- **Base:** 027c099, `main` on the day (with #78; before #79).
- **Head:** e1dd956, branch `m05a-accept-loop`: the accept loop (HTTP/1 only, the header-read timeout, the connection cap, the write stall guard on every connection, the drain's aborts) and the gateway's body deadline, with the review's fixes. Both sides' `scripts/bench/` are the same files.
- **Every output names the commit it measured:** all sixteen `base-NN.txt` print `commit 027c099e2a53` and all sixteen `head-NN.txt` print `commit e1dd956d1032`. Decision storage off on both (`decisions: 0 decision records stored`).
- **Machine:** a 2-core cloud sandbox (Intel Xeon @ 2.10GHz), Linux 6.18, Postgres 16.15 over TCP on 127.0.0.1 on the same machine, Python 3.13, Rust 1.97 with `--ignore-rust-version` (this sandbox can't download 1.98). Not the machine of the 2026-12-12 sessions (2.30GHz), so compare numbers only within a session.
- **Load and order:** back to back, with `pairs.sh`'s settle rule (30 s idle, then until the 1-minute load is at most 1, up to 30 s more); odd pairs base first, even pairs head first, the strategies' order flipping with them. 1-minute load before each run 0.87 to 1.00, median 0.95. All 32 runs exited 0. 01:21 to 01:56 UTC. The `*.gateway.log` files were deleted before committing.
- **Commands:**

```sh
DATABASE_URL=postgres://garmr:garmr-dev-only@127.0.0.1:5432/garmr RUSTUP_TOOLCHAIN=stable \
  BENCH_BUILD_FLAGS=--ignore-rust-version scripts/bench/pairs.sh ../bench-main ../bench-head 16 out
python3 scripts/bench/compare.py out --floor-ms 0.25
python3 scripts/bench/compare.py out --metric gateway_ms
```

An earlier session at c533f19 (before the review's fixes) was stopped after 13 of its 32 runs, once the review found a fix that touches every connection's I/O; its files were discarded unread and nothing here or elsewhere uses them.

## Tables

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 12.68 (12.49–13.02) | 13.08 (12.51–13.35) | +3.1% | yes |
| durable/strict | chat | 16/16 | 12.96 (12.56–13.29) | 12.75 (12.41–13.29) | -1.6% | yes |
| durable/loose | messages | 16/16 | 3.23 (3.17–3.34) | 3.41 (3.26–3.55) | +5.5% | yes |
| durable/loose | chat | 16/16 | 3.46 (3.23–3.59) | 3.27 (3.03–3.41) | -5.7% | yes |
| ephemeral/strict | messages | 16/16 | 0.78 (0.51–0.86) | 0.76 (0.60–0.86) | -2.8% | yes |
| ephemeral/strict | chat | 16/16 | 0.81 (0.67–1.04) | 0.64 (0.52–0.71) | -20.8% | yes |
| ephemeral/loose | messages | 16/16 | 0.79 (0.66–0.99) | 0.77 (0.67–0.98) | -2.6% | yes |
| ephemeral/loose | chat | 16/16 | 0.83 (0.61–0.90) | 0.88 (0.67–0.93) | +6.5% | yes |

failed requests: 0 (base: 0, head: 0)
```

```
gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 14.73 (14.49–14.95) | 15.11 (14.38–15.53) | +2.6% | yes |
| durable/strict | chat | 16/16 | 15.10 (14.73–15.41) | 14.78 (14.42–15.39) | -2.2% | yes |
| durable/loose | messages | 16/16 | 5.37 (5.20–5.56) | 5.43 (5.33–5.64) | +1.1% | yes |
| durable/loose | chat | 16/16 | 5.34 (5.25–5.46) | 5.31 (5.08–5.53) | -0.6% | yes |
| ephemeral/strict | messages | 16/16 | 2.61 (2.49–2.72) | 2.53 (2.44–2.59) | -3.0% | yes |
| ephemeral/strict | chat | 16/16 | 2.63 (2.51–2.77) | 2.39 (2.31–2.49) | -9.0% | yes |
| ephemeral/loose | messages | 16/16 | 2.67 (2.43–2.77) | 2.66 (2.50–2.88) | -0.4% | yes |
| ephemeral/loose | chat | 16/16 | 2.58 (2.48–2.76) | 2.65 (2.55–2.75) | +2.5% | yes |

failed requests: 0 (base: 0, head: 0)
```
