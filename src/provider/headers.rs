//! Header rules shared by each wire format's edge: keeping a provider's
//! request ID, and filtering headers through an allowlist.

use axum::http::{HeaderMap, HeaderName};

/// Longest upstream request ID kept; providers' are 20 to 40 characters.
const MAX_UPSTREAM_REQUEST_ID_LEN: usize = 128;
/// Kept in place of a malformed upstream request ID.
const INVALID_UPSTREAM_REQUEST_ID: &str = "invalid";

/// The provider's request ID from header `name`, to store with the record.
/// Upstream controls it, so anything but a short `[A-Za-z0-9_-]` value is
/// replaced by `invalid` before it reaches logs or the ledger.
pub(crate) fn upstream_request_id(headers: &HeaderMap, name: &HeaderName) -> Option<String> {
    let value = headers.get(name)?;
    let well_formed = value.to_str().ok().filter(|id| {
        !id.is_empty()
            && id.len() <= MAX_UPSTREAM_REQUEST_ID_LEN
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    });
    Some(
        well_formed
            .unwrap_or(INVALID_UPSTREAM_REQUEST_ID)
            .to_string(),
    )
}

/// The headers named in `names`, or starting with `prefix`; nothing else.
pub(crate) fn allowlisted(headers: &HeaderMap, names: &[HeaderName], prefix: &str) -> HeaderMap {
    headers
        .iter()
        .filter(|(name, _)| names.contains(name) || name.as_str().starts_with(prefix))
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}
