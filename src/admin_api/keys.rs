//! Gateway keys: issue (returned once), import by hash, list, revoke and
//! set expiry. Lists and changes show metadata only, never a hash.

use axum::{
    Extension, Json,
    extract::State,
    http::StatusCode,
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
        self, Key,
        lookup::{self, EntityRef},
        queries,
    },
    request_id::RequestId,
};

/// A SHA-256 written as hex.
const SHA256_HEX_LEN: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewKey {
    label: String,
    /// Registers an existing key by its hash instead of issuing a new one.
    key_sha256: Option<String>,
    /// Whether this key is trusted to assert an end user via header (default false).
    #[serde(default)]
    trusted: bool,
}

/// A new key: `secret` is shown this once and stored only as its hash.
#[derive(Serialize)]
struct Issued<'a> {
    key: Key,
    #[serde(skip_serializing_if = "Option::is_none")]
    secret: Option<&'a str>,
}

fn parse_sha256(text: &str) -> Result<[u8; 32], ApiError> {
    let bad = || ApiError::bad_request("key_sha256 must be 64 hex characters, not all zero");
    if text.len() != SHA256_HEX_LEN {
        return Err(bad());
    }
    let bytes: [u8; 32] = hex::decode(text)
        .map_err(|_| bad())?
        .try_into()
        .map_err(|_| bad())?;
    if bytes == [0; 32] {
        return Err(bad());
    }
    Ok(bytes)
}

pub async fn create_key(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(membership_id): Id<Uuid>,
    Body(new): Body<NewKey>,
) -> Result<Response, ApiError> {
    let hash = new.key_sha256.as_deref().map(parse_sha256).transpose()?;
    let mut conn = state.conn().await?;
    let ctx = change(&caller, &id);
    let response = match hash {
        Some(hash) => {
            let key = admin::import_key_with_trust(
                &mut conn,
                &ctx,
                membership_id,
                &new.label,
                hash,
                new.trusted,
            )
            .await?;
            let issued = Issued { key, secret: None };
            (StatusCode::CREATED, Json(issued)).into_response()
        }
        None => {
            let (key, generated) = admin::create_key_with_trust(
                &mut conn,
                &ctx,
                membership_id,
                &new.label,
                new.trusted,
            )
            .await?;
            let issued = Issued {
                key,
                secret: Some(generated.key()),
            };
            (StatusCode::CREATED, Json(issued)).into_response()
        }
    };
    Ok(response)
}

pub async fn list_keys(
    State(state): State<AdminState>,
    Id(membership_id): Id<Uuid>,
    Params(params): Params<PageParams<Uuid>>,
) -> Result<Json<Listed<Key, Uuid>>, ApiError> {
    let page = params.page()?;
    let mut conn = state.conn().await?;
    let keys = queries::list_keys(&mut conn, membership_id, page).await?;
    Ok(Json(Listed::new(keys, page, |key| key.id)))
}

pub async fn revoke_key(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(key): Id<EntityRef>,
) -> Result<Json<Key>, ApiError> {
    let mut conn = state.conn().await?;
    let key_id = lookup::key_id(&mut conn, &key).await?;
    let key = admin::revoke_key(&mut conn, &change(&caller, &id), key_id).await?;
    Ok(Json(key))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyChange {
    /// Required; `null` clears the expiry.
    #[serde(with = "time::serde::rfc3339::option")]
    expires_at: Option<OffsetDateTime>,
}

pub async fn update_key(
    State(state): State<AdminState>,
    Extension(id): Extension<RequestId>,
    Extension(caller): Extension<AdminCaller>,
    Id(key): Id<EntityRef>,
    Body(update): Body<KeyChange>,
) -> Result<Json<Key>, ApiError> {
    let mut conn = state.conn().await?;
    let key_id = lookup::key_id(&mut conn, &key).await?;
    let key =
        admin::set_key_expiry(&mut conn, &change(&caller, &id), key_id, update.expires_at).await?;
    Ok(Json(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_hash_must_be_64_hex_characters_and_not_the_placeholder() {
        // Arrange
        let good = "ab".repeat(32);

        // Act + Assert
        assert_eq!(parse_sha256(&good).unwrap(), [0xab; 32]);
        for bad in [
            "",
            "ab",
            &"zz".repeat(32),
            &"0".repeat(64),
            &"ab".repeat(33),
        ] {
            assert!(parse_sha256(bad).is_err(), "{bad}");
        }
    }
}
