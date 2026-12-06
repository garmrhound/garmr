-- Budget claims (milestone 5a slice 3, ADR 0007 Decision 3). Under the hard
-- cap, a gateway may admit from memory for one budget (a spend counter) only
-- within its claim on it: an amount it wrote here in a transaction that held
-- the counter's lock and checked `counter + every other live claim + claim
-- <= cap`. Every gateway counts every live claim, so the claims together
-- never let counted spend plus everything held cross the cap.
--
-- A claim is live while its gateway's heartbeat is within its window on
-- Postgres's clock. A dead gateway's claims are deleted by the next claim
-- on the same budget, or with the heartbeat row a week later.
--
-- Each heartbeat now says how long it stays live (`live_for_ms`, the
-- gateway's own fencing deadline plus a margin), so every gateway judges
-- another's claims by the same window, on Postgres's clock. A heartbeat
-- without one comes from a gateway that predates claims: it takes no part
-- in them. When a lapsed heartbeat is written again, the same statement
-- deletes its gateway's claims: other gateways may already have used that
-- room, so a claim never comes back to life.
ALTER TABLE gateway_heartbeats
    ADD COLUMN live_for_ms bigint,
    ADD CONSTRAINT gateway_heartbeats_live_for_positive CHECK (live_for_ms > 0);

-- A NULL measure was not claimed because the budget had no cap on it when
-- the claim was written. A gateway that later finds a cap on that measure
-- counts such a claim as unbounded, so its own claim gets no room and that
-- budget takes the Postgres path until the other gateway renews.

CREATE TABLE budget_claims (
    gateway_id    uuid NOT NULL,
    subject_kind  text NOT NULL,
    subject_id    uuid NOT NULL,
    period        text NOT NULL,
    period_start  date NOT NULL,
    claim_micros  bigint,
    claim_tokens  bigint,
    written_at    timestamptz NOT NULL DEFAULT now(),
    CONSTRAINT budget_claims_pkey
        PRIMARY KEY (gateway_id, subject_kind, subject_id, period, period_start),
    CONSTRAINT budget_claims_gateway_fkey FOREIGN KEY (gateway_id)
        REFERENCES gateway_heartbeats (gateway_id) ON DELETE CASCADE,
    -- No foreign key to spend_counters: it would make Postgres refuse a
    -- TRUNCATE of the counters before their append-only trigger can, and
    -- the claim rule creates and locks the counter before it writes.
    CONSTRAINT budget_claims_micros_not_negative CHECK (claim_micros >= 0),
    CONSTRAINT budget_claims_tokens_not_negative CHECK (claim_tokens >= 0),
    CONSTRAINT budget_claims_something_claimed
        CHECK (claim_micros IS NOT NULL OR claim_tokens IS NOT NULL)
);

-- Every claim and near-zone admission sums the live claims on one counter.
CREATE INDEX budget_claims_by_counter
    ON budget_claims (subject_kind, subject_id, period, period_start);
