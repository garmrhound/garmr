# Bench rerun for 5a slice 1 part 2b-iii-b (#56), 2026-12-07

The clean rerun the Reviewer asked for on #56: sixteen interleaved pairs, the count fixed before the first run, all eight cells, raw lines kept.

- **Base:** c349358, the first parent of #56's merge commit (main just before #56).
- **Head:** 2566517, #56's merge commit.
- **Machine:** a 2-core cloud sandbox (Intel Xeon @ 2.30GHz, Linux 6.18), Postgres 16 on the same host, Rust 1.97. Release builds, one per side, built before the first run.
- **Load:** `scripts/bench/run.sh` defaults (3,000 timed requests per side and format, 4 connections, 300 warm-up, 3 rounds, stub delay 0), both modes, both strategies, both formats.
- **Order:** `drive.sh`. Odd pairs run base then head with `strict` first; even pairs run head then base with `loose` first. The times are in `order.txt`; every run exited 0.
- **One local change, on both sides alike:** `run.sh`'s `cargo build` line gained `--ignore-rust-version`, because the sandbox could not fetch Rust 1.98 (the crate's MSRV). Nothing else differed from the two commits.

Files: `base-NN.jsonl` and `head-NN.jsonl` are each run's raw result lines, and `*.txt` is each run's own printed table and machine lines. `summarise.py <dir> [overhead_ms|gateway_ms]` rebuilds the tables below from the `.jsonl` files. The gateways' own logs (about 830 MB) are not kept.

## Result: one cell misses the 5% bar

The bar is the 5a plan's Acceptance line: gateway overhead p99, medians over sixteen runs per side, within 5% in every cell.

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within 5% |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 15.62 (14.92–17.35) | 15.64 (13.74–17.33) | +0.1% | yes |
| durable/strict | chat | 16/16 | 15.27 (13.69–16.82) | 15.61 (14.77–16.90) | +2.2% | yes |
| durable/loose | messages | 16/16 | 2.92 (2.50–3.03) | 3.05 (2.64–3.37) | +4.7% | yes |
| durable/loose | chat | 16/16 | 3.02 (2.61–3.33) | 3.10 (2.63–3.31) | +2.8% | yes |
| ephemeral/strict | messages | 16/16 | 0.76 (0.54–0.96) | 0.69 (0.61–0.99) | -10.0% | yes |
| ephemeral/strict | chat | 16/16 | 0.53 (0.43–0.61) | 0.67 (0.41–0.85) | +26.6% | **no** |
| ephemeral/loose | messages | 16/16 | 0.81 (0.47–1.07) | 0.67 (0.43–1.01) | -17.7% | yes |
| ephemeral/loose | chat | 16/16 | 0.72 (0.57–1.16) | 0.57 (0.39–0.76) | -20.6% | yes |

Milliseconds. No failed request in any run. Every run met the PRD's absolute targets (p99 under 50 ms strict, under 10 ms loose).

The missing cell's sixteen values per side (overhead p99, ms, in run order):

- base: 1.876, 0.161, 0.433, 0.441, 0.19, 0.609, 0.614, 0.679, 0.533, 0.616, 0.507, 0.556, 0.418, 0.91, 0.201, 0.525
- head: -0.32, 0.284, 1.256, 0.452, 0.649, 0.809, 0.511, 0.122, 0.488, 0.69, 1.716, 1.526, 0.766, 0.88, 0.252, 0.834

Overhead is the gateway's p99 less the direct p99 at the same moment, so on this machine it is under a millisecond and can come out negative. The difference in the missing cell is 0.14 ms. The interquartile ranges of the two sides overlap, as they do in every cell. These figures are reported as measured; no run was added or dropped after the result was seen.

For completeness, the same runs on gateway p99 (the latency a client sees, not the bar's measure): every cell within 5% except durable/loose messages, 5.07 (4.64–5.88) → 5.41 (4.92–5.59), +6.8%. `python3 summarise.py . gateway_ms` prints the whole table.
