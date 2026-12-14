# Gateway Audit Part Two: agentgateway's first runner run, 14 December 2026

Raw results only. This is the first run of agentgateway v1.8.1 (`audit_agentgateway.py`'s `AGENTGATEWAY_IMAGE`, pinned by digest) beside Garmr, for two scenarios (cache-heavy and no-final-usage), both strategies and both formats. It ran on one GitHub runner at commit `473f991` of the branch `audit2-e-run`: step E (`a436814`, the code on `audit2-e-agentgateway`) with a copy of step B's workflow that adds `agentgateway`, started by a push to `audit-part-two-run`: https://github.com/garmrhound/garmr/actions/runs/49241802028

- `results.jsonl` is the run's results file, copied from the job's log. Its checksum matches `SHA256SUMS`, which lists every file the run wrote, as the job printed it.
- The truth files, logs and agentgateway's config files are in the run's artifact `audit-part-two` (kept 30 days). They are not committed here because the sandbox that committed this file can't reach the artifact storage.
- Its purpose was to check the target end to end: every calibration request was recorded exactly, every request was joined, and agentgateway's spend was read back. Nothing here is a published result. Under fairness guard 8, Part Two's text is written in step F, after the numbers and from a run that includes every target and every scenario. Step F reruns the whole audit; this run does not replace that.
