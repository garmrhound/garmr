# Gateway Audit Part Two: first runner run, 14 December 2026

Raw results only. This is the first complete run of Garmr and LiteLLM 1.113.4 together. It ran on one GitHub runner (x86_64, 4 cores) at commit `1048f6b` of the branch `audit2-b-workflow`, before steps B and C merged, using step B's workflow (`.github/workflows/audit-part-two.yml`) started by a push to `audit-part-two-run`: https://github.com/garmrhound/garmr/actions/runs/49230423661

- `results.jsonl` is the run's results file, copied from the job's log. Its checksum matches `SHA256SUMS`, which lists every file the run wrote, as the job printed it.
- The truth files and logs are in the run's artifact `audit-part-two` (kept 30 days). They are not committed here because the sandbox that committed this file can't reach the artifact storage.
- Nothing here is a published result. Under fairness guard 8, Part Two's text is written in step F, after the numbers and from a run that includes every target. Step F reruns the whole audit; this run does not replace that.
