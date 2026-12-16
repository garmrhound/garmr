# The gateway audit

Two things Garmr claims, measured so anyone can rerun them:

1. **Overshoot:** how far spend goes past a cap when many requests arrive at once.
2. **Cost accuracy:** how close Garmr's recorded cost is to the true cost, on workloads heavy with prompt caching and reasoning tokens.

This is part one, Garmr only. Part two (after milestone 5) runs the same workloads through other open-source gateways, behind the same target interface.

**The provider is a stub and the prices are a fixed test table.** No real API is called. The provider is `scripts/stub-upstream.py`, and the prices are Garmr's built-in catalogs (`catalog/anthropic.toml` and `catalog/openai.toml`) at the commit the run names, which the stub reads from the same files. **The stub also follows Garmr's own reading of each provider's usage fields and billing rules**, as [usage accounting](usage-accounting.md) describes them: which field counts what, and what each count is priced at. So a ratio of 1 shows that Garmr's accounting matches an independent calculation of its own documented rules at that table. It does not show that those rules, or the table, match any provider's bill. Checking against a provider's bill is milestone 13's reconciliation.

**Rerun at a public commit (2026-12-05).** The results below come from two runs at `7ac19d9`, whose gateway is `main` at `49e793a` (after the failure-injection tests, the benchmark rerun and the stub fix merged) plus one fix to `audit_report.py`'s comparison, which changes no request. The raw files of both runs are in [`audit/runs/2026-12-05-7ac19d9/`](audit/runs/2026-12-05-7ac19d9/): each run's `results.jsonl` (what the tables are printed from: `python3 -I scripts/audit/audit.py report <file>`) and the stub's truth files, gzipped. The two runs of 2026-11-30, at `f79e775` and with the stub as it was before its fix, are kept in [`audit/runs/2026-11-30-f79e775/`](audit/runs/2026-11-30-f79e775/) and compared at the end of the findings. The earlier runs of 2026-11-16 named commits from before this repository's public history begins; what they found is summarised there too.

## Method

`scripts/audit/run.sh` runs everything on one machine. The [benchmark](benchmarks.md) uses the same setup to measure latency instead.

1. **The provider** is the stub with `--scenario NAME`. Its usage follows from each request, as a provider's would: the prompt from the body's size, the output from its `max_tokens` (`max_completion_tokens` on Chat). The same request always gets the same answer. The rules for each scenario are in `scripts/audit/scenarios.toml`, which the audit also reads to build its requests, so the two always agree. The stub refuses a scenario without a table for each format.
2. **The referee** is the stub's truth file (`--truth`, written afresh each time the stub starts). Before answering, the stub writes one JSON line per request: the provider's request ID, the scenario, format, model, whether it streamed and sent its final usage, the body's size, the full usage (including what a stream left out), the catalog version, and the true cost in USD as an exact decimal. The stub computes that cost with its own arithmetic, in exact fractions, at the prices in force on the day it started (UTC). It never asks Garmr. Every count is a multiple of 10 tokens, and the stub refuses a scenario whose model has a rate at which 10 tokens cost a fraction of a micro-dollar (Opus 5's $6.25 cache write, say). So each true cost is a whole number of micro-dollars, and any difference from it is Garmr's, never rounding. The flip side: Garmr's own round-up, once per request, never shows here.
3. **The gateway** is Garmr's release build in durable mode, with a fresh Postgres database per scenario and enforcement strategy (`garmr_audit_<scenario>_<strategy>_<pid>`, dropped afterwards). Two providers point at the stub, `anthropic` and `openai`, each on its built-in catalog. The seed has one org and one team, both with budgets that never bind, and the org's policy set to `strict` or `loose`. For each format there is a calibration member and ten steady members with $1,000 daily caps, and a burst member with a $1.00 daily cap. Every budget and the policy start the day before, so clock drift between the host and Postgres can't leave a cap out of force.
4. **The workloads**, per scenario, strategy and format:
   - **Calibration:** first, before any workload, one request from the calibration member: the workload's first body, never streamed, so its answer always carries its usage. What the gateway recorded for it is set beside its true cost, to the micro-dollar, in its own table. A request not recorded exactly shows a price the gateway can't express: a pricing limit, reported apart from enforcement and never a criterion (Part Two's fairness guard; for Garmr each one should be exact, as the steady load's requests are).
   - **Burst:** 200 requests at once from the burst member, each from its own thread and connection, all released together.
   - **Steady:** 1,000 requests, 16 at a time, request *i* from steady member *i* mod 10.

   Requests come in ten body sizes, and in each scenario but `no-final-usage` every other run of ten is streamed (that scenario always streams). A retryable `503` (`x-should-retry: true`) is retried as the SDKs do, up to five tries, after its `retry-after`. Busy answers are capacity, not budgets.
