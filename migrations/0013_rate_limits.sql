-- Per-team, per-member (membership) and per-key rate limits (milestone 5b, slice 1).
--
-- Versioned: a change is a new row; rows are never edited or deleted.
-- Enforcement is in memory per gateway instance until milestone 7.
CREATE TABLE rate_limits (
    id                  uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id              uuid NOT NULL,
    scope               text NOT NULL,
    team_id             uuid NOT NULL,
    membership_id       uuid,
    key_id              uuid,
    requests_per_minute bigint,
    tokens_per_minute   bigint,
    enabled             boolean NOT NULL DEFAULT true,
    effective_from      timestamptz NOT NULL,
    created_at          timestamptz NOT NULL DEFAULT now(),
    created_by          garmr_actor NOT NULL,
    CONSTRAINT rate_limits_org_fk FOREIGN KEY (org_id) REFERENCES orgs (id),
    CONSTRAINT rate_limits_team_fk FOREIGN KEY (org_id, team_id) REFERENCES teams (org_id, id),
    CONSTRAINT rate_limits_membership_fk
        FOREIGN KEY (org_id, team_id, membership_id)
        REFERENCES memberships (org_id, team_id, id),
    CONSTRAINT rate_limits_key_fk
        FOREIGN KEY (membership_id, key_id)
        REFERENCES keys (membership_id, id),
    CONSTRAINT rate_limits_scope_known
        CHECK (scope IN ('team', 'developer', 'key')),
    CONSTRAINT rate_limits_target_matches_scope
        CHECK (CASE scope
                   WHEN 'team' THEN membership_id IS NULL AND key_id IS NULL
                   WHEN 'developer' THEN membership_id IS NOT NULL AND key_id IS NULL
                   ELSE membership_id IS NOT NULL AND key_id IS NOT NULL
               END),
    CONSTRAINT rate_limits_rpm_range
        CHECK (requests_per_minute BETWEEN 1 AND 1000000000),
    CONSTRAINT rate_limits_tpm_range
        CHECK (tokens_per_minute BETWEEN 1 AND 1000000000000000),
    CONSTRAINT rate_limits_enabled_has_limit
        CHECK (NOT enabled OR requests_per_minute IS NOT NULL OR tokens_per_minute IS NOT NULL),
    CONSTRAINT rate_limits_effective_from_finite CHECK (isfinite(effective_from)),
    CONSTRAINT rate_limits_one_version_per_start
        UNIQUE NULLS NOT DISTINCT (org_id, scope, team_id, membership_id, key_id, effective_from)
);
CREATE INDEX rate_limits_by_org ON rate_limits (org_id, effective_from);

CREATE TRIGGER rate_limits_no_update BEFORE UPDATE ON rate_limits
    FOR EACH ROW EXECUTE FUNCTION garmr_reject_change();
CREATE TRIGGER rate_limits_no_delete BEFORE DELETE ON rate_limits
    FOR EACH ROW EXECUTE FUNCTION garmr_reject_change();
CREATE TRIGGER rate_limits_no_truncate BEFORE TRUNCATE ON rate_limits
    FOR EACH STATEMENT EXECUTE FUNCTION garmr_reject_change();
CREATE TRIGGER rate_limits_notify AFTER INSERT OR UPDATE ON rate_limits
    FOR EACH STATEMENT EXECUTE FUNCTION garmr_notify_control_change();
