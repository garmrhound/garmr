//! `GET /admin/v1/requests/{id}` (5a slice 5): what each phase of one
//! request decided (routed to X, refused by Y because Z), by the gateway's
//! request ID (`x-garmr-request-id`), from `request_decisions`.
//!
//! The rows are best-effort (`store::decisions`), so a 404 never means the
//! request did not happen: its record may have been dropped under
//! back-pressure or on a failed write, expired after
//! `database.decision_retention_days`, or never stored (a gateway in
//! ephemeral mode, without the admin API, or with retention 0). The answer
//! holds no request or response text: phases, outcomes, configured provider
//! and alias names, reason codes, upstream statuses and times.

use axum::{Json, extract::State};
use serde::Serialize;
use time::OffsetDateTime;

use super::{AdminState, error::ApiError, extract::Id};
use crate::request_id::RequestId;

const NOT_HELD: &str = "no decision record is held for that request id: it may never have \
                        existed, or its record was dropped, expired or never stored";

/// One request's decisions.
#[derive(Serialize)]
pub struct RequestDecisions {
    request_id: String,
    #[serde(with = "time::serde::rfc3339")]
    recorded_at: OffsetDateTime,
    /// One object per phase, in the order the phases ran.
    decisions: serde_json::Value,
}

/// The decisions of `id`.
///
/// # Errors
/// 404 `not_found` for an id not held, including one not shaped like a
/// gateway request id (which is never stored). The id is read by name
/// ([`Id`]), as every admin route's is: in single-port mode the router sits
/// under `/admin/{*rest}`, whose capture a bare `Path<String>` would also
/// find, and so refuse every lookup.
pub async fn request_decisions(
    State(state): State<AdminState>,
    id: Result<Id<String>, ApiError>,
) -> Result<Json<RequestDecisions>, ApiError> {
    let Id(id) = id.map_err(|_| ApiError::not_found(NOT_HELD))?;
    if !RequestId::is_gateway_id(&id) {
        return Err(ApiError::not_found(NOT_HELD));
    }
    let mut conn = state.conn().await?;
    let row: Option<(OffsetDateTime, serde_json::Value)> = sqlx::query_as(
        "SELECT recorded_at, decisions FROM request_decisions WHERE request_id = $1",
    )
    .bind(&id)
    .fetch_optional(&mut *conn)
    .await?;
    let (recorded_at, decisions) = row.ok_or_else(|| ApiError::not_found(NOT_HELD))?;
    Ok(Json(RequestDecisions {
        request_id: id,
        recorded_at,
        decisions,
    }))
}