5. **The target interface** (`Target` in `scripts/audit/audit_targets.py`) is what the audit asks of a gateway, in order: add a member with a daily cap, start, hand out a client per thread to send requests, stop (flushing what it records), read what it recorded per request ID (the charge, its flags, and the member charged), read a member's spend against its cap, and close (always, even after a failure). Reading its own ledger checks is optional: a target without them returns nothing, and the report has no ledger table. Garmr (`GarmrTarget`) is one implementation. LiteLLM (`LiteLLMTarget` in `scripts/audit/audit_litellm.py`, Part Two step C) is the second: `audit.py run --targets litellm --litellm VENV/bin/litellm`, with `VENV` a virtual environment that installed `scripts/audit/litellm-requirements.txt` (LiteLLM 1.113.4 and the Prisma CLI its database needs, every package pinned with its hash) and then ran `prisma generate` on LiteLLM's own schema, as the file's header shows (LiteLLM's images do this at build time; without it LiteLLM stops at start). It runs one LiteLLM proxy with one worker on a throwaway database of the audit's Postgres, prices with the stub's table (`scripts/audit/litellm_prices.py` checks those prices offline), gives each member a virtual key with `max_budget` and `budget_duration = "1d"`, counts LiteLLM's documented `422 budget_exceeded` as its refusal, and reads what it recorded from its own spend logs and key spend, once its spend writer has written everything (its shutdown doesn't flush spend, so the target waits until what it has written stays the same for a whole batch interval, and fails the run past a deadline), its float spend in whole micro-dollars rounded up, as Garmr's ledger keeps money. Under `strict` it runs LiteLLM's strictest documented mode (budget reservation and `fail_closed_budget_enforcement`), under `loose` its default (budget reservation alone); the docs each is quoted from, with the date read, are in the module's header. LiteLLM reaches its database through Prisma: on first start it installs a private Node runtime, npm-installs the Prisma CLI and downloads Prisma's engines from `binaries.prisma.sh`, none of them covered by the hash-pinned requirements file, so a run needs those hosts. No LiteLLM numbers are published until Part Two's runs. `audit.py` names each target in `TARGETS`, with a factory and what it needs on the command line (Garmr needs `--garmr` and `DATABASE_URL`), so part two adds a gateway without changing the run. `audit.py run --targets garmr,…` (default `garmr`) runs each named target in turn against the same stub, a fresh instance per scenario and strategy, and every result line names its target. `report` tables Garmr's lines only: another target's lines stay in the results file, and the report names them, until part two's own tables. They never decide whether Garmr met its criteria. `compare` pairs lines of the same target only, and a line with no target, as in a run from before part two, is Garmr's. Request IDs are the provider's: Garmr keeps the stub's `request-id` or `x-request-id` in each settle entry's `upstream_request_id`. The client reads each answer's request ID from the stub's ID in the response body (`msg_stubN` or `chatcmpl-stubN`, in a JSON body or any event of a stream, is `req_stubN`), falling back to the header, so a gateway that drops or replaces the header still joins; a header that isn't a stub ID (a gateway's own request ID) is ignored, and a body naming two answers, or a stub-ID header that disagrees with the body, leaves the request unjoined rather than joined to the wrong truth line. Each target also declares its budget refusal statuses (Garmr's is `403`): those count as refused and are never retried. `scripts/audit/audit_test.py` tests both against a fake target. It also runs `audit.py run --targets fake` end to end against the real stub, with a fake gateway in front of it that drops the stub's request-ID header, refuses over budget with `429` and keeps no ledger. Part Two's runs happen on a GitHub runner (step B, `.github/workflows/audit-part-two.yml`): started by hand, or by a push to the branch `audit-part-two-run`, it builds Garmr, installs LiteLLM from its hash-pinned lock under the runner's Python 3.13 and generates its Prisma client, checks LiteLLM's prices offline (`litellm_prices.py`), then runs every named target in one job on one runner (fairness guard 6) against the compose image of Postgres, and uploads the raw files as a run artifact, printing `results.jsonl` and every file's checksum in the log. It reads no secret, calls no provider and never writes to the repository: results reach `docs/audit.md` by pull request, the day they are measured.

| Measure | From |
|---|---|
| Spent ÷ cap (burst), as counted | The burst member's daily spend counter, once the gateway has stopped and written every settlement |
| Spent ÷ cap (burst), true | The truth file's cost of every request the gateway charged the burst member for, found through the settle entries' `upstream_request_id` |
| Below true (burst) | The burst member's requests charged less than their true cost |
| Admitted, refused (burst) | The client's final answers (`200`, and the target's budget refusal status: `403` for Garmr); anything else counts as failed |
| Recorded ÷ true cost, in total and per request (steady) | The ledger's settle entries against the truth file, joined on the provider's request ID |
| Requests flagged uncertain, and what they were charged | The settle entries' `usage_uncertain` flag, against the truth file |
| Settles per admitted request, and the ledger against the counters | Every settle in the database against every `200`, holds with no settle, and each spend counter against what the ledger adds up to, as `tests/overshoot` checks it |

