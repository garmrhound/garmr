//! Writes the one `admin_audit` row of a change, inside its transaction.

use serde::Serialize;
use serde_json::Value;
use sqlx::{PgConnection, Postgres, Transaction};
use uuid::Uuid;

use super::{AdminError, ChangeContext, EntityKind};

/// What a change did: `action` is `<entity>.<verb>`, such as `key.revoke`.
pub(super) struct Change {
    pub action: &'static str,
    pub kind: EntityKind,
    pub id: Uuid,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

impl Change {
    /// A new row: no `before`.
    pub fn created(
        action: &'static str,
        kind: EntityKind,
        id: Uuid,
        after: &impl Serialize,
    ) -> Result<Self, AdminError> {
        Ok(Self {
            action,
            kind,
            id,
            before: None,
            after: Some(document(after)?),
        })
    }

    /// A changed row, or a new version replacing `before`.
    pub fn updated<T: Serialize>(
        action: &'static str,
        kind: EntityKind,
        id: Uuid,
        before: Option<&T>,
        after: &impl Serialize,
    ) -> Result<Self, AdminError> {
        Ok(Self {
            action,
            kind,
            id,
            before: before.map(document).transpose()?,
            after: Some(document(after)?),
        })
    }
}

/// An audit document for `row`, built from its explicit fields.
pub(super) fn document(row: &impl Serialize) -> Result<Value, AdminError> {
    serde_json::to_value(row).map_err(AdminError::Audit)
}

/// Writes the audit row. Call it on the change's own transaction, after the
/// change itself, so both commit or neither does.
pub(super) async fn record(
    conn: &mut PgConnection,
    ctx: &ChangeContext,
    change: Change,
) -> Result<(), AdminError> {
    sqlx::query(
        "INSERT INTO admin_audit (actor, action, entity_kind, entity_id, before, after, request_id)
         VALUES ($1, $2, $3, $4, $5::jsonb, $6::jsonb, $7)",
    )
    .bind(&ctx.caller)
    .bind(change.action)
    .bind(change.kind.as_str())
    .bind(change.id)
    .bind(change.before.map(|value| value.to_string()))
    .bind(change.after.map(|value| value.to_string()))
    .bind(&ctx.request_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Writes the audit row, then commits the change's transaction.
pub(super) async fn commit(
    mut tx: Transaction<'_, Postgres>,
    ctx: &ChangeContext,
    change: Change,
) -> Result<(), AdminError> {
    record(&mut tx, ctx, change).await?;
    tx.commit().await?;
    Ok(())
}
