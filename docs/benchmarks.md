# Benchmarks

How much latency Garmr adds to a request, measured so anyone can rerun it. The PRD's targets are for the gateway's own time, excluding the provider's:

| Enforcement | Target (p99 added latency) |
|---|---|
| `loose` (soft cap: refuse only a used-up budget) | under 5 ms |
| `strict` (hard cap: a durable reservation in Postgres before sending) | under 20 ms |

This is not a CI gate yet: milestone 5 adds one.

## Method

`scripts/bench/run.sh` runs everything on one machine, with no real provider and no real key:

1. **The upstream** is `scripts/stub-upstream.py`, a stdlib-only fake of Anthropic's Messages API and OpenAI's Chat Completions. It answers at once (unless `BENCH_DELAY_MS` is set) with fixed, small token counts, in the shapes the real APIs use. Garmr reaches it through each provider's `base_url`: `anthropic` (built-in catalog) and `openai` (built-in catalog).
2. **The gateway** is the release build (`cargo build --release`). It runs in durable mode: a fresh Postgres database per enforcement strategy (`garmr_bench_<strategy>_<pid>`, dropped afterwards), migrated and seeded at startup. The seed has one org, team, member and key, a budget at each level (org monthly, team daily, member daily; large enough never to refuse), and the org's `[[policies]]` set to `strict` or `loose`. So every request takes the real path: authentication, admission against nine spend counters, the send, metering, settlement through the ledger writer, and the usage log line (`RUST_LOG=info`).
3. **The load** comes from `scripts/bench/load.py`, a small stdlib-only Python client. `oha` would also do, but one client everywhere keeps runs comparable between machines, and it needs nothing installed. Each client thread keeps one keep-alive connection. A request's latency runs from sending it to reading the last byte of the response. The request is a fixed, non-streamed one per format: `claude-opus-5-5` on `/v1/messages`, `gpt-6-astra` on `/v1/chat/completions`, each with `max_tokens` 64.
4. **The overhead** is the gateway's percentile minus the same percentile measured straight to the stub, with the same client, the same request and the same concurrency. The client's own cost and the stub's time cancel out; what is left is Garmr's work plus the extra local hop. The two sides run in alternating rounds (direct, gateway, direct, and so on: 3 rounds by default), so a change in the machine's load during a run hits both sides alike.
5. **Defaults:** 3,000 timed requests per side and format, after 300 untimed warmup requests per side; 4 client threads; strict, then loose; both formats. A run meets its target if the p99 overhead is under it and no timed request failed. Failures (any status but 200) are counted, left out of the percentiles and shown in the report.

What it does not measure:

- **Streams.** The requests are not streamed. Time to the first byte of a stream gets the same admission work, so its overhead should be close, but this run does not show it.
- **Many members.** One key sends everything. Under `strict` that is the worst case: each request locks its member's, team's and org's spend counters in one transaction, so one member's concurrent requests queue on the same rows (by design: that is what keeps a hard cap from being overshot). Members of one team still share the team and org rows, so spreading the load over keys helps less than it seems.
- **Ephemeral mode.** Not built yet (milestone 4b Task 2). `BENCH_MODES=ephemeral` stops with a pointer; the TODO hook is `start_ephemeral` in `run.sh`.

## Running it

```sh
docker compose up -d --wait postgres     # or any Postgres whose user may create databases
scripts/bench/run.sh                     # durable mode, strict and loose, both formats
```

It needs `python3`, `psql`, `curl` and `cargo`. `DATABASE_URL` defaults to the one in `.cargo/config.toml`. Settings come from the environment:

| Variable | Default | Meaning |
|---|---|---|
| `BENCH_MODES` | `durable` | `ephemeral` once Task 2 lands |
| `BENCH_STRATEGIES` | `strict loose` | The seed's org policy |
| `BENCH_FORMATS` | `messages chat` | `/v1/messages`, `/v1/chat/completions` |
| `BENCH_REQUESTS` | `3000` | Timed requests per side and format |
| `BENCH_CONCURRENCY` | `4` | Client threads, one connection each |
| `BENCH_WARMUP` | `300` | Untimed requests per side first |
| `BENCH_ROUNDS` | `3` | Alternating direct and gateway rounds |
| `BENCH_DELAY_MS` | `0` | The stub's wait before each answer |
| `BENCH_OUT` | `target/bench/results-<time>.jsonl` | One JSON line per measurement. Each run's gateway log is kept beside it, for diagnosis (Garmr's logs never hold keys or prompts). |

It prints the machine (CPU, cores, memory, OS), the load averages before and after, and a table. It exits 0 if every run met its target, 2 if one missed, and 1 if something failed. To report a single results file again: `python3 scripts/bench/load.py report target/bench/<file>.jsonl`.

