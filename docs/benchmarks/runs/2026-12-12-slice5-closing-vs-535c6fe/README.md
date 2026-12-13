# Slice 5's cumulative cost against the main before #71, 2026-12-12 (reporting only)

Product's first condition on `engineering-20261210-default-off-bench`: slice 5's closing bench also reports each cell against 535c6fe, the main before #71, so the relative bar (judged commit by commit against main) cannot quietly ratchet. This is that report: a sixteen-pair session, 535c6fe against slice 5's final head 7406dec, run straight after the acceptance session ([`../2026-12-12-slice5-closing/`](../2026-12-12-slice5-closing/README.md), main 8cd5c36 against the same head: every cell within the bar). It judges nothing; it was declared final before the first run, and no run was added or dropped after the result was seen.

**Result: seven of eight cells within 5% or 0.25 ms of 535c6fe; durable/loose chat is +0.33 ms (+11.1%), 0.08 ms past the 0.25 ms floor**, with interquartile ranges that overlap (2.89–3.29 against 3.01–3.41). Read beside the acceptance session, measured on the same machine minutes earlier: there head's median in this cell was 2.99 ms, here 3.28 ms, so the head binary's own figure moved 0.29 ms between two sessions, about the size of this difference. In #71's final run (`../2026-12-10-slice5-final/`, 535c6fe against #71's head) the same cell was −5.8%. Both facts are reported; neither is offered as the cause. The ephemeral cells are larger in percent (+14% to +37%) but within the 0.25 ms floor, from a base of 0.43 to 0.54 ms.

- **Base:** 535c6fe (main before #71, with #68 and #69). Head's `scripts/bench/run.sh` was copied into the base checkout, as in #71's acceptances, so both sides serve `[admin]` in durable mode; the base has no decision table.
- **Head:** 7406dec (branch `m05a-task-05c-alias-check`).
- **Every output names the commit it measured:** all sixteen `base-NN.txt` print `commit 535c6fee66b2`; all sixteen `head-NN.txt` print `commit 7406dec5520a`. Storage off on the head side (`decisions: 0 decision records stored`).
- **Machine, load and order:** as in the acceptance session's README (2-core Xeon @ 2.30GHz, Linux 6.18, Postgres 16.15 over TCP on 127.0.0.1, Python 3.13, Rust 1.97 with `--ignore-rust-version`; `run.sh` defaults; odd pairs base first, even pairs head first). 1-minute load 0.93 to 1.00 before each run, median 0.96. **All 32 runs exited 0**, no failed request. 03:23 to 03:58 UTC.
- **Commands:**

```sh
RUSTUP_TOOLCHAIN=stable BENCH_BUILD_FLAGS=--ignore-rust-version scripts/bench/pairs.sh ../pre71 ../head 16 out
python3 scripts/bench/compare.py out --floor-ms 0.25
python3 scripts/bench/compare.py out --metric gateway_ms
```

## Tables

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 12.61 (11.74–13.74) | 12.48 (12.03–14.20) | -1.0% | yes |
| durable/strict | chat | 16/16 | 12.68 (11.39–13.89) | 11.99 (11.41–13.62) | -5.4% | yes |
| durable/loose | messages | 16/16 | 3.26 (2.74–3.59) | 3.09 (2.57–3.43) | -5.2% | yes |
| durable/loose | chat | 16/16 | 2.95 (2.89–3.29) | 3.28 (3.01–3.41) | +11.1% | **no** |
| ephemeral/strict | messages | 16/16 | 0.49 (0.36–0.69) | 0.60 (0.40–0.73) | +20.5% | yes |
| ephemeral/strict | chat | 16/16 | 0.43 (0.34–0.59) | 0.59 (0.43–0.68) | +36.9% | yes |
| ephemeral/loose | messages | 16/16 | 0.54 (0.37–0.73) | 0.62 (0.54–0.71) | +13.8% | yes |
| ephemeral/loose | chat | 16/16 | 0.48 (0.36–0.69) | 0.57 (0.39–1.03) | +17.5% | yes |

failed requests: 0 (base: 0, head: 0)
```

```
gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 14.55 (13.87–15.74) | 14.51 (13.74–16.43) | -0.3% | yes |
| durable/strict | chat | 16/16 | 14.93 (13.64–15.98) | 14.13 (13.12–15.51) | -5.4% | yes |
| durable/loose | messages | 16/16 | 5.10 (4.73–5.67) | 5.03 (4.66–5.72) | -1.3% | yes |
| durable/loose | chat | 16/16 | 4.91 (4.79–5.20) | 5.22 (4.82–5.59) | +6.3% | **no** |
| ephemeral/strict | messages | 16/16 | 2.13 (2.03–2.45) | 2.56 (2.10–2.73) | +20.2% | **no** |
| ephemeral/strict | chat | 16/16 | 1.88 (1.79–2.06) | 2.32 (1.98–2.78) | +23.7% | **no** |
| ephemeral/loose | messages | 16/16 | 2.37 (1.81–2.56) | 2.15 (1.89–2.56) | -9.1% | yes |
| ephemeral/loose | chat | 16/16 | 2.16 (1.71–2.57) | 2.23 (1.96–2.68) | +3.2% | yes |

failed requests: 0 (base: 0, head: 0)
```
