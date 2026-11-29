# The gateway audit

Two things Garmr claims, measured so anyone can rerun them:

1. **Overshoot:** how far spend goes past a cap when many requests arrive at once.
2. **Cost accuracy:** how close Garmr's recorded cost is to the true cost, on workloads heavy with prompt caching and reasoning tokens.

This is part one, Garmr only. Part two (after milestone 5) runs the same workloads through other open-source gateways, behind the same target interface.

**The provider is a stub and the prices are a fixed test table.** No real API is called. The provider is `scripts/stub-upstream.py`, and the prices are Garmr's built-in catalogs (`catalog/anthropic.toml` and `catalog/openai.toml`) at the commit the run names, which the stub reads from the same files. **The stub also follows Garmr's own reading of each provider's usage fields and billing rules**, as [usage accounting](usage-accounting.md) describes them: which field counts what, and what each count is priced at. So a ratio of 1 shows that Garmr's accounting matches an independent calculation of its own documented rules at that table. It does not show that those rules, or the table, match any provider's bill. Checking against a provider's bill is milestone 13's reconciliation.

**To be rerun (noted 2026-11-30).** The results below come from runs made before this repository's public history begins, so the commits they name (`622e0d8`, `68fbaad` and `9692a5f`) are not in it and can't be checked out. The method and scripts are unchanged. The audit will be rerun at a public commit, with the raw result files committed beside this page, and these results replaced, before they are quoted again.

## Method

`scripts/audit/run.sh` runs everything on one machine. The [benchmark](benchmarks.md) uses the same setup to measure latency instead.

1. **The provider** is the stub with `--scenario NAME`. Its usage follows from each request, as a provider's would: the prompt from the body's size, the output from its `max_tokens` (`max_completion_tokens` on Chat). The same request always gets the same answer. The rules for each scenario are in `scripts/audit/scenarios.toml`, which the audit also reads to build its requests, so the two always agree. The stub refuses a scenario without a table for each format.
2. **The referee** is the stub's truth file (`--truth`, written afresh each time the stub starts). Before answering, the stub writes one JSON line per request: the provider's request ID, the scenario, format, model, whether it streamed and sent its final usage, the body's size, the full usage (including what a stream left out), the catalog version, and the true cost in USD as an exact decimal. The stub computes that cost with its own arithmetic, in exact fractions, at the prices in force on the day it started (UTC). It never asks Garmr. Every count is a multiple of 10 tokens, and the stub refuses a scenario whose model has a rate at which 10 tokens cost a fraction of a micro-dollar (Opus 5's $6.25 cache write, say). So each true cost is a whole number of micro-dollars, and any difference from it is Garmr's, never rounding. The flip side: Garmr's own round-up, once per request, never shows here.
3. **The gateway** is Garmr's release build in durable mode, with a fresh Postgres database per scenario and enforcement strategy (`garmr_audit_<scenario>_<strategy>_<pid>`, dropped afterwards). Two providers point at the stub, `anthropic` and `openai`, each on its built-in catalog. The seed has one org and one team, both with budgets that never bind, and the org's policy set to `strict` or `loose`. For each format there is a burst member with a $1.00 daily cap, plus ten steady members with $1,000 daily caps. Every budget and the policy start the day before, so clock drift between the host and Postgres can't leave a cap out of force.
4. **The workloads**, per scenario, strategy and format:
   - **Burst:** 200 requests at once from the burst member, each from its own thread and connection, all released together.
   - **Steady:** 1,000 requests, 16 at a time, request *i* from steady member *i* mod 10.

   Requests come in ten body sizes, and in each scenario but `no-final-usage` every other run of ten is streamed (that scenario always streams). A retryable `503` (`x-should-retry: true`) is retried as the SDKs do, up to five tries, after its `retry-after`. Busy answers are capacity, not budgets.
5. **The target interface** (`Target` in `scripts/audit/audit_targets.py`) is what the audit asks of a gateway, in order: add a member with a daily cap, start, hand out a client per thread to send requests, stop (flushing what it records), read what it recorded per request ID (the charge, its flags, and the member charged), read a member's spend against its cap, and close (always, even after a failure). Reading its own ledger checks is optional: a target without them returns nothing, and the report has no ledger table. Garmr (`GarmrTarget`) is the only implementation; `audit.py` gets each target from a factory, so part two adds one without changing the run. Request IDs are the provider's: Garmr keeps the stub's `request-id` or `x-request-id` in each settle entry's `upstream_request_id`.

