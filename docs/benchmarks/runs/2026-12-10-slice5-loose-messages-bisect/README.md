# Durable/loose messages alone, 2026-12-10: #71's +0.3 ms on an idle machine

A diagnosis, not an acceptance. #71's confirming sixteen-pair bench (`../2026-12-10-slice5-default-off/`) had one cell over the bar: durable/loose messages, +0.33 ms against a 0.25 ms floor. The storage-on run before it showed the same cell slower by about 0.3 ms too. The Reviewer asked for the cause on the `/v1/messages` durable/loose path before any rerun. These three sets run that cell alone (`BENCH_MODES=durable BENCH_STRATEGIES=loose BENCH_FORMATS=messages`), twelve interleaved pairs each, the count fixed before the first run.

| set | base | head | what the head adds | base p99 median (IQR) | head p99 median (IQR) | change | head slower in | paired median |
|---|---|---|---|---|---|---|---|---|
| A | 276a28c (main with #66) | 6ed907e | `[aliases]` and routing (parts 1 to 3) | 3.11 (2.81–3.44) | 3.34 (2.81–3.53) | +7.5% | 6 of 12 | +0.02 ms |
| B | 6ed907e | 8b002d6 | each phase's decision on the usage record (part 4b-i) | 3.26 (2.92–3.72) | 3.16 (2.68–3.46) | −3.0% | 6 of 12 | −0.06 ms |
| C | 276a28c | b4aa2da | all of #71's code, storage off by default | 3.23 (2.79–3.71) | 3.17 (2.74–3.49) | −1.8% | 5 of 12 | −0.15 ms |

Overhead p99 in ms; "paired median" is the median, over the twelve pairs, of head minus base in the same pair.

**Reading** (corrected 2026-12-10 after the Reviewer's check of this folder against the full runs). On an idle machine #71's code costs nothing measurable on this path: set C, base to head in one step, is slower in 5 of 12 pairs, paired median −0.15 ms, and neither intermediate step carries a cost. With one core busy it does cost something: in the three full eight-cell sessions (`../2026-12-10-slice5/`, `../2026-12-10-slice5-batched/`, `../2026-12-10-slice5-default-off/`) this cell was slower on the head side in 18 of 24 even pairs, paired medians +0.25, +0.32 and +0.26 ms, and in even pairs loose runs first, so the cell was the first after a fresh gateway and database there too, as here. What this diagnosis changed besides running the cell alone was the load: the 1-minute load average before each run had a median of 0.21 to 0.26 in these three sets, against 0.95 in the full sessions. So the reading is about 0.3 ms at p99 in this one cell when the 2-core machine is busy, and nothing measurable when it is idle; it is a small cost of #71's code, not noise and not the order of the session. These sets do not show which part of the code it is, and they do not show that skipping the decision rows (option (b) on `engineering-20261210-default-off-bench`) would remove it, since the decision rows' own step (set B) shows no cost even here.

- **Every output names the commit it measured:** all twelve `base-NN.txt` and twelve `head-NN.txt` in each set print the expected commit (`grep 'commit ' */*.txt`).
- **Scripts:** `pairs.sh` from #71's branch; each side ran its own checkout's `run.sh`, which builds that checkout. All 72 runs exited 0, no failed request.
- **Machine:** the same 2-core cloud sandbox as the acceptances (Intel Xeon @ 2.30GHz, Linux 6.18), Postgres 16 on 127.0.0.1, Rust 1.97 with `--ignore-rust-version`. 30 s idle before every run, then until the 1-minute load average was at most 1 (`order.txt`).
- **Command:** `BENCH_MODES=durable BENCH_STRATEGIES=loose BENCH_FORMATS=messages BENCH_BUILD_FLAGS=--ignore-rust-version scripts/bench/pairs.sh BASE HEAD 12 OUT`, then `python3 scripts/bench/compare.py OUT --floor-ms 0.25`.
