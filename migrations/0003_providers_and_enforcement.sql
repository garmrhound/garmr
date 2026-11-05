-- Providers and enforcement strategies.
--
-- More providers come later (Bedrock, Vertex AI, open models), and the same
-- model has different IDs and prices on each, so prices and spend are keyed
-- by provider as well as model. Budgets are enforced strictly (hold the
-- estimate before sending) or loosely (refuse only once a budget is used
-- up), set per org; a team can only make its own budgets stricter.
--
-- Expand only (see README.md): new columns have defaults matching what an
-- older gateway writes (`anthropic`, `strict`), so it keeps working during a
-- rolling deploy. Current code always sets them. The one constraint dropped
-- is replaced by a looser one that older code also satisfies.
--
-- Cheap on a big ledger: new columns are plain `text` with constant
-- defaults (no table rewrite; a domain-typed column would force one), and
-- the ledger's new CHECKs are NOT VALID (no scan under the exclusive lock).
-- They still apply to every row written from now on; existing rows predate
-- the columns. A later migration can VALIDATE them without the lock.

-- Give up rather than queue behind long transactions, which would block
-- every request queued behind this migration's lock.
SET LOCAL lock_timeout = '5s';

-- NULL inherits: from the org, then the default (strict). A team's setting
-- can only make its own budgets stricter than the org's.
ALTER TABLE policies
    ADD COLUMN enforcement text,
    ADD CONSTRAINT policies_enforcement_known CHECK (enforcement IN ('strict', 'loose'));

-- An override is for one provider's models; a provider is a lowercase slug
-- such as `anthropic`, `bedrock`, `vertex-ai` (`provider::is_valid` is the
-- same rule). Version numbers stay unique per org across providers, so the
-- ledger's (org, version) reference still holds.
ALTER TABLE price_overrides
    ADD COLUMN provider text NOT NULL DEFAULT 'anthropic',
    ADD CONSTRAINT price_overrides_provider_format
        CHECK (provider ~ '^[a-z][a-z0-9_-]{0,31}$');
ALTER TABLE price_overrides
    DROP CONSTRAINT price_overrides_one_version_per_start,
    ADD CONSTRAINT price_overrides_one_version_per_provider_start
        UNIQUE NULLS NOT DISTINCT (org_id, provider, model, effective_from);

-- Every entry names the provider that served it and the strategy it was
-- admitted under. A settle also keeps the provider's request ID (to quote to
-- its support) and any provider-specific usage dimensions beyond the common
-- columns, as one small JSON object.
ALTER TABLE ledger_entries
    ADD COLUMN provider text NOT NULL DEFAULT 'anthropic',
    ADD COLUMN enforcement text NOT NULL DEFAULT 'strict',
    ADD COLUMN upstream_request_id text,
    ADD COLUMN usage_detail jsonb,
    ADD CONSTRAINT ledger_entries_provider_format
        CHECK (provider ~ '^[a-z][a-z0-9_-]{0,31}$') NOT VALID,
    ADD CONSTRAINT ledger_entries_enforcement_known
        CHECK (enforcement IN ('strict', 'loose')) NOT VALID,
    ADD CONSTRAINT ledger_entries_upstream_request_id_format
        CHECK (upstream_request_id ~ '^[A-Za-z0-9_-]{1,128}$') NOT VALID,
    ADD CONSTRAINT ledger_entries_usage_detail_shape
        CHECK (jsonb_typeof(usage_detail) = 'object'
               AND octet_length(usage_detail::text) <= 4096) NOT VALID,
    ADD CONSTRAINT ledger_entries_settle_only_fields
        CHECK (kind = 'settle' OR num_nonnulls(upstream_request_id, usage_detail) = 0) NOT VALID;

-- A settle must also keep its reserve's provider and strategy.
CREATE OR REPLACE FUNCTION garmr_settle_matches_reserve() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    matches boolean;
BEGIN
    -- The table is named through the trigger, not search_path, which is pinned.
    EXECUTE format(
        'SELECT EXISTS (SELECT 1 FROM %I.%I
                        WHERE request_id = $1 AND kind = ''reserve''
                          AND org_id = $2 AND team_id = $3 AND membership_id = $4
                          AND key_id = $5 AND started_at = $6
                          AND provider = $7 AND enforcement = $8)',
        TG_TABLE_SCHEMA, TG_TABLE_NAME)
    INTO matches
    USING NEW.request_id, NEW.org_id, NEW.team_id, NEW.membership_id, NEW.key_id,
          NEW.started_at, NEW.provider, NEW.enforcement;
    IF NOT matches THEN
        RAISE EXCEPTION 'garmr: a settle must match its reserve'
            USING ERRCODE = 'foreign_key_violation',
                  CONSTRAINT = 'ledger_entries_settle_matches_reserve',
                  TABLE = 'ledger_entries';
    END IF;
    RETURN NEW;
END
$$;
