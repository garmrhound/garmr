//! Admin keys: issue (bootstrap token only; the secret is returned once),
//! list and revoke (any admin credential). Lists and changes show metadata
//! only, never a hash.

use axum::{
    Extension, Json,
    extract::State,
    http::{HeaderValue, StatusCode, header::CACHE_CONTROL},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    AdminCaller, AdminState, change,
    error::ApiError,
    extract::{Body, Id, Listed, PageParams, Params},
};
use crate::{
    admin::{
        self, AdminKey,
        lookup::{self, EntityRef},
        queries,
    },
    request_id::RequestId,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewAdminKey {
    name: String,
    /// Optional; must be in the future.
    #[serde(default, with = "time::serde::rfc3339::option")]
    expires_at: Option<OffsetDateTime>,
}

/// A new admin key: `secret` is shown this once and stored only as its hash.
#[derive(Serialize)]
struct Issued<'a> {
    key: AdminKey,
    secret: &'a str,
}

pub async fn create_admin_key(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Body(new): Body<NewAdminKey>,
) -> Result<Response, ApiError> {
    // Only the bootstrap token issues admin keys, so a leaked admin key
    // can't mint another that outlives its own revocation. Revoking stays
    // open to every admin key: it can't extend anyone's access.
    if caller != AdminCaller::Bootstrap {
        return Err(ApiError::forbidden(
            "only the bootstrap admin token can issue admin keys",
        ));
    }
    let mut conn = state.conn().await?;
    let (key, generated) =
        admin::create_admin_key(&mut conn, &change(&caller, &id), &new.name, new.expires_at)
            .await?;
    let issued = Issued {
        key,
        secret: generated.key(),
    };
    let mut response = (StatusCode::CREATED, Json(issued)).into_response();
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

pub async fn list_admin_keys(
    State(state): State<AdminState>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<AdminKey, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let keys = queries::list_admin_keys(&mut conn, page).await?;
    Ok(Json(Listed::new(keys, page, |key| key.id)))
}

pub async fn revoke_admin_key(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(key): Id<EntityRef>,
) -> Result<Json<AdminKey>, ApiError> {
    let mut conn = state.conn().await?;
    let key_id = lookup::admin_key_id(&mut conn, &key).await?;
    let key = admin::revoke_admin_key(&mut conn, &change(&caller, &id), key_id).await?;
    Ok(Json(key))
}
