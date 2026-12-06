-- Budget claims name the same subject kinds and periods as the spend
-- counters they claim on (migration 0002's spend_counters_subject_kind_known
-- and spend_counters_period_known). Only the far zone's resync writes
-- claims, always with a counter's key, so no existing row can fail these.
ALTER TABLE budget_claims
    ADD CONSTRAINT budget_claims_subject_kind_known
        CHECK (subject_kind IN ('org', 'team', 'membership')),
    ADD CONSTRAINT budget_claims_period_known
        CHECK (period IN ('daily', 'weekly', 'monthly'));
