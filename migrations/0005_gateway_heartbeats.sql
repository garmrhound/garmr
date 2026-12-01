-- Gateway heartbeats (milestone 5a, ADR 0007). Every gateway on this
-- database writes its row with each spend resync, about once a second.
-- Two-zone strict admission (5a slice 3) reads them to count the live
-- gateways and to tell a dead gateway's claims from a live one's, always on
-- Postgres's clock. A gateway gets a new id each time it starts, and rows
-- unseen for a week are deleted by the resync.

CREATE TABLE gateway_heartbeats (
    gateway_id  uuid NOT NULL,
    started_at  timestamptz NOT NULL DEFAULT now(),
    last_seen   timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT gateway_heartbeats_pkey PRIMARY KEY (gateway_id),
    CONSTRAINT gateway_heartbeats_seen_after_start CHECK (last_seen >= started_at)
);

-- The resync reads every counter of the current periods, about once a
-- second on every gateway; counters are never deleted, so without this it
-- would scan every period ever counted. `period_start` never changes, so
-- the counters' in-page (HOT) updates are unaffected.
CREATE INDEX spend_counters_by_period_start ON spend_counters (period_start);
