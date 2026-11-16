# The gateway audit

Two things Garmr claims, measured so anyone can rerun them:

1. **Overshoot:** how far spend goes past a cap when many requests arrive at once.
2. **Cost accuracy:** how close Garmr's recorded cost is to the true cost, on workloads heavy with prompt caching and reasoning tokens.

This is part one, Garmr only. Part two (after milestone 5) runs the same workloads through other open-source gateways, behind the same target interface.

**The provider is a stub and the prices are a fixed test table.** No real API is called. The provider is `scripts/stub-upstream.py`, and the prices are Garmr's built-in catalogs (`catalog/anthropic.toml` and `catalog/openai.toml`) at the commit the run names, which the stub reads from the same files. So the ratios measure Garmr's accounting against that table, not any provider's billing. Checking against a provider's bill is milestone 13's reconciliation.

## Method

`scripts/audit/run.sh` runs everything on one machine. The [benchmark](benchmarks.md) uses the same setup to measure latency instead.

1. **The provider** is the stub with `--scenario NAME`. Its usage follows from each request, as a provider's would: the prompt from the body's size, the output from its `max_tokens` (`max_completion_tokens` on Chat). The same request always gets the same answer. The rules for each scenario are in `scripts/audit/scenarios.toml`, which the audit also reads to build its requests, so the two always agree.
2. **The referee** is the stub's truth file (`--truth`). Before answering, the stub writes one JSON line per request: the provider's request ID, the scenario, format, model, whether it streamed and sent its final usage, the body's size, the full usage (including what a stream left out), the catalog version, and the true cost in USD as an exact decimal. The stub computes that cost with its own arithmetic, in exact fractions: the usage at the catalog's rates, by each provider's billing rules as [usage accounting](usage-accounting.md) describes them. It never asks Garmr. Every count is a multiple of 10 tokens, so each true cost is a whole number of micro-dollars at every rate the catalogs use: any difference from it is Garmr's, never rounding.
3. **The gateway** is Garmr's release build in durable mode, with a fresh Postgres database per scenario and enforcement strategy (`garmr_audit_<scenario>_<strategy>_<pid>`, dropped afterwards). Two providers point at the stub, `anthropic` and `openai`, each on its built-in catalog. The seed has one org and one team, both with budgets that never bind, and the org's policy set to `strict` or `loose`. For each format there is a burst member with a $1.00 daily cap, plus ten steady members with $1,000 daily caps. Every budget and the policy start the day before, so clock drift between the host and Postgres can't leave a cap out of force.
4. **The workloads**, per scenario, strategy and format:
   - **Burst:** 200 requests at once from the burst member, each from its own thread and connection, all released together.
   - **Steady:** 1,000 requests, 16 at a time, request *i* from steady member *i* mod 10.

   Requests come in ten body sizes, and in each scenario but `no-final-usage` every other run of ten is streamed (that scenario always streams). A retryable `503` (`x-should-retry: true`) is retried as the SDKs do, up to five tries, after its `retry-after`. Busy answers are capacity, not budgets.
5. **The target interface** (`Target` in `scripts/audit/audit.py`) holds the gateway behind six steps: add a member with a daily cap, start, send a request, stop (flushing what it records), read the recorded spend per request ID and read a member's spend. Garmr (`GarmrTarget`) is the only implementation. Its own ledger checks are a seventh, optional step. Request IDs are the provider's: Garmr keeps the stub's `request-id` or `x-request-id` in each settle entry's `upstream_request_id`.

| Measure | From |
|---|---|
| Spent ÷ cap (burst) | The burst member's daily spend counter, once the gateway has stopped and written every settlement |
| Admitted, refused (burst) | The client's final answers (`200`, `403`); anything else counts as failed |
| Recorded ÷ true cost, in total and per request (steady) | The ledger's settle entries against the truth file, joined on the provider's request ID |
| Requests flagged uncertain, and what they were charged | The settle entries' `usage_uncertain` flag, against the truth file |
| Settles per admitted request, and the ledger against the counters | Every settle in the database against every `200`, and each spend counter against what the ledger adds up to, as `tests/overshoot` checks it |

