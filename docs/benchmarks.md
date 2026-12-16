# Benchmarks

How much latency Garmr adds to a request, measured so anyone can rerun it. The PRD's targets are for the gateway's own time, excluding the provider's, per request, one request at a time on a budget, with a Postgres round trip of 1 ms or less:

| Enforcement | Target (p99 added latency) |
|---|---|
| `loose` (soft cap: refuse only a used-up budget) | under 10 ms |
| `strict` (hard cap: a durable reservation in Postgres before sending) | under 50 ms |

**Changed 2026-11-17.** The targets were raised on 2026-11-17 from 5 ms (soft cap) and 20 ms (hard cap), because the gateway's overhead is small against LLM call times (the PRD's Success Metrics). The results taken before that day are unchanged; their Target and Met columns, and the notes under them, now judge them against the new targets.

This is not a CI gate yet: milestone 5 adds one.

The [gateway audit](audit.md) uses the same setup to measure overshoot at a cap and cost accuracy instead of latency.

**Rerun at a public commit (2026-12-01).** The current results come from five runs at `c0894d8` on a small cloud machine, named below, with the raw result files in [`benchmarks/runs/2026-12-01-c0894d8/`](benchmarks/runs/2026-12-01-c0894d8/). They are not comparable with the earlier results further down: those were taken on another machine, before this repository's public history begins (one commit they name, `7eddab9`, is not in it; `4193f29`, `8c2bceb` and `c388d12` are, and "PR #22" there is a pull request on the earlier repository), and are kept as they were recorded.

## Method

`scripts/bench/run.sh` runs everything on one machine, with no real provider and no real key:

1. **The upstream** is `scripts/stub-upstream.py`, a stdlib-only fake of Anthropic's Messages API and OpenAI's Chat Completions. It answers at once (unless `BENCH_DELAY_MS` is set) with fixed, small token counts, in the shapes the real APIs use. Garmr reaches it through each provider's `base_url`: `anthropic` (built-in catalog) and `openai` (built-in catalog).
2. **The gateway** is the release build (`cargo build --release`). It runs in each mode in turn, with the same seed: one org, team, member and key, a budget at each level (org monthly, team daily, member daily; large enough never to refuse), and the org's `[[policies]]` set to `strict` or `loose`.
   - **Durable:** a fresh Postgres database per enforcement strategy (`garmr_bench_<strategy>_<pid>`, dropped afterwards), migrated and seeded at startup (`[database] seed_file`). Every request takes the real path: authentication, admission against twelve spend counters in Postgres, the send, metering, settlement through the ledger writer, and the usage log line (`RUST_LOG=info`). It also serves the admin API on a port of its own (`[admin]`, with a throwaway `GARMR_ADMIN_TOKEN`), as a production gateway with `[admin]` does. Decision storage is off by default (5a slice 5: `decision_retention_days = 0`); `BENCH_DECISION_DAYS=7` turns it on to measure its cost. Each durable run prints how many decision records it stored (0 with storage off), or `no decision store` for a commit from before slice 5.
   - **Ephemeral:** no `DATABASE_URL`; the seed is loaded into memory (`GARMR_SEED_FILE`, with `GARMR_ALLOW_EPHEMERAL=1` since a config file is used). The same path, with admission and settlement against the in-memory counters and no ledger. It shows Garmr's own work without a database round trip.
3. **The load** comes from `scripts/bench/load.py`, a small stdlib-only Python client. `oha` would also do, but one client everywhere keeps runs comparable between machines, and it needs nothing installed. Each client thread keeps one keep-alive connection. A request's latency runs from sending it to reading the last byte of the response. The request is a fixed, non-streamed one per format: `claude-opus-5-5` on `/v1/messages`, `gpt-6-astra` on `/v1/chat/completions`, each with `max_tokens` 64.
4. **The overhead** is the gateway's percentile minus the same percentile measured straight to the stub, with the same client, the same request and the same concurrency. The client's own cost and the stub's time cancel out; what is left is Garmr's work plus the extra local hop. The two sides run in alternating rounds (direct, gateway, direct, and so on: 3 rounds by default), so a change in the machine's load during a run hits both sides alike.
5. **Defaults:** 3,000 timed requests per side and format, after 300 untimed warmup requests per side; 4 client threads; durable, then ephemeral; strict, then loose; both formats. A run meets its target if the p99 overhead is under it and no timed request failed. Failures (any status but 200) are counted, left out of the percentiles and shown in the report.

What it does not measure:

- **Streams.** The requests are not streamed. Time to the first byte of a stream gets the same admission work, so its overhead should be close, but this run does not show it.
- **Many members.** One key sends everything. Under `strict` that is the worst case: each request locks its member's, team's and org's spend counters in one transaction, so one member's concurrent requests queue on the same rows (by design: that is what keeps a hard cap from being overshot). Members of one team still share the team and org rows, so spreading the load over keys helps less than it seems.

## Running it

```sh
docker compose up -d --wait postgres     # or any Postgres whose user may create databases
scripts/bench/run.sh                     # durable and ephemeral, strict and loose, both formats
```

It needs `python3`, `psql`, `curl` and `cargo`; only durable mode uses Postgres. `DATABASE_URL` defaults to the one in `.cargo/config.toml`. Settings come from the environment:

