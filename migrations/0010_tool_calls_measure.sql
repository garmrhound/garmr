-- The `tool_calls` measure (milestone 17 slice 3, ADR 0009 section 5;
-- decided in #134 at `485a79b`: a column, not a value).
--
-- Every table that holds a measure today holds it as a column on one row:
-- `budgets` (`limit_micros`, `limit_tokens`), `spend_counters` (`spent_micros`,
-- `spent_tokens`), `budget_claims` (`claim_micros`, `claim_tokens`) and
-- `ledger_entries` (`amount_micros`, `tokens`). Adding `tool_calls` as one
-- more column on each keeps strict admission locking one counter row per
-- subject and period, preserves `spend_counters`' in-page (HOT) updates, and
-- leaves one uniform shape across all measures.
--
-- Expand only (see README.md):
--   * `budgets.limit_tool_calls` and `budget_claims.claim_tool_calls` are
--     nullable `bigint` (matching `limit_*` and `claim_*`: NULL means no limit
--     or unclaimed measure).
--   * `spend_counters.spent_tool_calls` and `ledger_entries.tool_calls` are
--     `bigint NOT NULL DEFAULT 0` (catalogue-only in Postgres 11 and later, so
--     no table rewrite; older replicas omitting the column default to 0).
--   * CHECKs on the hot tables (`spend_counters`, `ledger_entries`) are added
--     `NOT VALID` so they never scan under an exclusive lock while still
--     enforcing every write from now on.
--   * Widened constraints (`budgets_enabled_has_limit`,
--     `budget_claims_something_claimed`) accept every row previously accepted.
--   * All existing triggers (`budgets_notify` on `garmr_control`, append-only
--     and immutability triggers, `ledger_entries_settle_matches_reserve`) stay
--     intact.

-- Give up rather than queue behind long transactions, which would block
-- every request queued behind this migration's lock.
SET LOCAL lock_timeout = '5s';

-- Tool-call budget cap, capped at 10^15 like `limit_micros` and `limit_tokens`.
ALTER TABLE budgets
    ADD COLUMN limit_tool_calls bigint,
    ADD CONSTRAINT budgets_limit_tool_calls_range
        CHECK (limit_tool_calls BETWEEN 0 AND 1000000000000000);
ALTER TABLE budgets
    DROP CONSTRAINT budgets_enabled_has_limit,
    ADD CONSTRAINT budgets_enabled_has_limit
        CHECK (NOT enabled
               OR limit_micros IS NOT NULL
               OR limit_tokens IS NOT NULL
               OR limit_tool_calls IS NOT NULL);

-- Running tool-call spend per subject and period.
ALTER TABLE spend_counters
    ADD COLUMN spent_tool_calls bigint NOT NULL DEFAULT 0,
    ADD CONSTRAINT spend_counters_spent_tool_calls_not_negative
        CHECK (spent_tool_calls >= 0) NOT VALID;

-- Per-gateway far-zone claim on a tool-call cap. NULL means the budget had no
-- tool-call cap when the claim was written, matching `claim_micros` and
-- `claim_tokens`.
ALTER TABLE budget_claims
    ADD COLUMN claim_tool_calls bigint,
    ADD CONSTRAINT budget_claims_tool_calls_not_negative
        CHECK (claim_tool_calls >= 0);
ALTER TABLE budget_claims
    DROP CONSTRAINT budget_claims_something_claimed,
    ADD CONSTRAINT budget_claims_something_claimed
        CHECK (claim_micros IS NOT NULL
               OR claim_tokens IS NOT NULL
               OR claim_tool_calls IS NOT NULL);

-- Tool-call count held on `reserve` and settled on `settle`, beside `tokens`.
ALTER TABLE ledger_entries
    ADD COLUMN tool_calls bigint NOT NULL DEFAULT 0,
    ADD CONSTRAINT ledger_entries_tool_calls_range
        CHECK (tool_calls BETWEEN 0 AND 1000000000000000) NOT VALID;