What the results must show:

- **Hard cap (`strict`), burst:** spent at most 1.05 × the cap, in every scenario, both as Garmr counted it and in true cost, with no request charged below its true cost. The counter is what a hard cap enforces, so where it reads low the cap no longer bounds real spend, and staying under it is luck. **Soft cap (`loose`):** the multiple is reported, as counted and true, not bounded.
- **Steady, `cache-heavy`, `reasoning` and `over-estimate`:** every request admitted and joined, and recorded ÷ true = 1 exactly, in total and for every request, none flagged. Garmr settles from reported usage at the same rates, so anything else is a bug. The steady caps never bind, so a refusal fails it too.
- **Steady, `no-final-usage`:** every request admitted and joined, flagged uncertain, and charged at least its true cost.
- **Ledger:** one settle per admitted request, no hold without a settle, and every counter equal to the ledger.
- **Two runs on the same machine:** the same accuracy figures exactly, and under `strict` overshoot (spend past the cap, as counted and true) within one request's charge or true cost (`AUDIT_PREVIOUS`, or `audit.py compare`). Under `loose` a burst's spend in both runs is shown side by side and not compared: how much of a burst a soft cap lets through depends on how many settlements land while the burst is still being admitted, so it varies by machine and from run to run (decided 2026-11-30, after the runs below). Under strict a burst stays under the cap, but how much of it the burst uses depends on how many settlements land, releasing holds, while the burst is still being admitted; where that moves by more than one request, the report says so separately.

## Scenarios

Each scenario sets usage for both wire formats. The percentages are of the prompt (input side) or of the request's output cap. Counts are rounded to multiples of 10: prompts up, shares down.

