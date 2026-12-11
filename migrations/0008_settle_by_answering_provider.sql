-- A settle may name another provider than its reserve (milestone 5a
-- slice 5, model aliases with fallback).
--
-- An alias's request is held once, before it is sent, at its first
-- target's provider (the `reserve` row names it). When that target fails
-- before the first byte the next is tried, and the request is settled at
-- the provider that answered, by that provider's prices: the `settle` row
-- names it, so a ledger summed by provider counts each answer where it was
-- served. Migration 0003 required a settle's provider to equal its
-- reserve's, which refused every such settle.
--
-- Everything else a settle must match is unchanged: the same org, team,
-- membership, key, start time and strategy. Replacing the function keeps
-- the trigger and its name (`ledger_entries_settle_matches_reserve`).
--
-- Expand only: it accepts more than before and nothing that was accepted
-- is refused, so a replica that has not migrated yet is unaffected (it
-- never writes such a settle).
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
                          AND enforcement = $7)',
        TG_TABLE_SCHEMA, TG_TABLE_NAME)
    INTO matches
    USING NEW.request_id, NEW.org_id, NEW.team_id, NEW.membership_id, NEW.key_id,
          NEW.started_at, NEW.enforcement;
    IF NOT matches THEN
        RAISE EXCEPTION 'garmr: a settle must match its reserve'
            USING ERRCODE = 'foreign_key_violation',
                  CONSTRAINT = 'ledger_entries_settle_matches_reserve',
                  TABLE = 'ledger_entries';
    END IF;
    RETURN NEW;
END
$$;
