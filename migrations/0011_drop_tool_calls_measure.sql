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

-- Retire any `tool_calls`-only budget rows before restoring
-- `budgets_enabled_has_limit`. The `tool_calls` measure was removed by the
-- board's 14 Dec decision and migration 0010 never shipped in a release, so
-- `budgets_no_delete` (the append-only delete trigger from 0001) is disabled
-- only for this single statement and re-enabled in the same transaction.
ALTER TABLE budgets DISABLE TRIGGER budgets_no_delete;
DELETE FROM budgets
WHERE limit_micros IS NULL
  AND limit_tokens IS NULL
  AND limit_tool_calls IS NOT NULL;
ALTER TABLE budgets ENABLE TRIGGER budgets_no_delete;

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
