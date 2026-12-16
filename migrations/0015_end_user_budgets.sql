-- End-user budgets from a trusted key (milestone 5b, slice 3).
--
-- A key marked trusted may assert an end user per request via header.
-- End-user subjects are recorded as asserted, never verified (verified end
-- users come with 6a's JWTs). Raw end-user identifiers are never stored:
-- only their 32-byte SHA-256 hash is kept.
--
-- Each CHECK and FOREIGN KEY added to an existing table is added NOT VALID
-- and then validated, as in 0014.

ALTER TABLE keys
    ADD COLUMN trusted BOOLEAN NOT NULL DEFAULT false;

CREATE TABLE end_users (
    id               UUID        PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id           UUID        NOT NULL REFERENCES orgs (id),
    external_id_hash BYTEA       NOT NULL,
    asserted         BOOLEAN     NOT NULL DEFAULT true,
    first_seen_at    TIMESTAMPTZ NOT NULL DEFAULT now(),

    CONSTRAINT end_users_hash_len        CHECK (octet_length(external_id_hash) = 32),
    CONSTRAINT end_users_asserted_only   CHECK (asserted = true),
    CONSTRAINT end_users_org_hash_unique UNIQUE (org_id, external_id_hash),
    CONSTRAINT end_users_org_id_unique   UNIQUE (org_id, id)
);

CREATE TRIGGER end_users_no_update BEFORE UPDATE ON end_users
    FOR EACH ROW EXECUTE FUNCTION garmr_reject_change();
CREATE TRIGGER end_users_no_delete BEFORE DELETE ON end_users
    FOR EACH ROW EXECUTE FUNCTION garmr_reject_change();
CREATE TRIGGER end_users_no_truncate BEFORE TRUNCATE ON end_users
    FOR EACH STATEMENT EXECUTE FUNCTION garmr_reject_change();

ALTER TABLE budgets
    ADD COLUMN end_user_id UUID,
    ADD CONSTRAINT budgets_end_user_fk
        FOREIGN KEY (org_id, end_user_id)
        REFERENCES end_users (org_id, id) NOT VALID;

ALTER TABLE budgets VALIDATE CONSTRAINT budgets_end_user_fk;

ALTER TABLE budgets
    DROP CONSTRAINT budgets_scope_known,
    ADD CONSTRAINT budgets_scope_known
        CHECK (scope IN (
            'org', 'team', 'team_default_developer', 'developer', 'key',
            'end_user_plan', 'end_user'
        )) NOT VALID;

ALTER TABLE budgets VALIDATE CONSTRAINT budgets_scope_known;

ALTER TABLE budgets
    DROP CONSTRAINT budgets_target_matches_scope,
    ADD CONSTRAINT budgets_target_matches_scope
        CHECK (CASE scope
                   WHEN 'org' THEN team_id IS NULL AND membership_id IS NULL AND key_id IS NULL AND end_user_id IS NULL
                   WHEN 'end_user_plan' THEN team_id IS NULL AND membership_id IS NULL AND key_id IS NULL AND end_user_id IS NULL
                   WHEN 'end_user' THEN team_id IS NULL AND membership_id IS NULL AND key_id IS NULL AND end_user_id IS NOT NULL
                   WHEN 'developer' THEN team_id IS NOT NULL AND membership_id IS NOT NULL AND key_id IS NULL AND end_user_id IS NULL
                   WHEN 'key' THEN team_id IS NOT NULL AND membership_id IS NOT NULL AND key_id IS NOT NULL AND end_user_id IS NULL
                   ELSE team_id IS NOT NULL AND membership_id IS NULL AND key_id IS NULL AND end_user_id IS NULL
               END) NOT VALID;

ALTER TABLE budgets VALIDATE CONSTRAINT budgets_target_matches_scope;

ALTER TABLE budgets
    DROP CONSTRAINT budgets_one_version_per_start,
    ADD CONSTRAINT budgets_one_version_per_start
        UNIQUE NULLS NOT DISTINCT (org_id, scope, team_id, membership_id, key_id, end_user_id, period, effective_from);

ALTER TABLE spend_counters
    DROP CONSTRAINT spend_counters_subject_kind_known,
    ADD CONSTRAINT spend_counters_subject_kind_known
        CHECK (subject_kind IN ('org', 'team', 'membership', 'key', 'end_user')) NOT VALID;

ALTER TABLE spend_counters VALIDATE CONSTRAINT spend_counters_subject_kind_known;

ALTER TABLE budget_claims
    DROP CONSTRAINT budget_claims_subject_kind_known,
    ADD CONSTRAINT budget_claims_subject_kind_known
        CHECK (subject_kind IN ('org', 'team', 'membership', 'key', 'end_user')) NOT VALID;

ALTER TABLE budget_claims VALIDATE CONSTRAINT budget_claims_subject_kind_known;