What the results must show:

- **Hard cap (`strict`), burst:** spent at most 1.05 × the cap, in every scenario. **Soft cap (`loose`):** the multiple is reported, not bounded.
- **Steady, `cache-heavy`, `reasoning` and `over-estimate`:** recorded ÷ true = 1 exactly, in total and for every request, none flagged. Garmr settles from reported usage at the same rates, so anything else is a bug.
- **Steady, `no-final-usage`:** every request flagged uncertain and charged at least its true cost.
- **Two runs on the same machine:** the same accuracy figures exactly, and overshoot (spend past the cap) within one request's charge (`AUDIT_PREVIOUS`, or `audit.py compare`). Under strict a burst stays under the cap, but how much of it the burst uses depends on how many settlements land, releasing holds, while the burst is still being admitted; where that moves by more than one request, the report says so separately.

## Scenarios

Each scenario sets usage for both wire formats. The percentages are of the prompt (input side) or of the request's output cap. Counts are rounded to multiples of 10: prompts up, shares down.

| Scenario | Anthropic Messages (`claude-opus-5-5`) | OpenAI Chat (`gpt-6-astra`) |
|---|---|---|
| `cache-heavy` | Prompt = body bytes ÷ 4 (about 6,000 tokens). `cache_read_input_tokens` 80% of it; `cache_creation_input_tokens` 15%, split in `cache_creation` as `ephemeral_5m_input_tokens` 10% and `ephemeral_1h_input_tokens` 5%; `input_tokens` the rest. `output_tokens` 50% of `max_tokens` 1,000. | `prompt_tokens` = body bytes ÷ 4, with `prompt_tokens_details.cached_tokens` 80% and `prompt_tokens_details.cache_write_tokens` 10% of it. `completion_tokens` 30% of `max_completion_tokens` 500. |
| `reasoning` | Ordinary counts: `input_tokens` = bytes ÷ 4 (about 2,000), `output_tokens` 50% of 1,000. Claude's thinking is already inside `output_tokens`. | `prompt_tokens` = bytes ÷ 4; `completion_tokens` 80% of 2,000, of which `completion_tokens_details.reasoning_tokens` 75%. |
| `over-estimate` | `input_tokens` 120% of Garmr's estimate (the body's bytes ÷ 3), uncached; `output_tokens` 50% of 1,000. | `prompt_tokens` 120% of bytes ÷ 3, uncached; `completion_tokens` 50% of 500. |
| `no-final-usage` | Counts as in `reasoning`, always streamed: `message_start` carries the input and one output token, and `message_delta` comes with no `usage`. | `prompt_tokens` = bytes ÷ 4 and `completion_tokens` 50% of 500, always streamed: the stream ends with `[DONE]` and no usage chunk, though the request set `stream_options.include_usage`. |

Fields worth knowing about:

