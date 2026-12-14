-- Unwind migration 0010: drop the `tool_calls` measure columns and constraints
-- from `budgets`, `spend_counters`, `budget_claims` and `ledger_entries`, and
-- restore `budgets_enabled_has_limit` and `budget_claims_something_claimed` to
-- their exact pre-0010 definitions.
--
-- Append-only: `0010_tool_calls_measure.sql` is never edited. This migration
-- merges last, after the application code has stopped referencing these
-- columns.

-- Give up rather than queue behind long transactions, which would block
-- every request queued behind this migration's lock.
SET LOCAL lock_timeout = '5s';

-- Retire any enabled `tool_calls`-only budget rows by disabling them in place
-- before restoring `budgets_enabled_has_limit`. Deleting a newer version would
-- resurrect an earlier dollar/token version that the operator had superseded;
-- setting `enabled = false` preserves version superseding while retiring the
-- removed `tool_calls`-only cap per the 14 Dec board decision. Because
-- `budgets` is normally immutable, `budgets_no_update` is disabled only for
-- this single statement and re-enabled in the same transaction.
ALTER TABLE budgets DISABLE TRIGGER budgets_no_update;
UPDATE budgets
SET enabled = false
WHERE enabled
  AND limit_micros IS NULL
  AND limit_tokens IS NULL;
ALTER TABLE budgets ENABLE TRIGGER budgets_no_update;

-- Restore `budgets_enabled_has_limit` before dropping `limit_tool_calls`.
ALTER TABLE budgets
    DROP CONSTRAINT budgets_enabled_has_limit,
    ADD CONSTRAINT budgets_enabled_has_limit
        CHECK (NOT enabled OR limit_micros IS NOT NULL OR limit_tokens IS NOT NULL);
ALTER TABLE budgets
    DROP CONSTRAINT budgets_limit_tool_calls_range,
    DROP COLUMN limit_tool_calls;

-- Drop `spent_tool_calls` and its range check from `spend_counters`.
ALTER TABLE spend_counters
    DROP CONSTRAINT spend_counters_spent_tool_calls_not_negative,
    DROP COLUMN spent_tool_calls;

-- Drop any `tool_calls`-only claims before restoring
-- `budget_claims_something_claimed`; claims are transient and rebuilt.
DELETE FROM budget_claims
WHERE claim_micros IS NULL
  AND claim_tokens IS NULL;

-- Restore `budget_claims_something_claimed` before dropping `claim_tool_calls`.
ALTER TABLE budget_claims
    DROP CONSTRAINT budget_claims_something_claimed,
    ADD CONSTRAINT budget_claims_something_claimed
        CHECK (claim_micros IS NOT NULL OR claim_tokens IS NOT NULL);
ALTER TABLE budget_claims
    DROP CONSTRAINT budget_claims_tool_calls_not_negative,
    DROP COLUMN claim_tool_calls;

-- Drop `tool_calls` and its range check from `ledger_entries`.
ALTER TABLE ledger_entries
    DROP CONSTRAINT ledger_entries_tool_calls_range,
    DROP COLUMN tool_calls;