| Variable | Default | Meaning |
|---|---|---|
| `BENCH_MODES` | `durable ephemeral` | `durable` (Postgres) and/or `ephemeral` (in memory) |
| `BENCH_STRATEGIES` | `strict loose` | The seed's org policy |
| `BENCH_FORMATS` | `messages chat` | `/v1/messages`, `/v1/chat/completions` |
| `BENCH_REQUESTS` | `3000` | Timed requests per side and format |
| `BENCH_CONCURRENCY` | `4` | Client threads, one connection each |
| `BENCH_WARMUP` | `300` | Untimed requests per side first |
| `BENCH_ROUNDS` | `3` | Alternating direct and gateway rounds |
| `BENCH_DELAY_MS` | `0` | The stub's wait before each answer |
| `BENCH_TWO_ZONE` | `0` | `1`: durable runs set `[database] two_zone_strict`, so the hard cap admits from memory within its claims; the run's label gains `/two-zone`, and the script prints how many reserves the far zone admitted |
| `BENCH_CALLOUT` | `0` | `1`: every run configures one `policy` callout, `scripts/bench/callout.py` on loopback, which allows every request (a metadata entry, so plain `http` to loopback, no signing); the run's label gains `/callout`. It measures what calling a callout costs, compared with a run without it on the same machine, and is not judged against the bar (5c task 4) |
| `BENCH_OUT` | `target/bench/results-<time>.jsonl` | One JSON line per measurement. Each run's gateway log is kept beside it, for diagnosis (Garmr's logs never hold keys or prompts). |
| `BENCH_BUILD_FLAGS` | (none) | Extra flags for the release build, such as `--ignore-rust-version` on a machine that cannot install the minimum Rust version; say so beside the results |

It prints the machine (CPU, cores, memory, OS), the load averages before and after, the Garmr version and commit it measured, and a table. It exits 0 if every run met its target, 2 if one missed, and 1 if something failed. To report a single results file again: `python3 scripts/bench/load.py report target/bench/<file>.jsonl`.

For numbers worth comparing, run it on an otherwise idle machine, twice, and check that the two runs agree.

## Comparing two commits

A change that could cost latency is accepted on a comparison with `main`, not on one run: the bar and the run count are the 5a plan's Acceptance line (`.claude/plans/ai-gateway-m5a-kernel.plan.md`). Two scripts do it:

```sh
git worktree add ../bench-base main
git worktree add ../bench-head <branch>
scripts/bench/pairs.sh ../bench-base ../bench-head 16 docs/benchmarks/runs/<date>-<name>
python3 scripts/bench/compare.py docs/benchmarks/runs/<date>-<name>            # overhead p99, no more than 5% slower
python3 scripts/bench/compare.py docs/benchmarks/runs/<date>-<name> --floor-ms 0.25   # with a floor, if the plan sets one
```

- **`pairs.sh BASE HEAD PAIRS OUT`** runs `run.sh` in each checkout, alternately: odd pairs base then head, even pairs head then base, and the strategies' order flips with them. Fix `PAIRS` before the first run and never raise it after seeing a result. Before every run it sits idle for `BENCH_SETTLE_SECS` (30) and then waits, up to as long again, until the 1-minute load average is at most `BENCH_SETTLE_LOAD` (half the cores), so one run's tail does not load the next. `OUT` gets each run's raw lines (`<side>-NN.jsonl`), its printed output (`<side>-NN.txt`, which names the commit measured: `run.sh` builds with `GARMR_GIT_COMMIT` set to its checkout's `HEAD`, so don't export one for both sides), and `order.txt`: the two commits, the settle rule, and each run's start, end, exit status and load just before it. Other `BENCH_*` settings pass through to `run.sh`. `OUT` must be a new folder: one that already holds `order.txt` or a `base-*` or `head-*` file is refused before anything runs, so two sets are never mixed. After each run it checks the commit that run's binary names against its checkout's `HEAD`: a side measured at another commit (a stale `garmr version` stamp) stops the set there, noted in `order.txt`, exit 1. Delete the `*.gateway.log` files before committing the folder (hundreds of MB).
- **`compare.py OUT`** prints, per cell, each side's p99 median with its interquartile range, the change, and whether head is within the bar. The bar is one-sided, "no more than N% slower" (head may be any amount faster), the larger of `--pct` (5) percent of base's median and `--floor-ms` milliseconds (0). `--metric gateway_ms` compares the latency a client sees instead of the overhead. It exits 2 if a cell misses or any request failed on either side (it names the side: a side that drops requests can show a better p99), and 1, judging nothing, unless each side has exactly one run with result lines per pair `order.txt` names. `scripts/bench/compare-test.sh` tests both scripts' rules.

Commit the folder with a README beside the raw files: the two commits, the machine (CPU, cores, OS, Postgres and Rust versions, and any `BENCH_BUILD_FLAGS`), that the runs were back to back on that machine with the settle rule above and the range of load averages `order.txt` shows, the command lines, and `compare.py`'s table as printed. A result is reported as measured: no run is added or dropped after it is seen.

## Results

Every result on this page is the default path, `database.two_zone_strict` off (each hard-cap request reserved in Postgres), except the rows labelled **with two_zone_strict on**.

### Decision storage (5a slice 5): what turning it on costs

Decision storage (`[database] decision_retention_days` above 0, with `[admin]`) is off by default because storing each request's decisions costs latency in durable mode. Measured on the 2-core sandbox, sixteen interleaved pairs against main (276a28c), overhead p99 medians:

