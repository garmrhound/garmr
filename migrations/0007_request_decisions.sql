-- Request decisions (milestone 5a slice 5): what each phase of a request
-- decided, by request ID, for the admin lookup GET /admin/v1/requests/{id}.
--
-- One best-effort row per request, written by its own writer after the
-- request ends, never in the ledger's transaction: a row can be missing
-- (dropped under back-pressure or on a failed write, expired, or never
-- written by a gateway in ephemeral mode or with retention 0), so its
-- absence never means the request did not happen. Rows are deleted after
-- `[database] decision_retention_days` by an expiry pass, in batches.
--
-- Each element of `decisions` is one phase's record: phase, outcome,
-- provider slug, reason code, upstream status, alias name and time. Never
-- request or response text; a model name a client sent only as its label.
-- No foreign keys and no append-only rule: these rows are diagnostics, not
-- accounts, and expire.
CREATE TABLE request_decisions (
    request_id   text NOT NULL,
    recorded_at  timestamptz NOT NULL DEFAULT now(),
    decisions    jsonb NOT NULL,
    CONSTRAINT request_decisions_pkey PRIMARY KEY (request_id),
    CONSTRAINT request_decisions_id_shape
        CHECK (request_id ~ '^req_garmr_[0-9a-f]{32}$'),
    CONSTRAINT request_decisions_is_array
        CHECK (jsonb_typeof(decisions) = 'array'),
    -- A request has a handful of phases; nothing near this is legitimate.
    CONSTRAINT request_decisions_bounded
        CHECK (octet_length(decisions::text) <= 16384)
);

-- The expiry pass deletes by age. A btree, not BRIN: rows are deleted all
-- the time, so new ones reuse freed pages and physical order stops
-- following time.
CREATE INDEX request_decisions_by_age ON request_decisions (recorded_at);
