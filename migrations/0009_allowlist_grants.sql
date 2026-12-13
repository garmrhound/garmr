-- Allowlist grants (milestone 17 slice 2, shaped for milestone 6a): the unified
-- allowlist table storing grants on (principal_level, target) for an org, team,
-- member or key today, and extensible by 6a to add `model` targets, `idp_group`
-- and `agent` principal levels without building a second allowlist system
-- (ADR 0009 section 5; matches `garmr::mcp::grants` in #103).
--
-- Control-plane rules enforced by Postgres itself:
--   * No row is ever deleted or truncated; removing a grant revokes it.
--   * Only `revoked_at` and `revoked_by` may change on UPDATE, and once
--     revoked a grant stays revoked (SQLSTATE GR001).
--   * Composite foreign keys prove every team, member and key belongs to the
--     row's `org_id`.
--   * Every constraint is named so later migrations (6a) can extend the
--     allowed `principal_level` and `target_domain` values cleanly.
--   * Every insert or revocation sends `NOTIFY garmr_control` with
--     `'allowlist_grants'`, so gateways reload their snapshot.

CREATE TABLE allowlist_grants (
    id              uuid NOT NULL DEFAULT gen_random_uuid(),
    org_id          uuid NOT NULL,
    principal_level text NOT NULL,
    team_id         uuid,
    developer_id    uuid,
    membership_id   uuid,
    key_id          uuid,
    target_domain   text NOT NULL,
    server_slug     garmr_slug,
    target_kind     text NOT NULL,
    target_name     text NOT NULL,
    created_at      timestamptz NOT NULL DEFAULT now(),
    created_by      garmr_actor NOT NULL,
    revoked_at      timestamptz,
    revoked_by      garmr_actor,

    CONSTRAINT allowlist_grants_pkey PRIMARY KEY (id),
    CONSTRAINT allowlist_grants_org_fk
        FOREIGN KEY (org_id) REFERENCES orgs (id),
    CONSTRAINT allowlist_grants_team_fk
        FOREIGN KEY (org_id, team_id) REFERENCES teams (org_id, id),
    CONSTRAINT allowlist_grants_developer_fk
        FOREIGN KEY (org_id, developer_id) REFERENCES developers (org_id, id),
    CONSTRAINT allowlist_grants_membership_fk
        FOREIGN KEY (org_id, team_id, membership_id)
        REFERENCES memberships (org_id, team_id, id),
    CONSTRAINT allowlist_grants_key_fk
        FOREIGN KEY (membership_id, key_id) REFERENCES keys (membership_id, id),

    -- Today's four levels; milestone 6a extends this named constraint with
    -- `'idp_group'` (which uses a text subject column rather than an FK) and
    -- `'agent'`.
    CONSTRAINT allowlist_grants_principal_level_known
        CHECK (principal_level IN ('org', 'team', 'member', 'key')),
    CONSTRAINT allowlist_grants_principal_matches_level CHECK (
        (principal_level = 'org'
            AND team_id IS NULL AND developer_id IS NULL
            AND membership_id IS NULL AND key_id IS NULL)
        OR (principal_level = 'team'
            AND team_id IS NOT NULL AND developer_id IS NULL
            AND membership_id IS NULL AND key_id IS NULL)
        OR (principal_level = 'member'
            AND team_id IS NULL AND developer_id IS NOT NULL
            AND membership_id IS NULL AND key_id IS NULL)
        OR (principal_level = 'key'
            AND team_id IS NOT NULL AND developer_id IS NULL
            AND membership_id IS NOT NULL AND key_id IS NOT NULL)
    ),

    -- Today's target domain; milestone 6a extends this named constraint with
    -- `'model'` (whose rows use kinds `'name'` and `'tag'`).
    CONSTRAINT allowlist_grants_target_domain_known
        CHECK (target_domain IN ('mcp')),
    CONSTRAINT allowlist_grants_server_slug_not_sentinel
        CHECK (server_slug IS NULL OR server_slug NOT IN ('other', 'none')),
    CONSTRAINT allowlist_grants_target_kind_known CHECK (
        target_domain <> 'mcp'
        OR target_kind IN ('all', 'tool', 'resource', 'prompt')
    ),
    CONSTRAINT allowlist_grants_target_name_bounded
        CHECK (char_length(target_name) BETWEEN 1 AND 2048
               AND target_name = btrim(target_name)),
    CONSTRAINT allowlist_grants_mcp_target_shape CHECK (
        target_domain <> 'mcp'
        OR (server_slug IS NOT NULL
            AND (target_kind <> 'all' OR target_name = '*'))
    ),

    CONSTRAINT allowlist_grants_revoked_pair
        CHECK ((revoked_at IS NULL) = (revoked_by IS NULL)),
    CONSTRAINT allowlist_grants_revoked_after_created
        CHECK (revoked_at IS NULL OR revoked_at >= created_at)
);

-- At most one active (unrevoked) grant per (principal, target); revoking a
-- grant allows re-granting the same target later with full history kept.
CREATE UNIQUE INDEX allowlist_grants_active_unique
    ON allowlist_grants (
        org_id, principal_level, team_id, developer_id, key_id,
        target_domain, server_slug, target_kind, target_name
    ) NULLS NOT DISTINCT
    WHERE revoked_at IS NULL;

-- Snapshot reload reads active grants by org and server.
CREATE INDEX allowlist_grants_by_org_active
    ON allowlist_grants (org_id, server_slug)
    WHERE revoked_at IS NULL;

CREATE FUNCTION garmr_allowlist_grants_stay_revoked() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF OLD.revoked_at IS NOT NULL
       AND (NEW.revoked_at IS DISTINCT FROM OLD.revoked_at
            OR NEW.revoked_by IS DISTINCT FROM OLD.revoked_by) THEN
        RAISE EXCEPTION 'garmr: a revoked allowlist grant stays revoked'
            USING ERRCODE = 'GR001';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER allowlist_grants_no_delete
    BEFORE DELETE OR TRUNCATE ON allowlist_grants
    FOR EACH STATEMENT EXECUTE FUNCTION garmr_reject_change();

CREATE TRIGGER allowlist_grants_allow_changes
    BEFORE UPDATE ON allowlist_grants
    FOR EACH ROW EXECUTE FUNCTION garmr_allow_changes_to('revoked_at', 'revoked_by');

CREATE TRIGGER allowlist_grants_stay_revoked
    BEFORE UPDATE ON allowlist_grants
    FOR EACH ROW EXECUTE FUNCTION garmr_allowlist_grants_stay_revoked();

CREATE TRIGGER allowlist_grants_notify
    AFTER INSERT OR UPDATE ON allowlist_grants
    FOR EACH STATEMENT EXECUTE FUNCTION garmr_notify_control_change();
