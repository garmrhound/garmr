-- Admin service keys: the credentials for the admin API (milestone 2b).
-- Only the SHA-256 is stored. Like gateway keys, a revoked admin key stays
-- revoked, and its name and hash never change. Unlike them, its expiry is
-- set when it is issued and never changes either.

CREATE TABLE admin_keys (
    id          uuid PRIMARY KEY DEFAULT gen_random_uuid(),
    name        garmr_name NOT NULL,
    key_sha256  bytea NOT NULL,
    created_by  garmr_actor NOT NULL,
    status      text NOT NULL DEFAULT 'active',
    created_at  timestamptz NOT NULL DEFAULT now(),
    expires_at  timestamptz,
    revoked_at  timestamptz,
    CONSTRAINT admin_keys_name_unique UNIQUE (name),
    -- The audit actor is `admin-key:<name>` (an actor holds at most 200), so
    -- a name is a short plain identifier that can't pass for another key's
    -- (no look-alike letters) or for another actor.
    CONSTRAINT admin_keys_name_format CHECK (name ~ '^[a-z0-9][a-z0-9._-]{0,99}$'),
    CONSTRAINT admin_keys_sha256_unique UNIQUE (key_sha256),
    CONSTRAINT admin_keys_sha256_length CHECK (octet_length(key_sha256) = 32),
    CONSTRAINT admin_keys_status_known CHECK (status IN ('active', 'revoked')),
    CONSTRAINT admin_keys_revoked_at_matches_status
        CHECK ((status = 'revoked') = (revoked_at IS NOT NULL)),
    CONSTRAINT admin_keys_expiry_after_creation
        CHECK (expires_at IS NULL OR expires_at > created_at)
);

CREATE TRIGGER admin_keys_allow_changes BEFORE UPDATE ON admin_keys
    FOR EACH ROW EXECUTE FUNCTION garmr_allow_changes_to('status', 'revoked_at');
CREATE TRIGGER admin_keys_stay_revoked BEFORE UPDATE ON admin_keys
    FOR EACH ROW EXECUTE FUNCTION garmr_keys_stay_revoked();
-- Kept for good, revoked or not, so the audit log can always name the key.
CREATE TRIGGER admin_keys_no_delete BEFORE DELETE ON admin_keys
    FOR EACH ROW EXECUTE FUNCTION garmr_reject_change();
CREATE TRIGGER admin_keys_no_truncate BEFORE TRUNCATE ON admin_keys
    FOR EACH STATEMENT EXECUTE FUNCTION garmr_reject_change();
