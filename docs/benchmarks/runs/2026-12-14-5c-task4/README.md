# 5c task 4 with no callout: sixteen pairs against main

5c task 4 (the `policy` slot wired into `Kernel::run` and `Kernel::estimate`, with 5c task 3's callout client from #137 beneath it) against `main`, with no `[[extensions]]` configured. The 5c plan asks that this stays level: within the bar of no more than 5% slower or 0.25 ms, whichever is larger. Every cell is within the bar, and no request failed.

- **Commits:** base `f2f177b` (main, with #139), head `7ba5a63` (`m05c-task-04-policy-slot`).
- **Machine:** the 2-core cloud sandbox (Intel Xeon Processor @ 2.30GHz, Linux 6.18), Postgres 16.15 on the same host over TCP on 127.0.0.1 (the project uses 17), Python 3.13, Rust 1.97 with `--ignore-rust-version` (the sandbox cannot fetch 1.98, the crate's minimum).
- **Runs:** 32, back to back on that machine, 2026-12-14 02:36 to 03:17 UTC, with pairs.sh's settle rule (30 s idle, then until the 1-minute load is at most 1). The load just before each run ranged from 0.39 to 1.08 (`order.txt`). Nothing was added or dropped after a result was seen. The gateway logs were deleted before commit.
- **Not done here:** the 5c plan's second bench, one run with a loopback callout reported as its cost. `run.sh` cannot configure a callout yet, so it follows with task 4's pull request or a follow-up.
- **Commands:**

```sh
DATABASE_URL=postgres://garmr:garmr-dev-only@127.0.0.1:5432/garmr \
  BENCH_BUILD_FLAGS=--ignore-rust-version scripts/bench/pairs.sh ../bench-base ../bench-head 16 out
python3 scripts/bench/compare.py out --floor-ms 0.25
python3 scripts/bench/compare.py out --metric gateway_ms --floor-ms 0.25
```

## As printed

overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 11.65 (10.74–12.07) | 10.87 (9.98–11.10) | -6.7% | yes |
| durable/strict | chat | 16/16 | 11.07 (10.47–11.61) | 10.72 (10.12–11.85) | -3.2% | yes |
| durable/loose | messages | 16/16 | 3.07 (2.58–3.39) | 2.96 (2.58–3.19) | -3.7% | yes |
| durable/loose | chat | 16/16 | 3.10 (2.85–3.40) | 3.00 (2.76–3.17) | -3.2% | yes |
| ephemeral/strict | messages | 16/16 | 0.66 (0.51–0.81) | 0.67 (0.53–1.03) | +1.9% | yes |
| ephemeral/strict | chat | 16/16 | 0.70 (0.57–0.82) | 0.56 (0.51–0.66) | -19.7% | yes |
| ephemeral/loose | messages | 16/16 | 0.71 (0.57–0.83) | 0.66 (0.53–0.79) | -7.0% | yes |
| ephemeral/loose | chat | 16/16 | 0.62 (0.55–0.72) | 0.68 (0.58–0.84) | +9.1% | yes |

failed requests: 0 (base: 0, head: 0)

gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 13.53 (12.42–13.87) | 12.49 (11.39–12.78) | -7.7% | yes |
| durable/strict | chat | 16/16 | 12.77 (12.06–13.72) | 12.68 (12.25–13.77) | -0.7% | yes |
| durable/loose | messages | 16/16 | 4.95 (4.74–5.44) | 4.57 (4.29–5.10) | -7.8% | yes |
| durable/loose | chat | 16/16 | 4.98 (4.52–5.20) | 4.69 (4.22–4.83) | -5.8% | yes |
| ephemeral/strict | messages | 16/16 | 2.14 (1.91–2.56) | 2.05 (1.76–2.68) | -4.1% | yes |
| ephemeral/strict | chat | 16/16 | 2.22 (1.93–2.55) | 1.98 (1.79–2.21) | -10.5% | yes |
| ephemeral/loose | messages | 16/16 | 2.39 (2.17–2.57) | 2.08 (1.79–2.47) | -13.1% | yes |
| ephemeral/loose | chat | 16/16 | 2.12 (2.00–2.38) | 2.22 (1.89–2.64) | +4.9% | yes |

failed requests: 0 (base: 0, head: 0)
