//! Extractors whose failures are [`ApiError`]s with fixed messages, and the
//! list paging shared by every list route.

use axum::{
    extract::{FromRequest, FromRequestParts, Path},
    http::request::Parts,
};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};

use super::error::ApiError;
use crate::admin::queries::Page;

/// A JSON request body. Every body type denies unknown fields.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(ApiError))]
pub struct Body<T>(pub T);

/// The path parameter named `id`, such as an org's id or slug. Read by name:
/// in single-port mode the router is mounted under `/admin/{*rest}`, so a
/// request carries that capture beside its own, and a bare `Path<T>` would
/// find two parameters and refuse every route that takes an id.
pub struct Id<T>(pub T);

impl<S, T> FromRequestParts<S> for Id<T>
where
    S: Send + Sync,
    T: DeserializeOwned + Send,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        #[derive(Deserialize)]
        struct Named<T> {
            id: T,
        }
        let Path(Named { id }) = Path::<Named<T>>::from_request_parts(parts, state).await?;
        Ok(Self(id))
    }
}

/// Query parameters.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(ApiError))]
pub struct Params<T>(pub T);

/// Page size when `limit` is left out.
pub const DEFAULT_PAGE: u32 = 100;

/// `?after=<last id of the previous page>&limit=<1..500>`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageParams<K> {
    after: Option<K>,
    limit: Option<u32>,
}

impl<K> PageParams<K> {
    /// # Errors
    /// 400 for a limit outside 1..=500.
    pub fn page(self) -> Result<Page<K>, ApiError> {
        Page::new(self.after, self.limit.unwrap_or(DEFAULT_PAGE))
            .ok_or_else(|| ApiError::bad_request("limit must be from 1 to 500"))
    }
}

/// One page of a list. `next_after` is the cursor for the next page, or
/// `null` when this page was the last.
#[derive(Debug, Serialize)]
pub struct Listed<T, K> {
    pub data: Vec<T>,
    pub next_after: Option<K>,
}

impl<T, K> Listed<T, K> {
    /// `cursor` gives a row's id; a full page has a next page (possibly
    /// empty), a short one doesn't.
    pub fn new<P>(data: Vec<T>, page: Page<P>, cursor: impl Fn(&T) -> K) -> Self {
        let full = data.len() >= page.limit() as usize;
        let next_after = full.then(|| data.last().map(&cursor)).flatten();
        Self { data, next_after }
    }
}

/// For a nullable field that may also be left out: missing is `None`,
/// `null` is `Some(None)`.
pub fn nullable<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}
