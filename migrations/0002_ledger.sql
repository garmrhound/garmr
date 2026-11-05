-- Spend: the counters budgets are checked against, the ledger every charge is
-- traced in, and the admin audit log (ADR 0002, ADR 0003).
--
-- Rules, as in 0001: the ledger and audit log are append-only; spend counters
-- are never deleted (that would reset spend) and keep their identity; a
-- settle must match its reserve. None of these tables notifies: they are
-- written on the request path. Their checks are plain CHECK constraints, not
-- domains, so a later rule change never has to lock and rescan the ledger.

-- Amounts and token counts are capped at 10^15 (budgets.limit_* in 0001), so
-- a single addition can't overflow a bigint; a counter would need thousands
-- of maximum-size charges to. An overflow is an error, and the reserve fails
-- closed.

-- Running spend for one subject in one period, charged to the period a
-- request started in. Keyed by subject, never by budget version, so changing
-- a limit never resets spend. A reserve adds to all nine of its counters (in
-- one fixed order: subject_kind, subject_id, period, period_start); a settle
-- applies final − reserved to the same counters with a plain UPDATE.
CREATE TABLE spend_counters (
    subject_kind text NOT NULL,
    subject_id   uuid NOT NULL,
    period       text NOT NULL,
    period_start date NOT NULL,
    spent_micros bigint NOT NULL DEFAULT 0,
    spent_tokens bigint NOT NULL DEFAULT 0,
    PRIMARY KEY (subject_kind, subject_id, period, period_start),
    CONSTRAINT spend_counters_subject_kind_known
        CHECK (subject_kind IN ('org', 'team', 'membership')),
    CONSTRAINT spend_counters_period_known CHECK (period IN ('daily', 'weekly', 'monthly')),
    -- Weeks start on the ISO Monday and months on the 1st (period.rs).
    CONSTRAINT spend_counters_period_start_aligned
        CHECK (isfinite(period_start)
               AND CASE period
                       WHEN 'weekly' THEN extract(isodow FROM period_start) = 1
                       WHEN 'monthly' THEN extract(day FROM period_start) = 1
                       ELSE true
                   END),
    CONSTRAINT spend_counters_spent_micros_not_negative CHECK (spent_micros >= 0),
    CONSTRAINT spend_counters_spent_tokens_not_negative CHECK (spent_tokens >= 0)
) WITH (
    fillfactor = 80,                         -- room for in-page (HOT) updates
    autovacuum_vacuum_scale_factor = 0.01    -- a few hot rows take every update
);

-- `UPDATE OF` fires only when a statement sets these columns, so the hot
-- path's `SET spent_micros = …` pays nothing for it.
CREATE TRIGGER spend_counters_keep_identity
    BEFORE UPDATE OF subject_kind, subject_id, period, period_start ON spend_counters
    FOR EACH ROW EXECUTE FUNCTION garmr_reject_change();

-- Each flag is a short lowercase word; at most 32 of them.
CREATE FUNCTION garmr_valid_flags(flags text[]) RETURNS boolean
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
SET search_path = pg_catalog, pg_temp
RETURN cardinality(flags) <= 32
    AND NOT EXISTS (SELECT 1 FROM unnest(flags) AS f
                    WHERE f IS NULL OR f !~ '^[a-z0-9_]{1,64}$');

