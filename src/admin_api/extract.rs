//! Extractors whose failures are [`ApiError`]s with fixed messages, and the
//! list paging shared by every list route.

use axum::extract::{FromRequest, FromRequestParts};
use serde::{Deserialize, Deserializer, Serialize};

use super::error::ApiError;
use crate::admin::queries::Page;

/// A JSON request body. Every body type denies unknown fields.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(ApiError))]
pub struct Body<T>(pub T);

/// A path parameter, such as an id.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(ApiError))]
pub struct Id<T>(pub T);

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
