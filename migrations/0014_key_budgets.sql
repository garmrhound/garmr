-- Budgets per key (milestone 5b, slice 2; portal item A).
--
-- A key may carry its own budget inside its member's, with per-key spend
-- counters beside org, team and membership counters.
--
-- Each CHECK and FOREIGN KEY is added NOT VALID and then validated, as in
-- 0012. sqlx runs this file in one transaction, so the ACCESS EXCLUSIVE
-- lock each ADD CONSTRAINT takes is held until it commits, validation
-- included; the tables are small (budgets, and spend counters bounded by
-- subjects times periods), so the lock is short.

ALTER TABLE budgets
    ADD COLUMN key_id uuid,
    ADD CONSTRAINT budgets_key_fk
        FOREIGN KEY (membership_id, key_id)
        REFERENCES keys (membership_id, id) NOT VALID;

ALTER TABLE budgets VALIDATE CONSTRAINT budgets_key_fk;

ALTER TABLE budgets
    DROP CONSTRAINT budgets_scope_known,
    ADD CONSTRAINT budgets_scope_known
        CHECK (scope IN ('org', 'team', 'team_default_developer', 'developer', 'key')) NOT VALID;

ALTER TABLE budgets VALIDATE CONSTRAINT budgets_scope_known;

ALTER TABLE budgets
    DROP CONSTRAINT budgets_target_matches_scope,
    ADD CONSTRAINT budgets_target_matches_scope
        CHECK (CASE scope
                   WHEN 'org' THEN team_id IS NULL AND membership_id IS NULL AND key_id IS NULL
                   WHEN 'developer' THEN team_id IS NOT NULL AND membership_id IS NOT NULL AND key_id IS NULL
                   WHEN 'key' THEN team_id IS NOT NULL AND membership_id IS NOT NULL AND key_id IS NOT NULL
                   ELSE team_id IS NOT NULL AND membership_id IS NULL AND key_id IS NULL
               END) NOT VALID;

ALTER TABLE budgets VALIDATE CONSTRAINT budgets_target_matches_scope;

ALTER TABLE budgets
    DROP CONSTRAINT budgets_one_version_per_start,
    ADD CONSTRAINT budgets_one_version_per_start
        UNIQUE NULLS NOT DISTINCT (org_id, scope, team_id, membership_id, key_id, period, effective_from);

ALTER TABLE spend_counters
    DROP CONSTRAINT spend_counters_subject_kind_known,
    ADD CONSTRAINT spend_counters_subject_kind_known
        CHECK (subject_kind IN ('org', 'team', 'membership', 'key')) NOT VALID;

ALTER TABLE spend_counters VALIDATE CONSTRAINT spend_counters_subject_kind_known;

ALTER TABLE budget_claims
    DROP CONSTRAINT budget_claims_subject_kind_known,
    ADD CONSTRAINT budget_claims_subject_kind_known
        CHECK (subject_kind IN ('org', 'team', 'membership', 'key')) NOT VALID;

ALTER TABLE budget_claims VALIDATE CONSTRAINT budget_claims_subject_kind_known;
