# 5c task 4: what one loopback callout costs (2026-12-14)

The plan's second bench for task 4: one run with a `policy` callout configured, reported as its cost and not judged against the bar. (The first, sixteen pairs with no callout, is in [`../2026-12-14-5c-task4/`](../2026-12-14-5c-task4/README.md).)

- **Gateway:** `m05c-task-04-policy-slot` at 6a85c8d (the release build `run.sh` makes; the later commit adds only the bench option, under `scripts/`).
- **Callout:** `scripts/bench/callout.py` on loopback, answering every call `200 {"decision": "allow"}`; one `[[extensions]]` entry, `metadata` (no identity or prompt read), no signing, `timeout_ms = 1000`. Configured by `BENCH_CALLOUT=1`.
- **Runs:** `scripts/bench/run.sh` at its defaults (both modes, both strategies, both formats, 3,000 timed requests per side, 4 threads, 300 warmup, 3 rounds), `BENCH_CALLOUT=0` and `1` interleaved: off 1, 3, 5, 7 and on 4, 6, 8, with 5 s between runs. Raw lines: `<n>-off.jsonl` and `<n>-on.jsonl`, each run's printed output beside it. The gateway logs aren't kept: about 7 MB each, and nothing failed.
- **Machine:** the cloud sandbox Engineering runs in: Intel Xeon @ 2.30 GHz, 2 cores, Linux 6.18; Postgres 16 on the same machine. Python, the stub, the callout and Garmr all share those two cores, so these numbers are this machine's. Compare off against on, not against other folders.

## Result

Median of each side's per-run overhead (gateway minus stub, ms):

| run | format | runs off/on | overhead p50 off → on | overhead p99 off → on | callout's cost p50 / p99 | failed |
|---|---|---|---|---|---|---|
| durable/strict | messages | 4/3 | 5.69 → 6.64 | 11.15 → 12.07 | +0.96 / +0.92 ms | 0 |
| durable/strict | chat | 4/3 | 6.05 → 6.41 | 11.15 → 10.91 | +0.36 / −0.24 ms | 0 |
| durable/loose | messages | 4/3 | 0.96 → 1.51 | 2.81 → 3.53 | +0.55 / +0.72 ms | 0 |
| durable/loose | chat | 4/3 | 0.91 → 1.58 | 3.00 → 3.52 | +0.67 / +0.52 ms | 0 |
| ephemeral/strict | messages | 4/3 | 0.32 → 0.79 | 0.59 → 1.20 | +0.48 / +0.62 ms | 0 |
| ephemeral/strict | chat | 4/3 | 0.31 → 0.75 | 0.57 → 1.21 | +0.44 / +0.63 ms | 0 |
| ephemeral/loose | messages | 4/3 | 0.35 → 0.60 | 0.67 → 0.80 | +0.25 / +0.13 ms | 0 |
| ephemeral/loose | chat | 4/3 | 0.28 → 0.63 | 0.47 → 1.08 | +0.35 / +0.61 ms | 0 |

So one loopback callout adds about 0.3 to 1 ms at the median and at p99, in every mode. That is one HTTP round trip to a local Python server plus building the projection. A negative p99 difference means the difference is inside run-to-run noise. No request failed with the callout configured. With the callout, every cell still meets the PRD targets `run.sh` prints (loose p99 under 10 ms, strict under 50 ms). A real callout's cost is its own latency on top, bounded by its `timeout_ms`.

## The runs set aside

`nagle-artefact/` holds runs 2 and 4 (4 cut short) from the first version of `callout.py`: about 43.5 ms on every request, the loose cells missing their target. That was the fixture, not Garmr. Python's `BaseHTTPRequestHandler` writes the headers and the body separately, and with Nagle's algorithm on, Linux held the body until the client's delayed ACK, about 40 ms. `scripts/stub-upstream.py` met the same thing and sets `disable_nagle_algorithm`. `callout.py` now sets it too, and runs 4 to 8 are the result. Garmr's callout client already sets `TCP_NODELAY` (reqwest's default). A callout service written the same way would cost its callers 40 ms a call, so `docs/callouts.md` gets a line in task 6.