-- One request's reservation (`reserve`) and final charge (`settle`). Written
-- once each: the primary key makes a replay harmless, and a cleanup job can
-- later add a missing settle. The org, team, membership and key must belong
-- together, and a settle must name the same ones (and start time) as its
-- reserve, so a request can't charge one team for another's key.
--
-- One table, never partitioned: idempotency needs the request ID alone to be
-- unique, and a settle can come long after its reserve.
CREATE TABLE ledger_entries (
    request_id            text NOT NULL,
    kind                  text NOT NULL,
    at                    timestamptz NOT NULL DEFAULT now(),
    started_at            timestamptz NOT NULL,
    org_id                uuid NOT NULL,
    team_id               uuid NOT NULL,
    membership_id         uuid NOT NULL,
    key_id                uuid NOT NULL,
    -- reserve: the amount held; settle: the final charge.
    amount_micros         bigint NOT NULL,
    tokens                bigint NOT NULL,
    requested_model       text,
    catalog_version       text,
    override_version      bigint,
    flags                 text[] NOT NULL DEFAULT '{}',
    -- Settle only: what Anthropic reported, and how the request ended.
    response_model        text,
    input_tokens          bigint,
    output_tokens         bigint,
    cache_write_5m_tokens bigint,
    cache_write_1h_tokens bigint,
    cache_read_tokens     bigint,
    web_search_requests   bigint,
    web_fetch_requests    bigint,
    service_tier          text,  -- usage::dimension values, including `unknown`
    inference_geo         text,
    speed                 text,
    outcome               text,
    PRIMARY KEY (request_id, kind),
    CONSTRAINT ledger_entries_membership_fk
        FOREIGN KEY (org_id, team_id, membership_id)
        REFERENCES memberships (org_id, team_id, id),
    CONSTRAINT ledger_entries_key_fk
        FOREIGN KEY (membership_id, key_id) REFERENCES keys (membership_id, id),
    CONSTRAINT ledger_entries_override_fk
        FOREIGN KEY (org_id, override_version) REFERENCES price_overrides (org_id, version),
    CONSTRAINT ledger_entries_request_id_format
        CHECK (request_id ~ '^req_garmr_[0-9a-f]{32}$'),
    CONSTRAINT ledger_entries_kind_known CHECK (kind IN ('reserve', 'settle')),
    CONSTRAINT ledger_entries_times_finite CHECK (isfinite(at) AND isfinite(started_at)),
    CONSTRAINT ledger_entries_amount_range CHECK (amount_micros BETWEEN 0 AND 1000000000000000),
    CONSTRAINT ledger_entries_tokens_range CHECK (tokens BETWEEN 0 AND 1000000000000000),
    CONSTRAINT ledger_entries_usage_not_negative
        CHECK (input_tokens >= 0 AND output_tokens >= 0 AND cache_write_5m_tokens >= 0
               AND cache_write_1h_tokens >= 0 AND cache_read_tokens >= 0
               AND web_search_requests >= 0 AND web_fetch_requests >= 0),
    CONSTRAINT ledger_entries_models_format
        CHECK (requested_model ~ '^[A-Za-z0-9._:@/-]{1,128}$'
               AND response_model ~ '^[A-Za-z0-9._:@/-]{1,128}$'),
    CONSTRAINT ledger_entries_words_format
        CHECK (service_tier ~ '^[a-z0-9_]{1,32}$' AND inference_geo ~ '^[a-z0-9_]{1,32}$'
               AND speed ~ '^[a-z0-9_]{1,32}$' AND outcome ~ '^[a-z0-9_]{1,64}$'),
    CONSTRAINT ledger_entries_catalog_version_format
        CHECK (catalog_version ~ '^[0-9A-Za-z._-]{1,64}$'),
    CONSTRAINT ledger_entries_flags_format CHECK (garmr_valid_flags(flags)),
    CONSTRAINT ledger_entries_fields_match_kind
        CHECK (CASE kind
                   WHEN 'settle' THEN outcome IS NOT NULL
                   ELSE num_nonnulls(response_model, input_tokens, output_tokens,
                                     cache_write_5m_tokens, cache_write_1h_tokens,
                                     cache_read_tokens, web_search_requests,
                                     web_fetch_requests, service_tier, inference_geo,
                                     speed, outcome) = 0
               END)
);