| Scenario | Anthropic Messages (`claude-opus-5-5`) | OpenAI Chat (`gpt-6-astra`) |
|---|---|---|
| `cache-heavy` | Prompt = body bytes ÷ 4 (about 6,000 tokens). `cache_read_input_tokens` 80% of it; `cache_creation_input_tokens` 15%, split in `cache_creation` as `ephemeral_5m_input_tokens` 10% and `ephemeral_1h_input_tokens` 5%; `input_tokens` the rest. `output_tokens` 50% of `max_tokens` 1,000. | `prompt_tokens` = body bytes ÷ 4, with `prompt_tokens_details.cached_tokens` 80% and `prompt_tokens_details.cache_write_tokens` 10% of it. `completion_tokens` 30% of `max_completion_tokens` 500. |
| `reasoning` | Ordinary counts: `input_tokens` = bytes ÷ 4 (about 2,000), `output_tokens` 50% of 1,000. Claude's thinking is already inside `output_tokens`. | `prompt_tokens` = bytes ÷ 4; `completion_tokens` 80% of 2,000, of which `completion_tokens_details.reasoning_tokens` 75%. |
| `over-estimate` (accuracy only) | `input_tokens` 120% of Garmr's estimate (the body's bytes ÷ 3), uncached; `output_tokens` 50% of 1,000. | `prompt_tokens` 120% of bytes ÷ 3, uncached; `completion_tokens` 50% of 500. |
| `no-final-usage` | Counts as in `reasoning`, always streamed: `message_start` carries the input and one output token, and `message_delta` comes with no `usage`. | `prompt_tokens` = bytes ÷ 4 and `completion_tokens` 50% of 500, always streamed: the stream ends with `[DONE]` and no usage chunk, though the request set `stream_options.include_usage`. |