| cell | format | main | storage on (755ba3c) | storage off, the default (b4aa2da) |
|---|---|---|---|---|
| durable/strict | messages | 11.13 / 12.82 ms | 12.17 ms (+1.04) | 12.86 ms (+0.04) |
| durable/strict | chat | 11.63 / 12.79 ms | 12.10 ms (+0.47) | 12.37 ms (-0.42) |
| durable/loose | messages | 2.89 / 3.08 ms | 3.41 ms (+0.52) | 3.41 ms (+0.33) |
| durable/loose | chat | 2.95 / 3.19 ms | 3.36 ms (+0.41) | 3.29 ms (+0.10) |

Main's two figures are from each comparison's own base runs (the storage-on one first); each change is against its own base. The ephemeral cells store nothing in either case and are within the bar in both. With storage on, the insert's CPU shares two cores with Postgres, the stub and the load client; a machine with Postgres on its own host has not been measured. Raw results and full tables: [`runs/2026-12-10-slice5-batched/`](benchmarks/runs/2026-12-10-slice5-batched/README.md) (storage on) and [`runs/2026-12-10-slice5-default-off/`](benchmarks/runs/2026-12-10-slice5-default-off/README.md) (storage off, where durable/loose messages misses the 0.25 ms floor by 0.08 ms).

With storage off, the default path is not entirely free in durable mode on this machine. A final sixteen-pair run against main 535c6fe ([`runs/2026-12-10-slice5-final/`](benchmarks/runs/2026-12-10-slice5-final/README.md)) has durable/strict messages +0.67 ms (+5.1%, 0.01 ms over the bar) and durable/strict chat +0.50 ms, with durable/loose messages −0.12 ms; in the three earlier full sessions durable/loose messages was the cell about 0.3 ms slower. Run alone on an idle machine, durable/loose messages showed no cost ([`runs/2026-12-10-slice5-loose-messages-bisect/`](benchmarks/runs/2026-12-10-slice5-loose-messages-bisect/README.md)). Read it as a small cost of up to about 0.7 ms at p99 in a durable cell when the two cores are busy, against absolute targets of 10 ms (loose) and 50 ms (strict), not as noise.

Slice 5's closing bench, after parts 3b and 3c (an alias's hold at its dearest target, fallback before the first byte, and the retryable 503), storage off: against main 8cd5c36 every cell is within the bar ([`runs/2026-12-12-slice5-closing/`](benchmarks/runs/2026-12-12-slice5-closing/README.md)). Against 535c6fe, the main before #71, reported so the relative bar does not ratchet ([`runs/2026-12-12-slice5-closing-vs-535c6fe/`](benchmarks/runs/2026-12-12-slice5-closing-vs-535c6fe/README.md)), the whole slice is within 5% or 0.25 ms in seven cells, and durable/loose chat is +0.33 ms (2.95 to 3.28 ms, +11.1%), with overlapping interquartile ranges; the head's own median in that cell was 2.99 ms in the acceptance session run minutes before. In that session the slice's largest cumulative cost in any cell is that +0.33 ms; #71's final run above put #71 alone at up to +0.67 ms in another cell, so read the cumulative cost as a few tenths of a millisecond at p99 on this machine, varying by session.

Every durable result on this page was taken before 5a slice 5, so none of them stored decision records: the bench's durable gateway serves `[admin]` only from that slice on (see Method), and its runs print how many records they stored. Compare a later durable result with these knowing that.

### 2026-12-13, the accept loop, sixteen interleaved pairs, sandbox

Garmr's own accept loop (HTTP/1 only, the header-read timeout, the connection cap and the write stall guard on every connection) and the gateway's body deadline, at e1dd956, storage off: against `main` 027c099 every cell is within the bar, the largest change durable/loose messages at +0.18 ms (+5.5%, inside the 0.25 ms floor) ([`runs/2026-12-13-accept-loop/`](benchmarks/runs/2026-12-13-accept-loop/README.md)). Against 535c6fe, reported so the relative bar does not ratchet, every cell is within 5% or 0.25 ms, and durable/loose chat, +0.33 ms in slice 5's closing session on another machine, is +0.01 ms ([`runs/2026-12-13-accept-loop-vs-535c6fe/`](benchmarks/runs/2026-12-13-accept-loop-vs-535c6fe/README.md)).

### 2026-12-01, 2-core cloud machine, both modes, five runs

- **Machine:** Intel Xeon at 2.10 GHz, 2 cores, 7 GiB, Linux 6.18 (a cloud sandbox). The load client, the stub, the gateway and Postgres share the 2 cores. Load averages 1.9 before the first run and 3.6 after the fifth: the runs' own load, nothing else was running.
- **Software:** Garmr at `c0894d8` (main), with the stub fix below, release build. **Built with rustc 1.97.0 under `--ignore-rust-version`, below the crate's minimum of 1.98**, because this machine cannot download 1.98. Postgres 16.15 on the same machine, over TCP on 127.0.0.1 (the compose file and CI use 17). Python 3.13.
- **Defaults:** 4 threads, 3,000 timed requests per side and format, 3 rounds; run five times, back to back.
- **Raw files:** `run1.jsonl` to `run5.jsonl` in [`benchmarks/runs/2026-12-01-c0894d8/`](benchmarks/runs/2026-12-01-c0894d8/); `python3 scripts/bench/load.py report <file>` prints any one of them as a table. The gateways' logs are not kept (about 7 MB a run).

