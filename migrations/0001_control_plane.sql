-- Control plane: who may call the gateway and what they may spend (ADR 0003).
--
-- The database enforces these rules itself, whoever writes: the gateway, the
-- admin API, the seed or someone in psql. They guard against bugs and
-- mistakes; they don't stop the tables' owner, who can drop a trigger. Later
-- migrations must not weaken them.
--   * No row is ever deleted. Orgs, teams and developers are archived,
--     memberships removed, keys revoked.
--   * Budgets, policies and price overrides are versioned: a change is a new
--     row. Rows are never edited.
--   * Only the columns listed in each table's allow-list trigger may change.
--   * A revoked key stays revoked.
--   * Every change to these tables sends NOTIFY garmr_control with the table's
--     name, so each gateway reloads its in-memory snapshot.
-- A refused change raises SQLSTATE GR001 (store::FORBIDDEN_CHANGE_SQLSTATE).
-- Constraints are named so later migrations can replace them.
--
-- Requires Postgres 15 or later (UNIQUE NULLS NOT DISTINCT).

-- Shared value rules.

-- Text that is safe to show in logs, API responses and a UI: 1 to max_len
-- characters, no leading or trailing spaces, and none of the control,
-- invisible, space-lookalike, bidi, filler, tag, private-use or
-- line-separator characters used to spoof text, smuggle hidden text or
-- forge log lines. Characters are listed by code point, so the rule doesn't
-- depend on the database's locale. Output must still be escaped for HTML.
CREATE FUNCTION garmr_is_display_text(value text, max_len integer) RETURNS boolean
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
SET search_path = pg_catalog, pg_temp
RETURN char_length(value) BETWEEN 1 AND max_len
    AND value = btrim(value)
    AND value !~ '[\x01-\x1f\x7f-\xa0\xad\u034f\u0600-\u0605\u061c\u06dd\u070f\u0890-\u0891\u08e2\u115f-\u1160\u1680\u17b4-\u17b5\u180b-\u180e\u2000-\u200f\u2028-\u202f\u205f-\u206f\u2800\u3000\u3164\ue000-\uf8ff\ufe00-\ufe0f\ufeff\uffa0\ufff9-\ufffb\U00013430-\U0001343f\U0001d173-\U0001d17a\U000e0000-\U000e007f\U000e0100-\U000e01ef]';

