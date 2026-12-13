# The accept loop against 535c6fe, 2026-12-13 (reporting only)

The accept loop's plan (its acceptance, from Product's directive of 13 December) reports every cell against 535c6fe, the `main` before #71, as well as against `main`, so the relative bar (judged commit by commit against `main`) cannot quietly ratchet; and if durable/loose chat is over 5% and 0.25 ms against 535c6fe a second time, its cause must be found before 5c's first pull request. This is that report, a sixteen-pair session run straight after the acceptance session against `main` ([`../2026-12-13-accept-loop/`](../2026-12-13-accept-loop/README.md)). It judges nothing; it was declared final before its first run, and no run was added or dropped after the result was seen.

**Result: all eight cells are within 5% or 0.25 ms of 535c6fe. Durable/loose chat, the cell that was +0.33 ms on 2026-12-12, is +0.01 ms (+0.1%) here,** so the condition does not trigger. The head contains everything since 535c6fe on `main` (#71 to #78, without #79) plus the accept loop; #79's own closing bench is separate. The ephemeral cells move by up to 22% either way from bases of 0.74 to 0.89 ms, all within the 0.25 ms floor. No request failed.

- **Base:** 535c6fe (main before #71, with #68 and #69). Head's `scripts/bench/run.sh` was copied into the base checkout, as in the 2026-12-10 and 2026-12-12 sessions, so both sides serve `[admin]` in durable mode; the base has no decision table, so its outputs say `decision records not read`.
- **Head:** e1dd956 (branch `m05a-accept-loop`), the same binary as the acceptance session.
- **Every output names the commit it measured:** all sixteen `base-NN.txt` print `commit 535c6fee66b2` and all sixteen `head-NN.txt` print `commit e1dd956d1032`; storage off on the head side (`decisions: 0 decision records stored`).
- **Machine, load and order:** as in the acceptance session's README (2-core Xeon @ 2.10GHz, Linux 6.18, Postgres 16.15 over TCP on 127.0.0.1, Python 3.13, Rust 1.97 with `--ignore-rust-version`; `run.sh` defaults; odd pairs base first, even pairs head first). 1-minute load 0.92 to 1.00 before each run, median 0.97. All 32 runs exited 0. 01:57 to 02:33 UTC. The `*.gateway.log` files were deleted before committing.
- **Commands:**

```sh
DATABASE_URL=postgres://garmr:garmr-dev-only@127.0.0.1:5432/garmr RUSTUP_TOOLCHAIN=stable \
  BENCH_BUILD_FLAGS=--ignore-rust-version scripts/bench/pairs.sh ../bench-pre71 ../bench-head 16 out
python3 scripts/bench/compare.py out --floor-ms 0.25
python3 scripts/bench/compare.py out --metric gateway_ms
```

## Tables

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 13.12 (12.11–13.41) | 12.12 (11.90–12.93) | -7.7% | yes |
| durable/strict | chat | 16/16 | 12.87 (12.29–13.38) | 12.70 (12.42–13.15) | -1.3% | yes |
| durable/loose | messages | 16/16 | 3.21 (2.78–3.49) | 3.21 (3.03–3.61) | +0.0% | yes |
| durable/loose | chat | 16/16 | 3.35 (3.23–3.52) | 3.36 (3.02–3.56) | +0.1% | yes |
| ephemeral/strict | messages | 16/16 | 0.89 (0.74–1.01) | 0.69 (0.66–0.93) | -22.4% | yes |
| ephemeral/strict | chat | 16/16 | 0.83 (0.69–0.97) | 0.83 (0.75–0.93) | -0.2% | yes |
| ephemeral/loose | messages | 16/16 | 0.74 (0.63–0.83) | 0.84 (0.67–0.92) | +13.1% | yes |
| ephemeral/loose | chat | 16/16 | 0.75 (0.55–0.92) | 0.59 (0.54–0.92) | -21.2% | yes |

failed requests: 0 (base: 0, head: 0)
```

```
gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 15.00 (13.97–15.58) | 14.22 (14.08–14.95) | -5.2% | yes |
| durable/strict | chat | 16/16 | 14.87 (14.37–15.37) | 14.64 (14.42–15.02) | -1.5% | yes |
| durable/loose | messages | 16/16 | 5.38 (5.15–5.52) | 5.43 (5.12–5.56) | +0.9% | yes |
| durable/loose | chat | 16/16 | 5.37 (5.20–5.58) | 5.31 (5.24–5.42) | -1.2% | yes |
| ephemeral/strict | messages | 16/16 | 2.62 (2.43–2.75) | 2.53 (2.41–2.72) | -3.5% | yes |
| ephemeral/strict | chat | 16/16 | 2.66 (2.51–2.79) | 2.54 (2.45–2.65) | -4.4% | yes |
| ephemeral/loose | messages | 16/16 | 2.57 (2.45–2.68) | 2.54 (2.45–2.74) | -1.3% | yes |
| ephemeral/loose | chat | 16/16 | 2.53 (2.44–2.59) | 2.57 (2.30–2.70) | +1.7% | yes |

failed requests: 0 (base: 0, head: 0)
```