Five runs, not two, because the first three's p99 overheads differed by more than 25% between runs in some rows (all of them the sub-millisecond ephemeral ones). The table gives the median of the five and, in brackets, the lowest and highest.

| Run | Format | Overhead p50 (ms), median [range] | Overhead p99 (ms), median [range] | Target | Met (all five) |
|---|---|---|---|---|---|
| durable, strict | messages | 7.76 [7.59 to 8.25] | 17.13 [15.19 to 17.48] | < 50 | yes |
| durable, strict | chat | 7.97 [7.74 to 8.38] | 17.16 [16.44 to 18.51] | < 50 | yes |
| durable, loose | messages | 1.90 [1.80 to 1.93] | 4.20 [3.69 to 5.31] | < 10 | yes |
| durable, loose | chat | 1.96 [1.70 to 2.12] | 5.02 [4.32 to 5.69] | < 10 | yes |
| ephemeral, strict | messages | 0.47 [0.38 to 0.56] | 1.00 [0.67 to 2.25] | < 50 | yes |
| ephemeral, strict | chat | 0.41 [0.36 to 0.53] | 1.14 [0.42 to 1.34] | < 50 | yes |
| ephemeral, loose | messages | 0.49 [0.47 to 0.55] | 1.03 [0.78 to 1.61] | < 10 | yes |
| ephemeral, loose | chat | 0.41 [0.41 to 0.52] | 1.03 [0.53 to 1.46] | < 10 | yes |

No request failed in any run. The stub's own p99 was 1.8 to 3.0 ms.

- **Every target was met in all five runs**, on this machine. The highest p99 overhead of any run was 18.5 ms under `strict` (target 50 ms) and 5.7 ms under `loose` (target 10 ms).
- **Durable strict adds about 8 ms at p50:** the hold's transaction against a Postgres on the same two cores. Its p99 stayed between 15.2 and 18.5 ms across the five runs.
- **Ephemeral mode adds about 0.4 to 0.5 ms at p50** here. On two shared cores the gateway's work competes with the client and the stub; the ranges show how much that moves the p99.
- **This is one small machine.** It shows the targets met there, not how Garmr runs on yours: rerun it on your own hardware.

**The stub fix.** Until this run, `scripts/stub-upstream.py` wrote each answer's headers and body in two writes with Nagle's algorithm on. On Linux the body then waited for the client's delayed acknowledgement, about 40 ms per answer (macOS does not show it). Every request to the stub took about 44 ms, so each durable strict measurement took 68 s instead of 7 s, and the gateway saw about a tenth of the load: under `strict` its requests rarely queued on the same counter rows, which is most of what the hard cap's p99 measures. The stub now turns Nagle's algorithm off (`TCP_NODELAY`). The one run taken before the fix, at the same commit and on the same machine, is kept as `stalled-stub.jsonl` beside the others: its stub p50 was 44.0 ms and its durable strict p99 overhead 6.5 ms for Messages and 8.4 ms for Chat, against 17.1 and 17.2 ms with the fix. Earlier sandbox runs of the same kind, never published, had the same flaw. The [gateway audit](audit.md)'s runs of 2026-11-30 used the stub before the fix.

### 2026-12-04, one org's hard-cap admissions per second, `two_zone_strict` off (default) and with two_zone_strict on, on its branch (5a slice 3), sandbox, three runs

How many hard-cap requests one org gets through a gateway each second, far from its cap, at about a 1 ms round trip to Postgres. Before slice 3 each one waits its turn on the org's locked counter rows, so adding gateways doesn't raise this number; ADR 0007 put it at about 320 a second on another machine. This is a comparison of the setting off and on, on one machine, not a result to set against the other runs on this page.

- **Machine:** the same 2-core cloud sandbox as the run below (Intel Xeon @ 2.10 GHz, 7 GiB, Linux 6.18), shared, not idle. **Software:** Garmr at `fc415b6` on `m05a-task-03-far-zone-allowances`, the slice's branch before it was rebased, kept so the commit stays reachable (the same change reached `main` rebased, as #49's merge 6827846), release build with rustc 1.97 under `--ignore-rust-version`; Postgres 16.15 on the same machine, reached through the test's delay proxy (0.5 ms each way; measured round trip 1.43 to 1.49 ms).
- **Run:** `GARMR_TEST_PG_DELAY_US=500,500 cargo test --release --test overshoot capacity_strict_two_zone -- --ignored --nocapture --test-threads 1`, three times. One org with a $1,000,000 daily cap and 50 keys, a fake Anthropic in the same process, every step on a fresh gateway: off, then on, at each concurrency. With the setting on, the step starts once the far zone has opened (two resync intervals, then a claim, at the default 1 s interval) and that warm-up isn't timed. Raw tables: [`docs/benchmarks/runs/2026-12-04-two-zone-capacity/`](benchmarks/runs/2026-12-04-two-zone-capacity/).
- **Settled a second** counts each request until its settlement is written to Postgres, so it includes the ledger writer catching up. **Admitted a second** stops when the last answer is sent.