-- A settle needs its reserve, with the same org, team, membership, key and
-- start time. The writer inserts settles only after their reserves commit,
-- and outage replay keeps that order.
CREATE FUNCTION garmr_settle_matches_reserve() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    matches boolean;
BEGIN
    -- The table is named through the trigger, not search_path, which is pinned.
    EXECUTE format(
        'SELECT EXISTS (SELECT 1 FROM %I.%I
                        WHERE request_id = $1 AND kind = ''reserve''
                          AND org_id = $2 AND team_id = $3 AND membership_id = $4
                          AND key_id = $5 AND started_at = $6)',
        TG_TABLE_SCHEMA, TG_TABLE_NAME)
    INTO matches
    USING NEW.request_id, NEW.org_id, NEW.team_id, NEW.membership_id, NEW.key_id,
          NEW.started_at;
    IF NOT matches THEN
        RAISE EXCEPTION 'garmr: a settle must match its reserve'
            USING ERRCODE = 'foreign_key_violation',
                  CONSTRAINT = 'ledger_entries_settle_matches_reserve',
                  TABLE = 'ledger_entries';
    END IF;
    RETURN NEW;
END
$$;

CREATE TRIGGER ledger_entries_settle_matches_reserve
    BEFORE INSERT ON ledger_entries
    FOR EACH ROW WHEN (NEW.kind = 'settle')
    EXECUTE FUNCTION garmr_settle_matches_reserve();

-- True if any object at any depth has a field whose name mentions a hash.
-- Only objects are asked for their fields, so no item raises an error.
CREATE FUNCTION garmr_has_hash_field(document jsonb) RETURNS boolean
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE
SET search_path = pg_catalog, pg_temp
RETURN jsonb_path_exists(
    document,
    'strict $.** ? (@.type() == "object").keyvalue() ? (@.key like_regex "sha256|hash" flag "i")');

-- Every admin change: who, what, before and after. Paged by id. The
-- before/after documents are written from an explicit field list, never a
-- whole row: they may not hold a key hash, and are capped at 16 KiB each.
CREATE TABLE admin_audit (
    id          bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    at          timestamptz NOT NULL DEFAULT now(),
    actor       text NOT NULL,
    action      text NOT NULL,
    entity_kind text NOT NULL,
    entity_id   uuid NOT NULL,
    before      jsonb,
    after       jsonb,
    request_id  text,
    CONSTRAINT admin_audit_actor_display CHECK (garmr_is_display_text(actor, 200)),
    CONSTRAINT admin_audit_action_format CHECK (action ~ '^[a-z_]{1,32}(\.[a-z_]{1,32})?$'),
    CONSTRAINT admin_audit_entity_kind_format CHECK (entity_kind ~ '^[a-z_]{1,32}$'),
    CONSTRAINT admin_audit_request_id_format CHECK (request_id ~ '^[A-Za-z0-9_-]{1,64}$'),
    CONSTRAINT admin_audit_no_key_hashes
        CHECK (NOT garmr_has_hash_field(before) AND NOT garmr_has_hash_field(after)),
    -- Measured as text, so compression can't hide a large document.
    CONSTRAINT admin_audit_documents_size
        CHECK (octet_length(before::text) <= 16384 AND octet_length(after::text) <= 16384)
);

DO $$
DECLARE
    t text;
BEGIN
    FOREACH t IN ARRAY ARRAY['ledger_entries', 'admin_audit'] LOOP
        EXECUTE format('CREATE TRIGGER %I BEFORE UPDATE OR DELETE ON %I
                        FOR EACH ROW EXECUTE FUNCTION garmr_reject_change()',
                       t || '_append_only', t);
    END LOOP;

    FOREACH t IN ARRAY ARRAY['spend_counters', 'ledger_entries', 'admin_audit'] LOOP
        EXECUTE format('CREATE TRIGGER %I BEFORE TRUNCATE ON %I
                        FOR EACH STATEMENT EXECUTE FUNCTION garmr_reject_change()',
                       t || '_no_truncate', t);
    END LOOP;
END
$$;

CREATE TRIGGER spend_counters_no_delete BEFORE DELETE ON spend_counters
    FOR EACH ROW EXECUTE FUNCTION garmr_reject_change();