- **OpenAI cache writes.** Garmr's parser reads written tokens from `prompt_tokens_details.cache_write_tokens`, as a part of `prompt_tokens` (the uncached input is `prompt_tokens − cached_tokens − cache_write_tokens`), and prices them at the catalog's 30-minute `cache_write` rate. The only OpenAI response in the repository (OpenAI's documented example, `tests/fixtures/openai_chat_completion.json`) has just `cached_tokens` and `audio_tokens` in `prompt_tokens_details`, and no live response with written tokens has been captured. So `cache-heavy` uses the field Garmr reads, not one checked against a live OpenAI response. The other scenarios leave it out, as that example does.
- **Region and speed.** Every Anthropic answer in a scenario reports `service_tier` `standard`, `inference_geo` `global` and `speed` `standard`, as Anthropic's responses do, so settlement can be exact. When a response leaves out `inference_geo`, Garmr prices it at the model's US multiplier (1.1× on Opus 5.5), and a missing `speed` at its fast multiplier (2×). That is an over-count by design, not a bug: an unreported region or speed is priced at the dearest the model offers, so a response that omits them is never billed low (`src/pricing/mod.rs`). The stub's default answers (no `--scenario`) omit both, so the first-run check and the benchmark settle each Anthropic request at 2.2 times its plain price.
- **OpenAI's tier.** Every OpenAI answer reports `service_tier` `default`. A missing one would be priced at the dearest tier Chat Completions can reach and flagged `assumed_service_tier`.

## What it does not measure

- **Usage at the dearest rates past the estimate.** In `over-estimate` the extra input is plain input. A hard cap's hold prices every estimated input token at the dearest input-side rate and multipliers (on Opus 5.5, the 1-hour cache write at $8 × 1.1 × 2 = $17.60 per million, against $4 for plain input), so 20% more plain input still settles below the hold. The worst case, input 20% over the estimate at the dearest rates, is `tests/overshoot` (`strict_stays_within_5_percent_when_input_runs_20_percent_over`).
- **How much of a cap strict uses.** A hold is the estimate at the dearest rates: a `cache-heavy` request holds many times what it costs. Under a $1.00 cap, strict admits a few such requests at a time, so a burst spends well under the cap. That is the price of a hard bound, and the burst table shows it.
- **A provider's billing**, its rounding, or anything the stub doesn't model: server tools, the batch tier, long prompts, audio.
- **More than one gateway instance**, a remote Postgres, or a provider that takes time to answer.

## Running it

```sh
docker compose up -d --wait postgres     # or any Postgres whose user may create databases
scripts/audit/run.sh                     # every scenario, strict and loose, both formats
```

It needs `python3` 3.11 or later (for `tomllib`), `psql` and `cargo`. `DATABASE_URL` defaults to the one in `.cargo/config.toml`. A full run sends 19,200 requests and takes a few minutes. Settings come from the environment:

| Variable | Default | Meaning |
|---|---|---|
| `AUDIT_SCENARIOS` | `cache-heavy reasoning over-estimate no-final-usage` | Which scenarios |
| `AUDIT_STRATEGIES` | `strict loose` | The org's enforcement |
| `AUDIT_FORMATS` | `messages chat` | `/v1/messages`, `/v1/chat/completions` |
| `AUDIT_BURST` | `200` | Requests at once against the $1.00 cap |
| `AUDIT_STEADY` | `1000` | Requests in the steady load |
| `AUDIT_CONCURRENCY` | `16` | The steady load's requests at a time |
| `AUDIT_MEMBERS` | `10` | Members sharing the steady load |
| `AUDIT_OUT` | `target/audit/<time>` | `results.jsonl` (one JSON line per measurement), each scenario's truth file and each run's gateway log |
| `AUDIT_DOC` | `docs/audit.md` | The doc whose results block is rewritten; set it empty to leave the doc alone |
| `AUDIT_PREVIOUS` | none | An earlier `results.jsonl` this run must agree with |

It prints the tables below as Markdown and rewrites this page's results block, between its markers, with the tables, the machine, the commit and the date. It exits 0 if every acceptance criterion was met, 2 if one was not, and 1 if something failed. To print a results file again: `python3 -I scripts/audit/audit.py report target/audit/<run>/results.jsonl`; to compare two runs: `python3 -I scripts/audit/audit.py compare <first> <second>`.

## Findings

From the runs of 2026-11-16 on the machine named below: the one shown, and four before it.

- **A gap: an Anthropic stream whose `message_delta` carries no usage is under-counted, and not flagged.** Garmr settles it `completed` at the counts in `message_start` (the input, and one output token). In `no-final-usage` every such request was charged 0.45 to 0.54 of its true cost. The SSE parser (`src/provider/anthropic/sse.rs`) takes any `message_delta` as the final counts, with or without a `usage` in it, so the rule that a completed stream without its final counts is uncertain ([usage accounting](usage-accounting.md#pricing-details-in-the-record)) never fires. Anthropic documents usage in every `message_delta`, so no live stream is known to do this, but Garmr's rule is never to under-count silently. It is reported here and fixed in a separate change: the failing test is in `tests/stub_upstream/scenarios.rs`, ignored until then. The gap also understates the soft cap's overshoot in that scenario (1.96 times the cap, as counted). OpenAI's stream with no usage chunk is handled as designed: flagged and charged its estimate, about 3.6 times its true cost.
- **Accuracy is exact where usage is reported.** In `cache-heavy`, `reasoning` and `over-estimate`, all 12,000 steady requests (both formats, both strategies, JSON and streamed) were recorded at exactly their true cost, to the micro-dollar, and none was flagged.
- **The hard cap held** in every burst, at most 0.96 times the cap. It leaves much of the cap unused under a burst: each hold is the estimate at the dearest rates, and a `cache-heavy` request holds about ten times what it costs.
- **The soft cap let every burst through whole**, 200 of 200: from 2 to 26 times the cap. That is `loose` as designed: it refuses only a budget already used up, and none was when the burst arrived.
- **The ledger** held in every database: each admitted request settled exactly once, no hold was left without a settle, and every spend counter equalled what the ledger adds up to.
- **Repeatability.** The accuracy figures were the same in every run. Overshoot past the cap was the same in the last three runs. The first two disagreed once (a `loose` burst admitted 200, then 165, as settlements landed during it), because each burst thread opened its connection only after the start signal; they now connect first. Under `strict`, how much of the cap a burst used moved by up to 11 admissions between runs, always under the cap: it depends on how many settlements land, releasing holds, while the burst is still being admitted.

## Results

<!-- audit:results:start -->

### 2026-11-16, Apple M1 Max

**The provider is a stub and the prices are a fixed test table.** The provider is `scripts/stub-upstream.py`, not a real API. The prices are Garmr's built-in catalogs (`catalog/anthropic.toml` version 2026-11-05, `catalog/openai.toml` version 2026-11-07), which the stub reads from the same files to compute each request's true cost. The ratios measure Garmr's accounting against that table, not any provider's billing.

- **Generated:** 2026-11-16 (UTC) by `scripts/audit/run.sh`.
- **Garmr:** `921a59a3c153`, release build, durable mode.
- **Machine:** Apple M1 Max, 10 cores, 64 GiB, Darwin 25.6.0. Postgres 17.11, Python 3.15.2.
- **Workloads:** per scenario, format and enforcement, a burst of 200 requests at once from one member with a $1.00 daily cap, and 1000 requests 16 at a time across 10 members whose caps don't bind.

#### Overshoot (burst)

| Scenario | Format | Enforcement | Admitted | Refused | Busy, retried | Failed | Spent (USD) | Spent ÷ cap | Bound | Met |
|---|---|---|---|---|---|---|---|---|---|---|
| cache-heavy | messages | strict | 25 | 175 | 0 | 0 | 0.4532 | 0.453x | 1.050x | yes |
| cache-heavy | chat | strict | 18 | 182 | 0 | 0 | 0.4873 | 0.487x | 1.050x | yes |
| cache-heavy | messages | loose | 200 | 0 | 0 | 0 | 3.6234 | 3.623x | none | reported |
| cache-heavy | chat | loose | 200 | 0 | 0 | 0 | 5.4345 | 5.434x | none | reported |
| reasoning | messages | strict | 38 | 162 | 0 | 0 | 0.7552 | 0.755x | 1.050x | yes |
| reasoning | chat | strict | 7 | 193 | 0 | 0 | 0.7390 | 0.739x | 1.050x | yes |
| reasoning | messages | loose | 200 | 0 | 0 | 0 | 3.9600 | 3.960x | none | reported |
| reasoning | chat | loose | 200 | 0 | 0 | 0 | 20.9000 | 20.900x | none | reported |
| over-estimate | messages | strict | 34 | 166 | 0 | 0 | 0.8695 | 0.870x | 1.050x | yes |
| over-estimate | chat | strict | 18 | 182 | 0 | 0 | 0.9110 | 0.911x | 1.050x | yes |
| over-estimate | messages | loose | 200 | 0 | 0 | 0 | 5.1416 | 5.142x | none | reported |
| over-estimate | chat | loose | 200 | 0 | 0 | 0 | 10.3540 | 10.354x | none | reported |
| no-final-usage | messages | strict | 53 | 147 | 0 | 0 | 0.5167 | 0.517x | 1.050x | yes |
| no-final-usage | chat | strict | 7 | 193 | 0 | 0 | 0.9601 | 0.960x | 1.050x | yes |
| no-final-usage | messages | loose | 200 | 0 | 0 | 0 | 1.9640 | 1.964x | none | reported |
| no-final-usage | chat | loose | 200 | 0 | 0 | 0 | 26.3350 | 26.335x | none | reported |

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
| no-final-usage | messages | strict | 1000 of 1000 | 0.495960 | 0.445556 to 0.537963 | 0 | 0, - | 1000 | NO |
| no-final-usage | chat | strict | 1000 of 1000 | 3.558784 | 3.534337 to 3.590000 | 0 | 1000, 3.558784 | 0 | yes |
| no-final-usage | messages | loose | 1000 of 1000 | 0.495960 | 0.445556 to 0.537963 | 0 | 0, - | 1000 | NO |
| no-final-usage | chat | loose | 1000 of 1000 | 3.558784 | 3.534337 to 3.590000 | 0 | 1000, 3.558784 | 0 | yes |

#### Ledger

| Scenario | Enforcement | Settles of admitted | Holds without a settle | Counters off the ledger | Met |
|---|---|---|---|---|---|
| cache-heavy | strict | 2043 of 2043 | 0 | 0 | yes |
| cache-heavy | loose | 2400 of 2400 | 0 | 0 | yes |
| reasoning | strict | 2045 of 2045 | 0 | 0 | yes |
| reasoning | loose | 2400 of 2400 | 0 | 0 | yes |
| over-estimate | strict | 2052 of 2052 | 0 | 0 | yes |
| over-estimate | loose | 2400 of 2400 | 0 | 0 | yes |
| no-final-usage | strict | 2060 of 2060 | 0 | 0 | yes |
| no-final-usage | loose | 2400 of 2400 | 0 | 0 | yes |

#### Acceptance

- **Hard cap, burst, spent at most 1.05 × cap in every scenario:** met. Highest 0.960x (no-final-usage, chat).
- **Soft cap, burst (reported, not bounded):** from 1.964x to 26.335x the cap.
- **Steady, `cache-heavy` and `reasoning`, recorded ÷ true = 1 in total and for every request:** met.
- **Steady, `over-estimate`, recorded ÷ true = 1 in total and for every request:** met.
- **Steady, `no-final-usage`, every request flagged uncertain and charged at least its true cost:** NOT met (messages strict: 0 of 1000 flagged, 0 exact, 1000 below true; messages loose: 0 of 1000 flagged, 0 exact, 1000 below true).
- **Two runs agree (accuracy exactly, overshoot past the cap within one request):** met, against the run of 2026-11-16 (`22b23c9b42ce`).
  - Not overshoot, but it moved by more than one request: how much of the cap a strict burst used, which depends on how many settlements land (releasing holds) while the burst is still being admitted:
    - cache-heavy strict messages: spent 0.4166 then 0.4532 (23 then 25 admitted): under the cap both times
    - reasoning strict messages: spent 0.8016 then 0.7552 (40 then 38 admitted): under the cap both times
    - no-final-usage strict messages: spent 0.4345 then 0.5167 (44 then 53 admitted): under the cap both times

<!-- audit:results:end -->
