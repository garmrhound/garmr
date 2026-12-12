# Bench acceptance for 5a slice 5 (#71) after the writer fix, 2026-12-10: still misses in three durable cells

The second sixteen-pair acceptance for #71, at the commit that batches the decision writer (755ba3c), in a folder of its own. The first, at 559c382, is in [`../2026-12-10-slice5/`](../2026-12-10-slice5/) and missed all four durable cells. This one misses three. Reported as measured: the count was fixed before the first run and no run was added or dropped after the result was seen.

- **Base:** 276a28c (main, with #66).
- **Head:** 755ba3c (#71: the decision writer gathers up to 50 ms of requests into one insert and commits with `synchronous_commit = off`).
- **Machine, load, order, scripts and the one local change:** as in [`../2026-12-10-slice5/README.md`](../2026-12-10-slice5/README.md): the same 2-core sandbox, Postgres 16.15, Rust 1.97 with `--ignore-rust-version`, `run.sh` defaults in both modes, head's `run.sh` (durable runs serve `[admin]`, so the decision insert is on) copied into the base checkout, #68's `pairs.sh` and `compare.py`. The 1-minute load average was 0.86 to 1.00 before each run. **All 32 runs exited 0** (`order.txt`), no failed request.
- **Decisions stored:** every head durable run printed between 6,550 and 6,600 records stored of 6,600 requests; 23 of 32 printed all 6,600. The rest are requests whose decisions were still in the writer's 50 ms window when `run.sh` stopped the gateway, which the store allowed at 755ba3c (a record can be missing; nothing waited for it at shutdown then; the next push gave the writer a bounded flush at shutdown).
- **Commands:** as before, into `docs/benchmarks/runs/2026-12-10-slice5-batched`.

Files: `base-NN.jsonl` and `head-NN.jsonl` are each run's raw result lines; `*.txt` is each run's printed output, which names the commit measured. The gateways' logs are not kept.

**The head outputs name the wrong commit.** Every `head-NN.txt` here prints `commit 559c382fe838`, the first acceptance's head, not 755ba3c. The stamp is stale, not the code: `build.rs` reads the commit when it runs, and it watches only `.git/HEAD` and `packed-refs`, so moving a branch whose ref was packed (the next commit writes a loose ref) doesn't rerun it, and the binary rebuilt for 755ba3c kept 559c382's stamp (the Reviewer reproduced this in a scratch project). The record counts show 755ba3c's code ran: nine head runs stored fewer than 6,600 records, which only 755ba3c's 50 ms gather explains (559c382 wrote each request's row as it ended). The folder can't prove it beyond that. The confirming run is built with `GARMR_GIT_COMMIT` set to each checkout's `HEAD`, and its outputs checked against it; the stamp's fix is its own pull request (the 5a plan's Review follow-ups).

## Result

The bar (the 5a plan's Acceptance line, 2026-12-08): each cell's overhead p99 median no more than 5% or 0.25 ms slower than main's, whichever is larger. `compare.py` exits 2.

```
overhead_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower or 0.25 ms, whichever is larger

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 11.13 (9.96–12.55) | 12.17 (10.70–13.13) | +9.3% | **no** |
| durable/strict | chat | 16/16 | 11.63 (11.02–12.50) | 12.10 (10.71–12.93) | +4.0% | yes |
| durable/loose | messages | 16/16 | 2.89 (2.61–3.33) | 3.41 (3.08–3.58) | +17.9% | **no** |
| durable/loose | chat | 16/16 | 2.95 (2.74–3.46) | 3.36 (3.16–3.53) | +13.8% | **no** |
| ephemeral/strict | messages | 16/16 | 0.54 (0.43–0.65) | 0.59 (0.49–0.70) | +10.3% | yes |
| ephemeral/strict | chat | 16/16 | 0.69 (0.38–0.83) | 0.47 (0.35–0.58) | -31.0% | yes |
| ephemeral/loose | messages | 16/16 | 0.61 (0.49–0.71) | 0.57 (0.39–0.73) | -6.9% | yes |
| ephemeral/loose | chat | 16/16 | 0.61 (0.42–0.81) | 0.66 (0.39–0.86) | +8.3% | yes |

failed requests: 0 (base: 0, head: 0)
```

For completeness, gateway p99 (the latency a client sees; not the bar's measure):

```
gateway_ms p99 in ms, medians over runs, interquartile range in brackets; bar: no more than 5% slower

| cell | format | runs (base/head) | base p99 median (IQR) | head p99 median (IQR) | change | within the bar |
|---|---|---|---|---|---|---|
| durable/strict | messages | 16/16 | 12.81 (11.44–14.45) | 13.94 (12.50–14.88) | +8.8% | **no** |
| durable/strict | chat | 16/16 | 13.44 (12.48–14.29) | 14.53 (13.21–15.04) | +8.2% | **no** |
| durable/loose | messages | 16/16 | 5.05 (4.68–5.21) | 5.40 (5.13–5.50) | +6.9% | **no** |
| durable/loose | chat | 16/16 | 5.09 (4.48–5.28) | 5.10 (4.69–5.42) | +0.2% | yes |
| ephemeral/strict | messages | 16/16 | 2.31 (2.03–2.57) | 2.07 (1.80–2.47) | -10.1% | yes |
| ephemeral/strict | chat | 16/16 | 2.12 (1.78–2.59) | 2.31 (1.82–2.45) | +9.0% | **no** |
| ephemeral/loose | messages | 16/16 | 2.18 (1.71–2.46) | 1.95 (1.78–2.34) | -10.5% | yes |
| ephemeral/loose | chat | 16/16 | 2.26 (1.77–2.64) | 2.14 (1.69–2.51) | -5.5% | yes |

failed requests: 0 (base: 0, head: 0)
```

Every run met the PRD's absolute targets (p99 under 50 ms strict, under 10 ms loose).

## Reading

Against the first acceptance, the durable cells' cost fell from +0.9 to +1.6 ms (strict) and +0.65 to +0.9 ms (loose) to +0.5 to +1.0 ms (strict) and +0.4 to +0.5 ms (loose), and durable/strict chat is now within the bar. What is left is storing the rows at all: on this machine Postgres, the gateway, the stub and the load client share two cores, so the insert's CPU (about 3,300 JSON rows and their index entries per format and run) competes with the request path. The ephemeral cells, which build the same decision rows and store none, stay within the bar. Whether the slice merges with this cost, with the store off by default, or after more work is Product's call (decision `engineering-20261210-decision-store-cost` on Garmr HQ).
