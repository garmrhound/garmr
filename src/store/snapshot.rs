//! Loads the control snapshot: every key a request may use, with its owner.

use std::sync::Arc;

use time::OffsetDateTime;
use uuid::Uuid;

use super::PgStore;
use crate::{
    control::{ControlSnapshot, KeyRecord},
    identity::Identity,
    pricing::Catalogs,
};

/// One statement, so the result is a consistent view even while admin
/// changes commit. A key is usable when it is active and not yet expired,
/// and its membership, team, developer and org are all live. Expiry is
/// checked again on every lookup.
const USABLE_KEYS: &str = "
    SELECT k.id AS key_id, k.label AS key_label, k.key_sha256, k.expires_at, k.trusted,
           m.id AS membership_id,
           o.id AS org_id, o.slug AS org,
           t.id AS team_id, t.slug AS team,
           d.id AS developer_id, d.slug AS developer
    FROM keys k
    JOIN memberships m ON m.id = k.membership_id
    JOIN teams t ON t.id = m.team_id
    JOIN developers d ON d.id = m.developer_id
    JOIN orgs o ON o.id = m.org_id
    WHERE k.status = 'active'
      AND (k.expires_at IS NULL OR k.expires_at > now())
      AND m.removed_at IS NULL
      AND t.archived_at IS NULL
      AND d.archived_at IS NULL
      AND o.archived_at IS NULL";

#[derive(sqlx::FromRow)]
struct KeyRow {
    key_id: Uuid,
    key_label: String,
    key_sha256: Vec<u8>,
    expires_at: Option<OffsetDateTime>,
    trusted: bool,
    membership_id: Uuid,
    org_id: Uuid,
    org: String,
    team_id: Uuid,
    team: String,
    developer_id: Uuid,
    developer: String,
}

impl TryFrom<KeyRow> for KeyRecord {
    type Error = sqlx::Error;

    fn try_from(row: KeyRow) -> Result<Self, Self::Error> {
        // The schema keeps hashes at 32 bytes (`keys_sha256_length`).
        let key_sha256 = row
            .key_sha256
            .try_into()
            .map_err(|_| sqlx::Error::Decode("a key hash is not 32 bytes".into()))?;
        let identity = Identity {
            key_id: row.key_id,
            key_label: row.key_label,
            membership_id: row.membership_id,
            org_id: row.org_id,
            org: row.org,
            team_id: row.team_id,
            team: row.team,
            developer_id: row.developer_id,
            developer: row.developer,
        };
        Ok(Self {
            key_sha256,
            identity: Arc::new(identity),
            expires_at: row.expires_at,
        })
    }
}

/// Server-side limits, so a reload stuck behind a lock (say, a migration
/// holding `keys`) gives up on the server too, not just in the gateway.
/// Repeatable read: the keys and the rules come from one moment.
const LOAD_LIMITS: [&str; 3] = [
    "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY",
    "SET LOCAL statement_timeout = '8s'",
    "SET LOCAL lock_timeout = '2s'",
];

impl PgStore {
    /// Reads the whole control snapshot (keys, and each org's budgets,
    /// policies and every provider's price overrides) in one read-only
    /// transaction with a statement and lock timeout. Each org gets a price
    /// book for every provider in `catalogs` (one catalog converts), with
    /// that provider's overrides; a provider without a catalog has no book.
    ///
    /// # Errors
    /// Postgres is unreachable or too slow, or a row doesn't decode.
    pub async fn load_snapshot(
        &self,
        catalogs: impl Into<Catalogs>,
    ) -> Result<ControlSnapshot, sqlx::Error> {
        let catalogs = catalogs.into();
        let mut tx = self.pool().begin().await?;
        for limit in LOAD_LIMITS {
            sqlx::query(limit).execute(&mut *tx).await?;
        }
        let rows: Vec<KeyRow> = sqlx::query_as(USABLE_KEYS).fetch_all(&mut *tx).await?;
        let rules = super::rules::load(&mut tx, &catalogs).await?;
        #[cfg(feature = "mcp")]
        let mcp_grants = super::mcp_grants::load(&mut tx).await?;
        tx.commit().await?;
        let trusted_keys: Vec<Uuid> = rows
            .iter()
            .filter(|row| row.trusted)
            .map(|row| row.key_id)
            .collect();
        let keys = rows
            .into_iter()
            .map(KeyRecord::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        let snapshot = ControlSnapshot::new(keys)
            .with_rules(rules)
            .with_trusted_keys(trusted_keys);
        #[cfg(feature = "mcp")]
        let snapshot = snapshot.with_mcp_grants(mcp_grants);
        Ok(snapshot)
    }
}