-- URL-safe identifier: lowercase letters, digits and inner hyphens. Never
-- shaped like a UUID, so a path segment can't be read as both.
CREATE DOMAIN garmr_slug AS text
    CONSTRAINT garmr_slug_format
        CHECK (VALUE ~ '^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$'
               AND VALUE !~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$');

-- A name shown to people.
CREATE DOMAIN garmr_name AS text
    CONSTRAINT garmr_name_display CHECK (garmr_is_display_text(VALUE, 200));

-- Who made a change: `bootstrap-admin`, `seed`, later an SSO subject.
CREATE DOMAIN garmr_actor AS text
    CONSTRAINT garmr_actor_display CHECK (garmr_is_display_text(VALUE, 200));

-- A model ID, as in src/model_name.rs.
CREATE DOMAIN garmr_model AS text
    CONSTRAINT garmr_model_format CHECK (VALUE ~ '^[A-Za-z0-9._:@/-]{1,128}$');

-- A price in micro-USD per million tokens: above zero, at most $1,000/MTok
-- (pricing::catalog::MAX_RATE).
CREATE DOMAIN garmr_rate AS bigint
    CONSTRAINT garmr_rate_range CHECK (VALUE BETWEEN 1 AND 1000000000);

-- Trigger functions. Each pins search_path so a same-named object in another
-- schema can't stand in for a built-in.

-- Refuses the operation outright.
CREATE FUNCTION garmr_reject_change() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    RAISE EXCEPTION 'garmr: % is not allowed on %', TG_OP, TG_TABLE_NAME
        USING ERRCODE = 'GR001';
END
$$;

-- Lets an UPDATE through only if it changes nothing outside the columns named
-- in the trigger's arguments. An allow-list, so a column added later is
-- frozen until a migration says otherwise.
CREATE FUNCTION garmr_allow_changes_to() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF (to_jsonb(OLD) - TG_ARGV) IS DISTINCT FROM (to_jsonb(NEW) - TG_ARGV) THEN
        RAISE EXCEPTION 'garmr: only % may change on %',
            array_to_string(TG_ARGV, ', '), TG_TABLE_NAME
            USING ERRCODE = 'GR001';
    END IF;
    RETURN NEW;
END
$$;

-- Tells every gateway that a control table changed. Postgres delivers the
-- notice only if the transaction commits, and folds repeats within one
-- transaction into one. Notices are lost while a listener is disconnected,
-- so the gateway also reloads on reconnect and on a timer.
CREATE FUNCTION garmr_notify_control_change() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    PERFORM pg_notify('garmr_control', TG_TABLE_NAME);
    RETURN NULL;
END
$$;

-- Who.

CREATE TABLE orgs (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    slug        garmr_slug NOT NULL,
    name        garmr_name NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    archived_at timestamptz,
    CONSTRAINT orgs_slug_unique UNIQUE (slug)
);

CREATE TABLE teams (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id      uuid NOT NULL,
    slug        garmr_slug NOT NULL,
    name        garmr_name NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now(),
    archived_at timestamptz,
    CONSTRAINT teams_org_fk FOREIGN KEY (org_id) REFERENCES orgs (id),
    CONSTRAINT teams_slug_unique UNIQUE (org_id, slug),
    CONSTRAINT teams_org_id_unique UNIQUE (org_id, id)  -- target of composite keys
);

CREATE TABLE developers (
    id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id       uuid NOT NULL,
    slug         garmr_slug NOT NULL,
    display_name garmr_name NOT NULL,
    email        text,
    created_at   timestamptz NOT NULL DEFAULT now(),
    archived_at  timestamptz,
    CONSTRAINT developers_org_fk FOREIGN KEY (org_id) REFERENCES orgs (id),
    CONSTRAINT developers_email_format
        CHECK (garmr_is_display_text(email, 320) AND email ~ '^[^@ ]+@[^@ ]+$'),
    CONSTRAINT developers_slug_unique UNIQUE (org_id, slug),
    CONSTRAINT developers_org_id_unique UNIQUE (org_id, id)
);

-- A developer in a team. Developer budgets attach here, so the same person in
-- two teams has two budgets. Both foreign keys carry org_id, so a membership
-- can't join a team and a developer from different orgs.
CREATE TABLE memberships (
    id           uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id       uuid NOT NULL,
    team_id      uuid NOT NULL,
    developer_id uuid NOT NULL,
    created_at   timestamptz NOT NULL DEFAULT now(),
    removed_at   timestamptz,
    CONSTRAINT memberships_team_fk
        FOREIGN KEY (org_id, team_id) REFERENCES teams (org_id, id),
    CONSTRAINT memberships_developer_fk
        FOREIGN KEY (org_id, developer_id) REFERENCES developers (org_id, id),
    CONSTRAINT memberships_once_per_team UNIQUE (team_id, developer_id),
    CONSTRAINT memberships_org_team_id_unique UNIQUE (org_id, team_id, id)
);
CREATE INDEX memberships_by_developer ON memberships (org_id, developer_id);

-- A gateway key. The team charged is the membership's team. Only the SHA-256
-- of the key is stored.
CREATE TABLE keys (
    id            uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    membership_id uuid NOT NULL,
    label         garmr_name NOT NULL,
    key_sha256    bytea NOT NULL,
    status        text NOT NULL DEFAULT 'active',
    expires_at    timestamptz,
    created_at    timestamptz NOT NULL DEFAULT now(),
    revoked_at    timestamptz,
    CONSTRAINT keys_membership_fk FOREIGN KEY (membership_id) REFERENCES memberships (id),
    CONSTRAINT keys_sha256_length CHECK (octet_length(key_sha256) = 32),
    CONSTRAINT keys_status_known CHECK (status IN ('active', 'revoked')),
    CONSTRAINT keys_revoked_at_matches_status
        CHECK ((status = 'revoked') = (revoked_at IS NOT NULL)),
    CONSTRAINT keys_sha256_unique UNIQUE (key_sha256),
    CONSTRAINT keys_label_unique UNIQUE (membership_id, label),
    CONSTRAINT keys_membership_id_unique UNIQUE (membership_id, id)  -- for the ledger
);

CREATE FUNCTION garmr_keys_stay_revoked() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF OLD.status = 'revoked'
       AND (NEW.status <> 'revoked' OR NEW.revoked_at IS DISTINCT FROM OLD.revoked_at) THEN
        RAISE EXCEPTION 'garmr: a revoked key stays revoked' USING ERRCODE = 'GR001';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER orgs_allow_changes BEFORE UPDATE ON orgs
    FOR EACH ROW EXECUTE FUNCTION garmr_allow_changes_to('name', 'archived_at');
CREATE TRIGGER teams_allow_changes BEFORE UPDATE ON teams
    FOR EACH ROW EXECUTE FUNCTION garmr_allow_changes_to('name', 'archived_at');
CREATE TRIGGER developers_allow_changes BEFORE UPDATE ON developers
    FOR EACH ROW EXECUTE FUNCTION garmr_allow_changes_to('display_name', 'email', 'archived_at');
CREATE TRIGGER memberships_allow_changes BEFORE UPDATE ON memberships
    FOR EACH ROW EXECUTE FUNCTION garmr_allow_changes_to('removed_at');
CREATE TRIGGER keys_allow_changes BEFORE UPDATE ON keys
    FOR EACH ROW EXECUTE FUNCTION garmr_allow_changes_to('status', 'expires_at', 'revoked_at');
CREATE TRIGGER keys_stay_revoked BEFORE UPDATE ON keys
    FOR EACH ROW EXECUTE FUNCTION garmr_keys_stay_revoked();

-- What they may spend. Each table is a history of versions; the one in force
-- at an instant is the latest whose effective_from is at or before it.

-- One budget version. The scope decides the target:
--   org                     no team, no membership
--   team                    the team's total
--   team_default_developer  each developer in the team without their own budget
--   developer               one membership (its team is stored too, so the
--                           foreign key proves the membership is in that team)
-- A limit of NULL means "no limit on this measure". Limits are capped at 10^15
-- ($1 billion, or 10^15 tokens), as are ledger amounts (0002).
-- Spend lives in spend_counters, so a new version never resets it.
CREATE TABLE budgets (
    id             uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id         uuid NOT NULL,
    scope          text NOT NULL,
    team_id        uuid,
    membership_id  uuid,
    period         text NOT NULL,
    limit_micros   bigint,
    limit_tokens   bigint,
    enabled        boolean NOT NULL DEFAULT true,
    effective_from timestamptz NOT NULL,
    created_at     timestamptz NOT NULL DEFAULT now(),
    created_by     garmr_actor NOT NULL,
    CONSTRAINT budgets_org_fk FOREIGN KEY (org_id) REFERENCES orgs (id),
    CONSTRAINT budgets_team_fk FOREIGN KEY (org_id, team_id) REFERENCES teams (org_id, id),
    CONSTRAINT budgets_membership_fk
        FOREIGN KEY (org_id, team_id, membership_id)
        REFERENCES memberships (org_id, team_id, id),
    CONSTRAINT budgets_scope_known
        CHECK (scope IN ('org', 'team', 'team_default_developer', 'developer')),
    CONSTRAINT budgets_target_matches_scope
        CHECK (CASE scope
                   WHEN 'org' THEN team_id IS NULL AND membership_id IS NULL
                   WHEN 'developer' THEN team_id IS NOT NULL AND membership_id IS NOT NULL
                   ELSE team_id IS NOT NULL AND membership_id IS NULL
               END),
    CONSTRAINT budgets_period_known CHECK (period IN ('daily', 'weekly', 'monthly')),
    CONSTRAINT budgets_limit_micros_range CHECK (limit_micros BETWEEN 0 AND 1000000000000000),
    CONSTRAINT budgets_limit_tokens_range CHECK (limit_tokens BETWEEN 0 AND 1000000000000000),
    CONSTRAINT budgets_enabled_has_limit
        CHECK (NOT enabled OR limit_micros IS NOT NULL OR limit_tokens IS NOT NULL),
    CONSTRAINT budgets_effective_from_finite CHECK (isfinite(effective_from)),
    CONSTRAINT budgets_one_version_per_start
        UNIQUE NULLS NOT DISTINCT (org_id, scope, team_id, membership_id, period, effective_from)
);

-- One policy version, for an org (team_id NULL) or one team. A NULL setting
-- inherits: team, then org, then the built-in default.
CREATE TABLE policies (
    id                   uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id               uuid NOT NULL,
    team_id              uuid,
    on_store_unavailable text,
    on_budget_exhausted  text,
    on_unknown_model     text,
    effective_from       timestamptz NOT NULL,
    created_at           timestamptz NOT NULL DEFAULT now(),
    created_by           garmr_actor NOT NULL,
    CONSTRAINT policies_org_fk FOREIGN KEY (org_id) REFERENCES orgs (id),
    CONSTRAINT policies_team_fk FOREIGN KEY (org_id, team_id) REFERENCES teams (org_id, id),
    CONSTRAINT policies_on_store_unavailable_known
        CHECK (on_store_unavailable IN ('allow', 'block')),
    CONSTRAINT policies_on_budget_exhausted_known
        CHECK (on_budget_exhausted IN ('block', 'alert')),
    CONSTRAINT policies_on_unknown_model_known
        CHECK (on_unknown_model IN ('charge_reservation', 'block')),
    CONSTRAINT policies_effective_from_finite CHECK (isfinite(effective_from)),
    CONSTRAINT policies_one_version_per_start
        UNIQUE NULLS NOT DISTINCT (org_id, team_id, effective_from)
);

-- One version of an org's negotiated prices (pricing::PriceOverride). Rates
-- are all set or all NULL (catalog rates); model NULL applies to every model.
-- `version` is recorded on each ledger entry it priced.
CREATE TABLE price_overrides (
    id                    uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    org_id                uuid NOT NULL,
    model                 garmr_model,
    version               bigint NOT NULL,
    effective_from        timestamptz NOT NULL,
    input_micros          garmr_rate,
    output_micros         garmr_rate,
    cache_write_5m_micros garmr_rate,
    cache_write_1h_micros garmr_rate,
    cache_read_micros     garmr_rate,
    discount_ppm          integer NOT NULL DEFAULT 0,
    created_at            timestamptz NOT NULL DEFAULT now(),
    created_by            garmr_actor NOT NULL,
    CONSTRAINT price_overrides_org_fk FOREIGN KEY (org_id) REFERENCES orgs (id),
    CONSTRAINT price_overrides_version_positive CHECK (version > 0),
    CONSTRAINT price_overrides_rates_all_or_none
        CHECK (num_nulls(input_micros, output_micros, cache_write_5m_micros,
                         cache_write_1h_micros, cache_read_micros) IN (0, 5)),
    CONSTRAINT price_overrides_discount_range CHECK (discount_ppm BETWEEN 0 AND 999999),
    CONSTRAINT price_overrides_effective_from_finite CHECK (isfinite(effective_from)),
    CONSTRAINT price_overrides_version_unique UNIQUE (org_id, version),
    CONSTRAINT price_overrides_one_version_per_start
        UNIQUE NULLS NOT DISTINCT (org_id, model, effective_from)
);

-- Rules applied to every table above.
DO $$
DECLARE
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['budgets', 'policies', 'price_overrides'] LOOP
        EXECUTE format('CREATE TRIGGER %I BEFORE UPDATE ON %I
                        FOR EACH ROW EXECUTE FUNCTION garmr_reject_change()',
                       t || '_no_update', t);
    END LOOP;

    FOREACH t IN ARRAY ARRAY['orgs', 'teams', 'developers', 'memberships', 'keys',
                             'budgets', 'policies', 'price_overrides'] LOOP
        EXECUTE format('CREATE TRIGGER %I BEFORE DELETE ON %I
                        FOR EACH ROW EXECUTE FUNCTION garmr_reject_change()',
                       t || '_no_delete', t);
        EXECUTE format('CREATE TRIGGER %I BEFORE TRUNCATE ON %I
                        FOR EACH STATEMENT EXECUTE FUNCTION garmr_reject_change()',
                       t || '_no_truncate', t);
        EXECUTE format('CREATE TRIGGER %I AFTER INSERT OR UPDATE ON %I
                        FOR EACH STATEMENT EXECUTE FUNCTION garmr_notify_control_change()',
                       t || '_notify', t);
    END LOOP;
END
$$;