For numbers worth comparing, run it on an otherwise idle machine, twice, and check that the two runs agree.

## Results

### 2026-11-15, Apple M1 Max, taken under heavy load

**These numbers were taken on a busy machine and are not a clean baseline.** Seven other builds and test suites were running on the same machine, and their `#[sqlx::test]` databases shared the same Postgres. The load averages are given with each run, on a machine with 10 cores.

- **Machine:** Apple M1 Max (8 performance and 2 efficiency cores), 64 GiB, macOS 26.6.2 (Darwin 25.6.0), from `sysctl machdep.cpu.brand_string hw.ncpu hw.memsize`.
- **Software:** Garmr at `7eddab9` plus the benchmark scripts, release build, rustc 1.99.1. Python 3.15.2.
- **Postgres:** 17.11 (`postgres:17-alpine`) in the compose container under Docker Desktop, so every round trip crosses the Docker VM's network. The PRD's targets assume a Postgres round trip of at most 1 ms.

**Run A** (defaults: 4 threads; load averages 13.7, 25.0, 38.2 before and 14.2, 24.0, 37.4 after):

| Strategy | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Target | Met |
|---|---|---|---|---|---|---|
| strict | messages | 0.45 / 1.13 | 9.38 / 43.49 | 8.94 / 42.36 | < 20 | no |
| strict | chat | 0.47 / 1.10 | 10.41 / 34.42 | 9.94 / 33.32 | < 20 | no |
| loose | messages | 0.47 / 1.02 | 1.90 / 3.72 | 1.43 / 2.69 | < 5 | yes |
| loose | chat | 0.48 / 1.11 | 1.96 / 4.20 | 1.48 / 3.09 | < 5 | yes |

**Run B** (the same, straight after; load averages 14.2, 24.0, 37.4 before and 14.7, 23.4, 36.8 after):

| Strategy | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Target | Met |
|---|---|---|---|---|---|---|
| strict | messages | 0.47 / 1.14 | 11.29 / 23.13 | 10.81 / 22.00 | < 20 | no |
| strict | chat | 0.45 / 1.14 | 10.07 / 29.35 | 9.62 / 28.21 | < 20 | no |
| loose | messages | 0.47 / 1.16 | 2.21 / 5.19 | 1.74 / 4.04 | < 5 | yes |
| loose | chat | 0.40 / 0.89 | 1.68 / 4.32 | 1.28 / 3.42 | < 5 | yes |

**Run C** (one thread, `BENCH_CONCURRENCY=1 BENCH_REQUESTS=1500`, straight after; load averages 14.6, 23.1, 36.5 before and 14.9, 22.4, 35.8 after):

| Strategy | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Target | Met |
|---|---|---|---|---|---|---|
| strict | messages | 0.16 / 0.46 | 4.29 / 12.21 | 4.13 / 11.74 | < 20 | yes |
| strict | chat | 0.13 / 0.22 | 3.68 / 11.14 | 3.55 / 10.91 | < 20 | yes |
| loose | messages | 0.19 / 0.44 | 2.02 / 4.95 | 1.83 / 4.51 | < 5 | yes |
| loose | chat | 0.19 / 0.58 | 1.63 / 2.91 | 1.44 / 2.33 | < 5 | yes |

No request failed in runs A, B or C, and the gateway logged no warning or error.

**Do the runs agree?**

- **The medians do.** The overhead p50 is 1.3 to 1.7 ms for `loose` and 8.9 to 10.8 ms for `strict` in both runs.
- **`loose` p99 agrees** within about 1.4 ms (2.7 to 4.0 ms), and meets its target in both.
- **`strict` p99 does not.** It was 42 and 33 ms in run A, then 22 and 28 ms in run B. The tail is the part a busy machine moves most.

**What the numbers say, for now:**

- **`loose` meets its target here**, even under load, at 4 threads and at 1.
- **`strict` meets its target at 1 thread** (p99 about 11 ms), and misses it at 4 threads on one key. Most of that is queueing: the four requests wait on the same counter rows, so a request's latency includes the reservations ahead of it. The p50 (about 4 ms alone, about 10 ms at 4 threads) shows the effect.
- **Whether `strict` meets 20 ms p99 at moderate concurrency on an idle machine** with a local Postgres is still open. Run the benchmark on a quiet machine (and ideally Postgres outside Docker Desktop) before reading these numbers as Garmr's.

An earlier run at about 4 times the load (load averages 75 to 95) showed what happens past that point. Some `strict` reservations took longer than `reserve_timeout_ms` (250 ms by default) and were refused with a retryable 503 ("budget store unavailable"): 76 of 3,000 timed requests, and 23 of 300 warmup ones. The `loose` p99 overhead rose to about 100 ms. Those numbers are not tabled.