| Requests at once | Settled a second, off (default) | Settled a second, with two_zone_strict on | Admitted from memory, on | Admission p99 (ms), off / on |
|---|---|---|---|---|
| 1 | 76 to 77 | 1,484 to 1,908 | every request | 17.09 to 21.81 / 0.01 to 0.03 |
| 4 | 147 to 151 | 2,148 to 2,378 | every request | 40.29 to 49.97 / 0.02 to 0.03 |
| 16 | 155 to 157 | 2,501 to 2,514 | every request | 187.66 to 189.95 / 0.01 to 0.02 |
| 64 | 158 to 163 | 1,964 to 2,449 | every request | 461.54 to 504.60 / 0.02 to 0.03 |

- **Off, one org stops at about 160 a second here.** Adding requests at once only lengthens the queue for its counter rows: the admission p99 grows from 17 ms to about 0.5 s. One run turned 3 of 800 requests away with a 503 at 64 at once. That is about half the 320 a second ADR 0007 quotes, which was measured on another machine.
- **On, about 1,500 to 2,500 a second, 12 to 25 times off on the same machine,** and above the 320 that slice 3 had to beat. Every timed request was admitted from memory, with no Postgres round trip before it was sent (admission p99 under 0.05 ms). Every request was answered with 200.
- **On, the ledger writer is the limit.** Each request admitted from memory writes its `reserve` with its settlement, so the settlement queue grew to about 700 (of 16,384 by default) while the requests were answered faster than they were written. The admitted rate (6,000 to 19,000 a second) is how fast the fake upstream answered, not something to plan with. A sustained load above the writer's rate fills the queue and is then turned away with retryable 503s, as it would be with the setting off.
- **Not measured:** several gateways at once, Postgres on another machine, and a budget near its cap, where requests take the Postgres path again.

### 2026-12-04, `two_zone_strict` off (default) and with two_zone_strict on, on its branch (5a slice 3), sandbox, three interleaved pairs

What `database.two_zone_strict` changes for the hard cap far from its caps, measured before slice 3's pull request. This is a comparison of the setting off and on, on one machine, not a result to set against the other runs on this page.