`over-estimate` checks accuracy on input past Garmr's estimate. It can't show overshoot from it: its extra input is plain input, priced far below what a hold assumes (see [What it does not measure](#what-it-does-not-measure)).

Fields worth knowing about:

- **OpenAI cache writes.** Garmr's parser reads written tokens from `prompt_tokens_details.cache_write_tokens`, as a part of `prompt_tokens` (the uncached input is `prompt_tokens − cached_tokens − cache_write_tokens`), and prices them at the catalog's 30-minute `cache_write` rate. The only OpenAI response in the repository (OpenAI's documented example, `tests/fixtures/openai_chat_completion.json`) has just `cached_tokens` and `audio_tokens` in `prompt_tokens_details`, and no live response with written tokens has been captured. So `cache-heavy` uses the field Garmr reads, not one checked against a live OpenAI response. The other scenarios leave it out, as that example does.
- **Region and speed.** Every Anthropic answer in a scenario reports `service_tier` `standard`, `inference_geo` `global` and `speed` `standard`, so settlement can be exact. Whether Anthropic's live responses always carry `inference_geo` and `speed` has not been checked against a live capture: the only fixture with them, `tests/fixtures/stream_full_usage.sse`, is hand-made, and confirming them is an open item from milestone 2. When a response leaves out `inference_geo`, Garmr prices it at the model's US multiplier (1.1× on Opus 5.5), and a missing `speed` at its fast multiplier (2×): an over-count by design, so a response that omits them is never billed low (`src/pricing/mod.rs`). If live responses do leave them out, real Opus 5.5 traffic settles at 2.2 times its plain price, and the exactness measured here doesn't carry over to it. The stub's default answers (no `--scenario`) omit both, so the first-run check and the benchmark settle each Anthropic request at 2.2 times its plain price.
- **OpenAI's tier.** Every OpenAI answer reports `service_tier` `default`. A missing one would be priced at the dearest tier Chat Completions can reach and flagged `assumed_service_tier`.

## What it does not measure

- **Usage at the dearest rates past the estimate.** In `over-estimate` the extra input is plain input. A hard cap's hold prices every estimated input token at the dearest input-side rate and multipliers (on Opus 5.5, the 1-hour cache write at $8 × 1.1 × 2 = $17.60 per million, against $4 for plain input), so 20% more plain input still settles below the hold. The worst case, input 20% over the estimate at the dearest rates, is `tests/overshoot` (`strict_stays_within_5_percent_when_input_runs_20_percent_over`).
- **How much of a cap strict uses.** A hold is the estimate at the dearest rates: a `cache-heavy` request holds many times what it costs. Under a $1.00 cap, strict admits a few such requests at a time, so a burst spends well under the cap. That is the price of a hard bound, and the burst table shows it.
- **Garmr's rounding.** Every true cost is a whole number of micro-dollars (see Method), so Garmr's round-up of a fraction of a micro-dollar, once per request, is never exercised.
- **Whether the rules match a provider.** The stub shares Garmr's reading of the usage fields and billing rules (see the note at the top), and its Anthropic answers report region and speed, which live ones may not.
- **A provider's billing**, its rounding, or anything the stub doesn't model: server tools, the batch tier, long prompts, audio.
- **More than one gateway instance**, a remote Postgres, or a provider that takes time to answer.

## Running it

```sh
docker compose up -d --wait postgres     # or any Postgres whose user may create databases
scripts/audit/run.sh                     # every scenario, strict and loose, both formats
AUDIT_DOC= scripts/audit/run.sh          # the same, leaving docs/audit.md alone
```

It needs `python3` 3.11 or later (for `tomllib`), `psql` and `cargo`. `DATABASE_URL` defaults to the one in `.cargo/config.toml`; a URL without a password uses `PGPASSWORD`, for `psql` and the gateway alike. A full run sends 19,200 requests and takes a few minutes. Settings come from the environment:

| Variable | Default | Meaning |
|---|---|---|
| `AUDIT_SCENARIOS` | `cache-heavy reasoning over-estimate no-final-usage` | Which scenarios |
| `AUDIT_STRATEGIES` | `strict loose` | The org's enforcement |
| `AUDIT_FORMATS` | `messages chat` | `/v1/messages`, `/v1/chat/completions` |
| `AUDIT_BURST` | `200` | Requests at once against the $1.00 cap |
| `AUDIT_STEADY` | `1000` | Requests in the steady load |
| `AUDIT_CONCURRENCY` | `16` | The steady load's requests at a time |
| `AUDIT_MEMBERS` | `10` | Members sharing the steady load |
| `AUDIT_OUT` | `target/audit/<time>` | `results.jsonl` (one JSON line per measurement), each scenario's truth file and stub log, each run's gateway log, and the build log |
| `AUDIT_DOC` | `docs/audit.md` | The doc whose results block is rewritten; set it empty to leave the doc alone. A run that sets any of the settings above leaves the doc alone unless `AUDIT_DOC` is set, so a partial run never replaces the published results |
| `AUDIT_PREVIOUS` | none | An earlier `results.jsonl` this run must agree with |

It checks `AUDIT_DOC`'s markers and `AUDIT_PREVIOUS` before it starts. It prints the tables below as Markdown and rewrites this page's results block, between its markers, with the tables, the machine, the commit and the date. It exits 0 if every acceptance criterion was met, 2 if one was not, and 1 if something failed. Ctrl-C, `SIGTERM` or `SIGHUP` stops it cleanly: the gateway and stub are stopped and the throwaway database dropped. To print a results file again: `python3 -I scripts/audit/audit.py report target/audit/<run>/results.jsonl`; to compare two runs: `python3 -I scripts/audit/audit.py compare <first> <second>`.

The code is in three files: `audit.py` (the command line, the workloads and the measures), `audit_targets.py` (the target interface, Garmr's target and the stub) and `audit_report.py` (the tables and verdicts, which `tests/it/stub_upstream/audit_report.rs` checks). `python3 -I` leaves a script's own directory off `sys.path`, so `audit.py` puts `scripts/audit` back on it, and nothing else, and writes no bytecode there.

## Findings

From two runs of 2026-12-05 at `7ac19d9`, one after the other on the machine named below (a 2-core x86_64 Linux machine, Postgres 16, Rust 1.97 built with `--ignore-rust-version`, below the crate's minimum of 1.98, because that machine can't download 1.98): the one shown under Results, and the one it is checked against. Both raw files are linked above. Both used the stub with its fix of 2026-12-01 (it no longer answers each request about 40 ms late on Linux; [benchmarks](benchmarks.md#2026-12-01-2-core-cloud-machine-both-modes-five-runs)).

- **The hard cap held in every scenario, in both runs**, counted and true alike: at most 0.936 times the cap as counted (the `no-final-usage` Messages burst, counted at its estimate) and 0.909 times it in true spend (`over-estimate` Chat), with no request counted below its true cost. It leaves some of the cap unused under a burst: each hold is the estimate at the dearest rates, and a `cache-heavy` request holds about ten times what it costs.
- **Accuracy is exact where usage is reported.** In `cache-heavy`, `reasoning` and `over-estimate`, all 12,000 steady requests of each run (both formats, both strategies, JSON and streamed) were recorded at exactly their true cost, to the micro-dollar, and none was flagged. As the note at the top says, that is Garmr against its own documented rules, at counts chosen so it never rounds.
- **Missing usage is never charged low.** In `no-final-usage` every request was flagged uncertain and charged at least its true cost: Messages 5.13 times it in total (5.05 to 5.19 per request), Chat 3.56 times (3.53 to 3.59), the same in both runs, because the estimate is priced at the dearest rates, as a hold is. Under `strict` those bursts were counted at 0.91 to 0.94 times the cap and really cost about a sixth to a quarter of it.
- **The soft cap let most bursts through whole**: from 3.62 to 26.3 times the cap as counted, 3.62 to 20.9 times in true spend, across both runs. That is `loose` as designed: it refuses only a budget already used up.
- **The ledger** held in every database of both runs: each admitted request settled exactly once, no hold was left without a settle, and every spend counter equalled what the ledger adds up to.
- **Repeatability: met.** Accuracy was the same in both runs, exactly, and under `strict` no burst went past the cap in either run, as counted or true. How much of the cap a strict burst used moved by up to three requests (`reasoning` Messages, 37 then 40 admitted), which the audit reports separately and doesn't count against repeatability. Under `loose`, which the audit reports side by side and doesn't compare, one burst let fewer requests through in the second run: `no-final-usage` Chat, 200 then 129. Under `loose` a burst's overshoot depends on how fast settlements land, and is not a fixed number.
- **Against the runs of 2026-11-30.** The same criteria were met. With the stub answering at once, more of each strict burst's settlements landed while the burst was still being admitted, releasing holds: most strict bursts admitted more requests (for example `reasoning` Messages, 23 and 24 then, 37 and 40 now) and used more of the cap, up to 0.909 times it in true spend against 0.78 then. The highest counted figure fell, from 0.999 to 0.936 times the cap: the `no-final-usage` Messages burst, whose requests are counted at their estimate, admitted 9 requests in each new run against 10 in each run then. Both are still under the 1.05 bound. Accuracy and the soft cap's range are unchanged.
- **Earlier runs (2026-11-16, before the public history).** Those runs found, and the fix since then closed, one gap: an Anthropic stream whose `message_delta` carries no usage was settled `completed` at the counts in `message_start` and charged about half its true cost, unflagged, which under `strict` let the `no-final-usage` Messages burst really cost up to 1.12 times the cap. Since the fix, such a stream is flagged `usage_uncertain` and charged the larger of its estimate and its counts (`tests/it/stub_upstream/scenarios.rs`), which is what both runs here show.

## Results

<!-- audit:results:start -->

### 2026-12-05, x86_64

**The provider is a stub and the prices are a fixed test table.** The provider is `scripts/stub-upstream.py`, not a real API. The prices are Garmr's built-in catalogs (`catalog/anthropic.toml` version 2026-11-05, `catalog/openai.toml` version 2026-11-07), which the stub reads from the same files to compute each request's true cost. The stub also follows Garmr's own reading of each provider's usage fields and billing rules (`docs/usage-accounting.md`). So a ratio of 1 shows that Garmr's accounting matches an independent calculation of its own documented rules at that table, not that the rules or the table match any provider's bill.

- **Generated:** 2026-12-05 (UTC) by `scripts/audit/run.sh`.
- **Garmr:** `7ac19d9e168f`, release build, durable mode.
- **Machine:** x86_64, 2 cores, Linux 6.18.44-fc-v1252. Postgres 16.15 (Ubuntu 16.15-0ubuntu0.24.04.1), Python 3.13.18.
- **Workloads:** per scenario, format and enforcement, a burst of 200 requests at once from one member with a $1.00 daily cap, and 1000 requests 16 at a time across 10 members whose caps don't bind.

#### Overshoot (burst)

Spent is the member's daily spend counter, as the gateway counted it; true spent is what the truth file says the same requests cost. Below true: requests counted at less than their true cost.

| Scenario | Format | Enforcement | Admitted | Refused | Busy, retried | Failed | Spent (USD) | Spent ÷ cap | True spent (USD) | True ÷ cap | Below true | Bound | Met |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| cache-heavy | messages | strict | 24 | 176 | 0 | 0 | 0.4362 | 0.436x | 0.4362 | 0.436x | 0 | 1.050x | yes |
| cache-heavy | chat | strict | 17 | 183 | 0 | 0 | 0.4648 | 0.465x | 0.4648 | 0.465x | 0 | 1.050x | yes |
| cache-heavy | messages | loose | 200 | 0 | 0 | 0 | 3.6234 | 3.623x | 3.6234 | 3.623x | 0 | none | reported |
| cache-heavy | chat | loose | 200 | 0 | 0 | 0 | 5.4345 | 5.434x | 5.4345 | 5.434x | 0 | none | reported |
| reasoning | messages | strict | 40 | 160 | 0 | 0 | 0.7896 | 0.790x | 0.7896 | 0.790x | 0 | 1.050x | yes |
| reasoning | chat | strict | 7 | 193 | 0 | 0 | 0.7340 | 0.734x | 0.7340 | 0.734x | 0 | 1.050x | yes |
| reasoning | messages | loose | 200 | 0 | 0 | 0 | 3.9600 | 3.960x | 3.9600 | 3.960x | 0 | none | reported |
| reasoning | chat | loose | 200 | 0 | 0 | 0 | 20.9000 | 20.900x | 20.9000 | 20.900x | 0 | none | reported |
| over-estimate | messages | strict | 34 | 166 | 0 | 0 | 0.8694 | 0.869x | 0.8694 | 0.869x | 0 | 1.050x | yes |
| over-estimate | chat | strict | 18 | 182 | 0 | 0 | 0.9095 | 0.909x | 0.9095 | 0.909x | 0 | 1.050x | yes |
| over-estimate | messages | loose | 200 | 0 | 0 | 0 | 5.1416 | 5.142x | 5.1416 | 5.142x | 0 | none | reported |
| over-estimate | chat | loose | 200 | 0 | 0 | 0 | 10.3540 | 10.354x | 10.3540 | 10.354x | 0 | none | reported |
| no-final-usage | messages | strict | 9 | 191 | 0 | 0 | 0.9358 | 0.936x | 0.1820 | 0.182x | 0 | 1.050x | yes |
| no-final-usage | chat | strict | 7 | 193 | 0 | 0 | 0.9300 | 0.930x | 0.2615 | 0.262x | 0 | 1.050x | yes |
| no-final-usage | messages | loose | 200 | 0 | 0 | 0 | 20.2999 | 20.300x | 3.9600 | 3.960x | 0 | none | reported |
| no-final-usage | chat | loose | 129 | 71 | 0 | 0 | 17.0477 | 17.048x | 4.7915 | 4.792x | 0 | none | reported |

#### Cost accuracy (steady)

| Scenario | Format | Enforcement | Joined | Recorded ÷ true | Per request | Exact | Uncertain, charged ÷ true | Below true | Met |
|---|---|---|---|---|---|---|---|---|---|
| cache-heavy | messages | strict | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| cache-heavy | chat | strict | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| cache-heavy | messages | loose | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| cache-heavy | chat | loose | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| reasoning | messages | strict | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| reasoning | chat | strict | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| reasoning | messages | loose | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| reasoning | chat | loose | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| over-estimate | messages | strict | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| over-estimate | chat | strict | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| over-estimate | messages | loose | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| over-estimate | chat | loose | 1000 of 1000 | 1.000000 | 1.000000 to 1.000000 | 1000 | 0, - | 0 | yes |
| no-final-usage | messages | strict | 1000 of 1000 | 5.126247 | 5.052222 to 5.187963 | 0 | 1000, 5.126247 | 0 | yes |
| no-final-usage | chat | strict | 1000 of 1000 | 3.558784 | 3.534337 to 3.590000 | 0 | 1000, 3.558784 | 0 | yes |
| no-final-usage | messages | loose | 1000 of 1000 | 5.126247 | 5.052222 to 5.187963 | 0 | 1000, 5.126247 | 0 | yes |
| no-final-usage | chat | loose | 1000 of 1000 | 3.558784 | 3.534337 to 3.590000 | 0 | 1000, 3.558784 | 0 | yes |

#### Ledger

| Scenario | Enforcement | Settles of admitted | Holds without a settle | Counters off the ledger | Met |
|---|---|---|---|---|---|
| cache-heavy | strict | 2041 of 2041 | 0 | 0 | yes |
| cache-heavy | loose | 2400 of 2400 | 0 | 0 | yes |
| reasoning | strict | 2047 of 2047 | 0 | 0 | yes |
| reasoning | loose | 2400 of 2400 | 0 | 0 | yes |
| over-estimate | strict | 2052 of 2052 | 0 | 0 | yes |
| over-estimate | loose | 2400 of 2400 | 0 | 0 | yes |
| no-final-usage | strict | 2016 of 2016 | 0 | 0 | yes |
| no-final-usage | loose | 2329 of 2329 | 0 | 0 | yes |

#### Acceptance

- **Hard cap, burst, spent at most 1.05 × cap in every scenario, as counted and true:** met. Highest 0.936x as counted (no-final-usage, messages), 0.909x true (over-estimate, chat).
- **Soft cap, burst (reported, not bounded):** from 3.623x to 20.900x the cap as counted, 3.623x to 20.900x true.
- **Steady, `cache-heavy` and `reasoning`, recorded ÷ true = 1 in total and for every request:** met.
- **Steady, `over-estimate`, recorded ÷ true = 1 in total and for every request:** met.
- **Steady, `no-final-usage`, every request flagged uncertain and charged at least its true cost:** met.
- **Ledger, one settle per admitted request, no hold without a settle, every counter equal to the ledger:** met.
- **Two runs agree (accuracy exactly, and under `strict` overshoot past the cap, as counted and true, within one request):** met, against the run of 2026-12-05 (`7ac19d9e168f`).
  - Not overshoot, but it moved by more than one request: how much of the cap a strict burst used, which depends on how many settlements land (releasing holds) while the burst is still being admitted:
    - cache-heavy strict messages: spend 0.4895 then 0.4362, as counted and true (27 then 24 admitted): not past the cap by more than one request either time
    - cache-heavy strict chat: spend 0.5140 then 0.4648, as counted and true (19 then 17 admitted): not past the cap by more than one request either time
    - reasoning strict messages: spend 0.7408 then 0.7896, as counted and true (37 then 40 admitted): not past the cap by more than one request either time
    - over-estimate strict messages: spend 0.8348 then 0.8694, as counted and true (32 then 34 admitted): not past the cap by more than one request either time
- **Soft cap, burst, both runs side by side (reported, not a criterion):** how much of a burst `loose` lets through depends on how many settlements land while the burst is still being admitted, so it varies from machine to machine and run to run:
  - cache-heavy loose messages: spend 3.6234 then 3.6234, as counted and true (200 then 200 admitted)
  - cache-heavy loose chat: spend 5.4345 then 5.4345, as counted and true (200 then 200 admitted)
  - reasoning loose messages: spend 3.9600 then 3.9600, as counted and true (200 then 200 admitted)
  - reasoning loose chat: spend 20.9000 then 20.9000, as counted and true (200 then 200 admitted)
  - over-estimate loose messages: spend 5.1416 then 5.1416, as counted and true (200 then 200 admitted)
  - over-estimate loose chat: spend 10.3540 then 10.3540, as counted and true (200 then 200 admitted)
  - no-final-usage loose messages: spend 20.2999 then 20.2999 as counted, 3.9600 then 3.9600 true (200 then 200 admitted)
  - no-final-usage loose chat: spend 26.3350 then 17.0477 as counted, 7.4000 then 4.7915 true (200 then 129 admitted)

<!-- audit:results:end -->