| Measure | From |
|---|---|
| Spent ÷ cap (burst), as counted | The burst member's daily spend counter, once the gateway has stopped and written every settlement |
| Spent ÷ cap (burst), true | The truth file's cost of every request the gateway charged the burst member for, found through the settle entries' `upstream_request_id` |
| Below true (burst) | The burst member's requests charged less than their true cost |
| Admitted, refused (burst) | The client's final answers (`200`, `403`); anything else counts as failed |
| Recorded ÷ true cost, in total and per request (steady) | The ledger's settle entries against the truth file, joined on the provider's request ID |
| Requests flagged uncertain, and what they were charged | The settle entries' `usage_uncertain` flag, against the truth file |
| Settles per admitted request, and the ledger against the counters | Every settle in the database against every `200`, holds with no settle, and each spend counter against what the ledger adds up to, as `tests/overshoot` checks it |

What the results must show:

- **Hard cap (`strict`), burst:** spent at most 1.05 × the cap, in every scenario, both as Garmr counted it and in true cost, with no request charged below its true cost. The counter is what a hard cap enforces, so where it reads low the cap no longer bounds real spend, and staying under it is luck. **Soft cap (`loose`):** the multiple is reported, as counted and true, not bounded.
- **Steady, `cache-heavy`, `reasoning` and `over-estimate`:** every request admitted and joined, and recorded ÷ true = 1 exactly, in total and for every request, none flagged. Garmr settles from reported usage at the same rates, so anything else is a bug. The steady caps never bind, so a refusal fails it too.
- **Steady, `no-final-usage`:** every request admitted and joined, flagged uncertain, and charged at least its true cost.
- **Ledger:** one settle per admitted request, no hold without a settle, and every counter equal to the ledger.
- **Two runs on the same machine:** the same accuracy figures exactly, and overshoot (spend past the cap, as counted and true) within one request's charge or true cost (`AUDIT_PREVIOUS`, or `audit.py compare`). Under strict a burst stays under the cap, but how much of it the burst uses depends on how many settlements land, releasing holds, while the burst is still being admitted; where that moves by more than one request, the report says so separately.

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

It checks `AUDIT_DOC`'s markers and `AUDIT_PREVIOUS` before it starts. It prints the tables below as Markdown and rewrites this page's results block, between its markers, with the tables, the machine, the commit and the date. It exits 0 if every acceptance criterion was met (as in the runs below), 2 if one was not, and 1 if something failed. Ctrl-C, `SIGTERM` or `SIGHUP` stops it cleanly: the gateway and stub are stopped and the throwaway database dropped. To print a results file again: `python3 -I scripts/audit/audit.py report target/audit/<run>/results.jsonl`; to compare two runs: `python3 -I scripts/audit/audit.py compare <first> <second>`.