- **Machine:** a 2-core cloud sandbox (Intel Xeon @ 2.30 GHz, Linux 6.18), shared, not idle. **Software:** Garmr at `2422493` on `m05a-task-03-far-zone-allowances`, the slice's branch before it was rebased, kept so the commit stays reachable (the same change reached `main` rebased, as #49's merge 6827846), release build with rustc 1.97 under `--ignore-rust-version` (1.98 couldn't be installed there); Postgres 16 on the same machine. The stub had #41's change (Nagle's algorithm off) applied without committing it: without it every answer waited about 40 ms, which swamped a difference of a few ms.
- **Run:** `BENCH_MODES=durable BENCH_STRATEGIES=strict BENCH_FORMATS=messages`, with `BENCH_TWO_ZONE=0` and `1` alternated three times; everything else at its default (3,000 timed requests per side, 4 threads, 300 warmup, 1 s resync interval). Raw lines: [`docs/benchmarks/runs/2026-12-04-two-zone/`](benchmarks/runs/2026-12-04-two-zone/).

| Run | Overhead p50 (ms) | Overhead p99 (ms) | Reserves admitted from memory |
|---|---|---|---|
| off (default), 1 | 7.73 | 16.81 | - |
| with two_zone_strict on, 1 | 1.62 | 11.04 | 2,611 of 3,300 |
| off (default), 2 | 8.48 | 19.05 | - |
| with two_zone_strict on, 2 | 1.84 | 14.81 | 2,122 of 3,300 |
| off (default), 3 | 8.70 | 16.98 | - |
| with two_zone_strict on, 3 | 0.82 | 9.69 | 2,620 of 3,300 |
| **Median, off (default) / with two_zone_strict on** | **8.48 / 1.62** | **16.98 / 11.04** | |

- **The median moves most.** A request admitted from memory makes no Postgres round trip before it is sent, so its overhead is the gateway's own; the p50 falls by about 7 ms. Every run met the 50 ms target either way.
- **The p99 still includes the Postgres path.** 64% to 79% of requests were admitted from memory. The rest went through Postgres: every request in the first two resync intervals, while a new gateway's far zone stays shut, and those arriving while a claim was being renewed. A gateway that has been running longer sends a larger share from memory; this run doesn't measure how large.
- **Not measured yet:** several gateways (the three-gateway acceptance tests check the cap, not latency). One org's hard-cap admissions per second with the far zone on are in the run above.

### Earlier results, from before the public history

Kept as they were recorded, with the commits and machines they name. They are not comparable with the run above: another machine, Postgres in Docker Desktop, and a stub that on macOS answered without the delay described above.

#### 2026-11-16, Apple M1 Max, both modes, two runs with nothing else running

- **Machine:** Apple M1 Max (8 performance and 2 efficiency cores), 64 GiB, macOS 26.6.2 (Darwin 25.6.0). **Software:** Garmr at `8c2bceb`, release build, rustc 1.100.0; Postgres 17 (`postgres:17-alpine`) in the compose container under Docker Desktop.
- **Nothing else was building or testing.** The load averages the script printed (14.5, 8.7, 6.7 before the first run; 11.0, 8.6, 6.8 after the second) are mostly the run's own release build and its load: the client, the gateway, the stub and Postgres.
- **Defaults:** 4 threads, 3,000 timed requests per side and format, 3 rounds; run twice, back to back.

| Run | Format | Overhead p50 / p99 (ms), run 1 | Overhead p50 / p99 (ms), run 2 | Target | Met (both runs) |
|---|---|---|---|---|---|
| durable, strict | messages | 7.74 / 18.01 | 6.87 / 14.05 | < 50 | yes |
| durable, strict | chat | 7.56 / 19.55 | 7.02 / 14.12 | < 50 | yes |
| durable, loose | messages | 1.17 / 2.83 | 1.32 / 3.65 | < 10 | yes |
| durable, loose | chat | 1.17 / 2.21 | 1.17 / 2.22 | < 10 | yes |
| ephemeral, strict | messages | 0.06 / 0.10 | 0.05 / -0.10 | < 50 | yes |
| ephemeral, strict | chat | 0.05 / -0.03 | 0.06 / -0.03 | < 50 | yes |
| ephemeral, loose | messages | 0.04 / 0.12 | 0.06 / -0.05 | < 10 | yes |
| ephemeral, loose | chat | 0.04 / 0.04 | 0.05 / -0.02 | < 10 | yes |

No request failed in either run. The stub's own p99 was 0.8 to 1.4 ms.

- **Every target was met in both runs.**
- **The runs agree at p50:** within 0.9 ms for durable strict, 0.15 ms for durable loose and 0.02 ms for ephemeral.
- **Durable strict's p99 moved between runs:** 18.0 and 19.6 ms in the first, 14.1 ms in the second. All are well under 50 ms (against the old 20 ms target, the first run's margin was 0.45 ms). The p50 of about 7 ms is the hold's transaction, every round trip crossing Docker Desktop's VM.
- **Ephemeral mode adds about 0.05 ms** and nothing measurable at p99. A negative overhead is noise: the stub's and the gateway's p99 come from separate rounds.
- **Postgres belongs beside the gateway.** These numbers have it on the same machine. With a 15 ms round trip (the Cloud SQL run below), strict adds about 120 ms.

#### Earlier runs, taken under load

Kept for comparison. Other builds and agents were running, so these are not a baseline.

##### 2026-11-16, Apple M1 Max, both modes, one run at moderate load

- **Machine and software:** as below, with Garmr at `c388d12` (milestone 4b's last pull request), rustc 1.100.0 and the same Postgres container. Load averages 7.3, 8.4, 9.5 before and 7.7, 8.4, 9.4 after: a review agent, CI watchers and a browser were running, but no build or test suite.
- **Defaults:** 4 threads, 3,000 timed requests per side and format, 3 rounds.

| Run | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Target | Met |
|---|---|---|---|---|---|---|
| durable, strict | messages | 0.35 / 0.84 | 7.48 / 12.25 | 7.12 / 11.41 | < 50 | yes |
| durable, strict | chat | 0.36 / 0.82 | 7.34 / 22.35 | 6.98 / 21.53 | < 50 | yes |
| durable, loose | messages | 0.35 / 0.81 | 1.55 / 2.63 | 1.19 / 1.82 | < 10 | yes |
| durable, loose | chat | 0.36 / 0.82 | 1.51 / 3.02 | 1.15 / 2.20 | < 10 | yes |
| ephemeral, strict | messages | 0.35 / 0.83 | 0.40 / 0.74 | 0.05 / -0.10 | < 50 | yes |
| ephemeral, strict | chat | 0.35 / 0.78 | 0.40 / 0.75 | 0.04 / -0.03 | < 50 | yes |
| ephemeral, loose | messages | 0.35 / 0.83 | 0.41 / 0.81 | 0.06 / -0.02 | < 10 | yes |
| ephemeral, loose | chat | 0.39 / 0.95 | 0.46 / 0.99 | 0.08 / 0.04 | < 10 | yes |

No request failed.

- **Ephemeral mode adds about 0.05 ms at p50** and nothing measurable at p99. A negative overhead is noise: the stub's and the gateway's p99 come from separate rounds.
- **Durable, loose** meets its target with room to spare.
- **Durable, strict** adds about 7 ms at p50: the hold's transaction, with every round trip crossing Docker Desktop's VM. Its p99 was 11.4 ms for Messages and 21.5 ms for Chat, both under the 50 ms target (Chat missed the old 20 ms target by 1.5 ms). That is below the heavily loaded runs of 2026-11-15 (22 to 42 ms), but it is one run, on a machine that wasn't idle.
- **Not shown yet:** two runs agreeing on a quiet machine. That, and a CI gate on the targets, come with milestone 5.

##### 2026-11-15, Apple M1 Max, taken under heavy load

**These numbers were taken on a busy machine and are not a clean baseline.** Seven other builds and test suites were running on the same machine, and their `#[sqlx::test]` databases shared the same Postgres. The load averages are given with each run, on a machine with 10 cores.

- **Machine:** Apple M1 Max (8 performance and 2 efficiency cores), 64 GiB, macOS 26.6.2 (Darwin 25.6.0), from `sysctl machdep.cpu.brand_string hw.ncpu hw.memsize`.
- **Software:** Garmr at `7eddab9` plus the benchmark scripts, release build, rustc 1.99.1. Python 3.15.2.
- **Postgres:** 17.11 (`postgres:17-alpine`) in the compose container under Docker Desktop, so every round trip crosses the Docker VM's network. The PRD's targets assume a Postgres round trip of at most 1 ms.

**Run A** (defaults: 4 threads; load averages 13.7, 25.0, 38.2 before and 14.2, 24.0, 37.4 after):

| Strategy | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Target | Met |
|---|---|---|---|---|---|---|
| strict | messages | 0.45 / 1.13 | 9.38 / 43.49 | 8.94 / 42.36 | < 50 | yes |
| strict | chat | 0.47 / 1.10 | 10.41 / 34.42 | 9.94 / 33.32 | < 50 | yes |
| loose | messages | 0.47 / 1.02 | 1.90 / 3.72 | 1.43 / 2.69 | < 10 | yes |
| loose | chat | 0.48 / 1.11 | 1.96 / 4.20 | 1.48 / 3.09 | < 10 | yes |

**Run B** (the same, straight after; load averages 14.2, 24.0, 37.4 before and 14.7, 23.4, 36.8 after):

| Strategy | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Target | Met |
|---|---|---|---|---|---|---|
| strict | messages | 0.47 / 1.14 | 11.29 / 23.13 | 10.81 / 22.00 | < 50 | yes |
| strict | chat | 0.45 / 1.14 | 10.07 / 29.35 | 9.62 / 28.21 | < 50 | yes |
| loose | messages | 0.47 / 1.16 | 2.21 / 5.19 | 1.74 / 4.04 | < 10 | yes |
| loose | chat | 0.40 / 0.89 | 1.68 / 4.32 | 1.28 / 3.42 | < 10 | yes |

**Run C** (one thread, `BENCH_CONCURRENCY=1 BENCH_REQUESTS=1500`, straight after; load averages 14.6, 23.1, 36.5 before and 14.9, 22.4, 35.8 after):

| Strategy | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Target | Met |
|---|---|---|---|---|---|---|
| strict | messages | 0.16 / 0.46 | 4.29 / 12.21 | 4.13 / 11.74 | < 50 | yes |
| strict | chat | 0.13 / 0.22 | 3.68 / 11.14 | 3.55 / 10.91 | < 50 | yes |
| loose | messages | 0.19 / 0.44 | 2.02 / 4.95 | 1.83 / 4.51 | < 10 | yes |
| loose | chat | 0.19 / 0.58 | 1.63 / 2.91 | 1.44 / 2.33 | < 10 | yes |

No request failed in runs A, B or C, and the gateway logged no warning or error.

**Do the runs agree?**

- **The medians do.** The overhead p50 is 1.3 to 1.7 ms for `loose` and 8.9 to 10.8 ms for `strict` in both runs.
- **`loose` p99 agrees** within about 1.4 ms (2.7 to 4.0 ms), and meets its target in both.
- **`strict` p99 does not.** It was 42 and 33 ms in run A, then 22 and 28 ms in run B. The tail is the part a busy machine moves most.

**What the numbers say, for now:**

- **`loose` meets its target here**, even under load, at 4 threads and at 1.
- **`strict` meets its target at 1 thread** (p99 about 11 ms) and at 4 threads on one key (p99 22 to 42 ms; those missed the old 20 ms target). Most of the 4-thread tail is queueing: the four requests wait on the same counter rows, so a request's latency includes the reservations ahead of it. The p50 (about 4 ms alone, about 10 ms at 4 threads) shows the effect.
- **Whether `strict` stays under 50 ms p99 at higher concurrency on an idle machine** with a local Postgres is still open (the quiet runs above used 4 threads). Run the benchmark on a quiet machine (and ideally Postgres outside Docker Desktop) before reading these numbers as Garmr's.

An earlier run at about 4 times the load (load averages 75 to 95) showed what happens past that point. Some `strict` reservations took longer than `reserve_timeout_ms` (250 ms by default) and were refused with a retryable 503 ("budget store unavailable"): 76 of 3,000 timed requests, and 23 of 300 warmup ones. The `loose` p99 overhead rose to about 100 ms. Those numbers are not tabled.

#### 2026-11-16, Apple M1 Max, Cloud SQL (Postgres 16.15, Sydney) through the Auth Proxy

**These runs used a database about 15 ms away, not the 1 ms or less the PRD assumes.** They show how the overhead grows with the database round trip. They do not show whether Garmr meets its targets. The machine was not idle: other agents' reviews and builds were running on it, and the load averages are given with each run (on 10 cores).

- **Machine:** Apple M1 Max (8 performance and 2 efficiency cores), 64 GiB, macOS 26.6.2 (Darwin 25.6.0).
- **Software:** Garmr at `4193f29`, the code of branch `ci/green` (PR #22), with the unchanged benchmark scripts, release build, rustc 1.100.0. Python 3.15.2, psql 18.6.
- **Postgres:** Cloud SQL for PostgreSQL 16.15 (x86_64) in Google Cloud's Sydney region. Garmr reached it through the Cloud SQL Auth Proxy on `127.0.0.1:6432` with IAM login: plain TCP to the proxy (`sslmode=disable`), and the proxy's own encrypted connection to Cloud SQL.
- **Round trip:** psql `\timing` of `SELECT 1`, run 1,000 times on one connection through the proxy, once before the runs and once after:

| Sample | min (ms) | p50 (ms) | p90 (ms) | p99 (ms) | max (ms) | mean (ms) |
|---|---|---|---|---|---|---|
| before | 7.40 | 15.46 | 19.51 | 104.55 | 114.36 | 18.29 |
| after | 6.93 | 15.33 | 19.24 | 104.47 | 110.72 | 18.17 |

The distribution has two peaks. In a third sample, 35 of 1,000 round trips (3.5%) took between 93 and 110 ms, and none took between 50 and 93 ms. The cause of these stalls (the proxy, the path to Sydney, or TCP timing) was not investigated. The same measurement against the compose Postgres 17 on this machine gave p50 1.91 ms and p99 7.64 ms.

**Run A** (defaults: 4 threads, 3,000 timed requests; load averages 5.32, 5.24, 5.64 before and 4.99, 5.79, 5.93 after):

| Strategy | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Failed | Target | Met |
|---|---|---|---|---|---|---|---|
| strict | messages | 0.43 / 4.53 | 201.13 / 331.50 | 200.70 / 326.97 | 39 | < 50 | no |
| strict | chat | 0.42 / 2.11 | 197.51 / 324.25 | 197.08 / 322.14 | 30 | < 50 | no |
| loose | messages | 0.40 / 1.59 | 40.15 / 136.79 | 39.75 / 135.20 | 0 | < 10 | no |
| loose | chat | 0.42 / 2.32 | 39.93 / 136.11 | 39.51 / 133.79 | 0 | < 10 | no |

**Run B** (one thread, `BENCH_CONCURRENCY=1 BENCH_REQUESTS=1500`, as in run C of 2026-11-15, straight after run A; load averages 4.79, 5.69, 5.89 before and 3.72, 4.83, 5.24 after). This is the case the PRD's targets describe: one request at a time on a budget.

| Strategy | Format | Stub p50 / p99 (ms) | Gateway p50 / p99 (ms) | Overhead p50 / p99 (ms) | Failed | Target | Met |
|---|---|---|---|---|---|---|---|
| strict | messages | 0.17 / 0.42 | 123.34 / 223.61 | 123.17 / 223.18 | 1 | < 50 | no |
| strict | chat | 0.15 / 0.55 | 122.34 / 220.27 | 122.20 / 219.72 | 0 | < 50 | no |
| loose | messages | 0.15 / 0.80 | 37.19 / 132.95 | 37.04 / 132.16 | 0 | < 10 | no |
| loose | chat | 0.16 / 0.61 | 37.16 / 131.11 | 36.99 / 130.50 | 0 | < 10 | no |

- **Throughput through the gateway.** The script does not report throughput. These figures are timed requests divided by each measurement's wall time, which also includes the direct side's sub-second share:
  - Run A: about 19 requests a second under `strict` and about 82 under `loose`.
  - Run B: about 7 requests a second under `strict` and about 22 under `loose`.
- **Failures.** Only `strict` had any, and all were retryable 503s ("budget store unavailable"). The failed requests are left out of the percentiles, so the `strict` p99s understate the tail.
  - Run A had 69 of 6,000 timed requests fail (1.2%), plus 16 of 600 warmup requests. The gateway logged 85 refusals in all:
    - 72 for "the reservation timed out". This is Garmr's own bound: `reserve_timeout_ms`, 250 ms, plus a 50 ms margin.
    - 13 for Postgres's "canceling statement due to statement timeout".

    It also logged 15 warnings from sqlx for the same statement timeout, while testing a connection on its return to the pool.
  - Run B had one timed request fail, for "the reservation timed out".
  - `loose` had none, and no run logged an error.
- **Each setting ran once.** The runs were not repeated to check that they agree. The two formats agree within 4 ms at p50 and 5 ms at p99. `loose` agrees with itself at 1 and 4 threads: p50 37 and 40 ms.

**Against the PRD's targets.** The targets are a soft cap (`loose`) under 10 ms p99 and a hard cap (`strict`) under 50 ms p99, one request at a time on a budget, with a Postgres round trip of 1 ms or less (5 ms and 20 ms when these runs were taken). Neither strategy comes close at this distance. The overhead is mostly a count of round trips, not CPU time: against the local Postgres on 2026-11-15, `loose` added only 1.3 to 1.8 ms. At this distance, no design that asks Postgres on the request path could meet the soft cap's 10 ms. The hard cap's 50 ms p99 would leave room for at most three round trips at the 15 ms median, and only if none stalled; the hard cap makes six.

- **Loose**, one at a time, has a median overhead of 37 ms, which is two round trips:
  1. sqlx pings every idle connection before handing it out (`test_before_acquire` is on by default, and the gateway's pool keeps that default).
  2. The unlocked read of the nine spend counters (twelve since key budgets, 5b slice 2; this run predates them).
- **Strict**, one at a time, has a median overhead of 122 to 123 ms. The code makes six round trips (about 92 ms at the 15.3 ms median, or 109 ms at the 18.2 ms mean):
  1. The ping.
  2. `BEGIN` with the `SET LOCAL` timeouts.
  3. Creating any missing counters.
  4. Locking the counters.
  5. The hold and the `reserve` entry.
  6. `COMMIT`.

  The remaining time is the round trip's tail and probably waits behind the settlement writer, which updates the same counter rows. Those waits were not measured.
- **The p99s** (130 ms for `loose`, 220 ms for `strict`) carry the proxy path's stalls of about 100 ms.
- **At 4 threads on one key**, `strict` queues on the counter rows. The rows stay locked from the lock to the commit, about two and a half round trips. That caps one budget at roughly 20 requests a second at this distance (19 measured). The median wait reaches 200 ms, and about 1% of requests run past the 250 ms reservation timeout and are refused.

The PRD's assumption of a round trip of 1 ms or less carries real weight: a deployment has to keep Postgres beside the gateway (same region and zone, private networking). Two of the hard cap's six round trips (the ping, and the separate create-missing insert) could perhaps be removed. This run does not test that.