The code is in three files: `audit.py` (the command line, the workloads and the measures), `audit_targets.py` (the target interface, Garmr's target and the stub) and `audit_report.py` (the tables and verdicts, which `tests/it/stub_upstream/audit_report.rs` checks). `python3 -I` leaves a script's own directory off `sys.path`, so `audit.py` puts `scripts/audit` back on it, and nothing else, and writes no bytecode there.

## Findings

From two runs of 2026-11-16 on the machine named below, at `622e0d8`, whose Garmr code (`src/`) is that of the fix described below (`68fbaad`): the one shown, and the one it is checked against. The seven runs of that day before the fix, the last two of them at `9692a5f`, are quoted where they add to it.

- **A gap, found by the first runs and now fixed: an Anthropic stream whose `message_delta` carries no usage was under-counted, and not flagged.** Before the fix, Garmr settled it `completed` at the counts in `message_start` (the input, and one output token): in `no-final-usage` every such request was charged 0.45 to 0.54 of its true cost (0.496 in total), in the last two runs before the fix and under both strategies. The SSE parser (`src/provider/anthropic/sse.rs`) took any `message_delta` as the final counts, with or without a `usage` in it, so the rule that a completed stream without its final counts is uncertain ([usage accounting](usage-accounting.md#pricing-details-in-the-record)) never fired. Anthropic documents usage in every `message_delta`, so no live stream is known to do this, but Garmr's rule is never to under-count silently. Since `68fbaad`, a completed stream whose last `message_delta` reports no `output_tokens` is flagged `usage_uncertain` and charged the larger of its estimate and its counts, which `tests/it/stub_upstream/scenarios.rs` checks. In both runs here every such request was flagged and charged at least its true cost: 5.13 times it in total (5.05 to 5.19 per request), because the estimate is priced at the dearest rates, as a hold is.
- **The gap broke the hard cap, and the fix restores it.** A hard cap enforces the spend counter, and before the fix the counter read about half of what was really spent: under `strict` the `no-final-usage` Messages burst really cost 0.87 to 1.12 times the cap across the seven runs before the fix, over the 1.05 bound in two of them, with every request counted below its true cost. Now each request is counted at its estimate: in both runs 9 of the 200 were admitted, counted at 0.92 and 0.94 times the cap, and really cost 0.18 times it, none counted below its true cost. As with OpenAI's stream below, the over-charge leaves most of the cap unused, the price of not knowing what a stream used. Under `loose` the same burst, 200 of 200, is now counted at 20.3 times the cap against 3.96 true (1.96 counted before the fix).
- **OpenAI's stream with no usage chunk is handled as before:** flagged uncertain and charged its estimate, 3.56 times its true cost in total (3.53 to 3.59 per request), the same in both runs. Under `strict` its burst was counted at 0.91 and 0.93 times the cap and really cost about a quarter of it (0.25 and 0.26).
- **Accuracy is exact where usage is reported.** In `cache-heavy`, `reasoning` and `over-estimate`, all 12,000 steady requests of each run (both formats, both strategies, JSON and streamed) were recorded at exactly their true cost, to the micro-dollar, and none was flagged. As the note at the top says, that is Garmr against its own documented rules, at counts chosen so it never rounds.
- **The hard cap held in every scenario**, counted and true alike: at most 0.94 times the cap as counted (the `no-final-usage` Messages burst, counted at its estimate) and 0.89 times it in true spend (`over-estimate` Chat), with no request counted below its true cost. It leaves much of the cap unused under a burst: each hold is the estimate at the dearest rates, and a `cache-heavy` request holds about ten times what it costs.
- **The soft cap let every burst through whole**, 200 of 200: from 3.62 to 26.3 times the cap as counted, 3.62 to 20.9 times in true spend. The two differ only in `no-final-usage`, where both formats are counted at their estimate (Messages 20.3 against 3.96, Chat 26.3 against 7.40). That is `loose` as designed: it refuses only a budget already used up, and none was when the burst arrived.
- **The ledger** held in every database: each admitted request settled exactly once, no hold was left without a settle, and every spend counter equalled what the ledger adds up to.
- **Repeatability.** The accuracy figures were the same in both runs, exactly, and so was the spend under `loose`. Under `strict` no burst went past the cap in either run, as counted or true, and no burst's spend moved by more than one request between them: its admissions moved by at most two (`over-estimate` Messages, 34 then 32). Before the fix, the strict `no-final-usage` Messages burst went from under the cap (0.94) to past it (1.03) in true spend between the last two runs, more than one request apart, and repeatability was not met: the gap again.

## Results

<!-- audit:results:start -->

### 2026-11-16, Apple M1 Max

**The provider is a stub and the prices are a fixed test table.** The provider is `scripts/stub-upstream.py`, not a real API. The prices are Garmr's built-in catalogs (`catalog/anthropic.toml` version 2026-11-05, `catalog/openai.toml` version 2026-11-07), which the stub reads from the same files to compute each request's true cost. The stub also follows Garmr's own reading of each provider's usage fields and billing rules (`docs/usage-accounting.md`). So a ratio of 1 shows that Garmr's accounting matches an independent calculation of its own documented rules at that table, not that the rules or the table match any provider's bill.

- **Generated:** 2026-11-16 (UTC) by `scripts/audit/run.sh`.
- **Garmr:** `622e0d8769a5`, release build, durable mode.
- **Machine:** Apple M1 Max, 10 cores, 64 GiB, Darwin 25.6.0. Postgres 17.11, Python 3.15.2.
- **Workloads:** per scenario, format and enforcement, a burst of 200 requests at once from one member with a $1.00 daily cap, and 1000 requests 16 at a time across 10 members whose caps don't bind.

#### Overshoot (burst)

Spent is the member's daily spend counter, as the gateway counted it; true spent is what the truth file says the same requests cost. Below true: requests counted at less than their true cost.

| Scenario | Format | Enforcement | Admitted | Refused | Busy, retried | Failed | Spent (USD) | Spent ÷ cap | True spent (USD) | True ÷ cap | Below true | Bound | Met |
|---|---|---|---|---|---|---|---|---|---|---|---|---|---|
| cache-heavy | messages | strict | 23 | 177 | 0 | 0 | 0.4187 | 0.419x | 0.4187 | 0.419x | 0 | 1.050x | yes |
| cache-heavy | chat | strict | 18 | 182 | 0 | 0 | 0.4922 | 0.492x | 0.4922 | 0.492x | 0 | 1.050x | yes |
| cache-heavy | messages | loose | 200 | 0 | 0 | 0 | 3.6234 | 3.623x | 3.6234 | 3.623x | 0 | none | reported |
| cache-heavy | chat | loose | 200 | 0 | 0 | 0 | 5.4345 | 5.434x | 5.4345 | 5.434x | 0 | none | reported |
| reasoning | messages | strict | 38 | 162 | 0 | 0 | 0.7432 | 0.743x | 0.7432 | 0.743x | 0 | 1.050x | yes |
| reasoning | chat | strict | 8 | 192 | 0 | 0 | 0.8240 | 0.824x | 0.8240 | 0.824x | 0 | 1.050x | yes |
| reasoning | messages | loose | 200 | 0 | 0 | 0 | 3.9600 | 3.960x | 3.9600 | 3.960x | 0 | none | reported |
| reasoning | chat | loose | 200 | 0 | 0 | 0 | 20.9000 | 20.900x | 20.9000 | 20.900x | 0 | none | reported |
| over-estimate | messages | strict | 32 | 168 | 0 | 0 | 0.8374 | 0.837x | 0.8374 | 0.837x | 0 | 1.050x | yes |
| over-estimate | chat | strict | 18 | 182 | 0 | 0 | 0.8866 | 0.887x | 0.8866 | 0.887x | 0 | 1.050x | yes |
| over-estimate | messages | loose | 200 | 0 | 0 | 0 | 5.1416 | 5.142x | 5.1416 | 5.142x | 0 | none | reported |
| over-estimate | chat | loose | 200 | 0 | 0 | 0 | 10.3540 | 10.354x | 10.3540 | 10.354x | 0 | none | reported |
| no-final-usage | messages | strict | 9 | 191 | 0 | 0 | 0.9381 | 0.938x | 0.1824 | 0.182x | 0 | 1.050x | yes |
| no-final-usage | chat | strict | 7 | 193 | 0 | 0 | 0.9334 | 0.933x | 0.2625 | 0.263x | 0 | 1.050x | yes |
| no-final-usage | messages | loose | 200 | 0 | 0 | 0 | 20.2999 | 20.300x | 3.9600 | 3.960x | 0 | none | reported |
| no-final-usage | chat | loose | 200 | 0 | 0 | 0 | 26.3350 | 26.335x | 7.4000 | 7.400x | 0 | none | reported |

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
| reasoning | strict | 2046 of 2046 | 0 | 0 | yes |
| reasoning | loose | 2400 of 2400 | 0 | 0 | yes |
| over-estimate | strict | 2050 of 2050 | 0 | 0 | yes |
| over-estimate | loose | 2400 of 2400 | 0 | 0 | yes |
| no-final-usage | strict | 2016 of 2016 | 0 | 0 | yes |
| no-final-usage | loose | 2400 of 2400 | 0 | 0 | yes |

#### Acceptance

- **Hard cap, burst, spent at most 1.05 × cap in every scenario, as counted and true:** met. Highest 0.938x as counted (no-final-usage, messages), 0.887x true (over-estimate, chat).
- **Soft cap, burst (reported, not bounded):** from 3.623x to 26.335x the cap as counted, 3.623x to 20.900x true.
- **Steady, `cache-heavy` and `reasoning`, recorded ÷ true = 1 in total and for every request:** met.
- **Steady, `over-estimate`, recorded ÷ true = 1 in total and for every request:** met.
- **Steady, `no-final-usage`, every request flagged uncertain and charged at least its true cost:** met.
- **Ledger, one settle per admitted request, no hold without a settle, every counter equal to the ledger:** met.
- **Two runs agree (accuracy exactly, overshoot past the cap, as counted and true, within one request):** met, against the run of 2026-11-16 (`622e0d8769a5`).

<!-- audit:results:end -->
