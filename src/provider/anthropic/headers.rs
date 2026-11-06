//! Anthropic's header rules: which client headers go upstream, which
//! response headers come back, and how its `request-id` is kept. Both
//! directions are allowlists, so the gateway key, cookies, proxy headers and
//! operator details (such as the Anthropic organisation id) never cross.

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};

const UPSTREAM_REQUEST_ID: HeaderName = HeaderName::from_static("request-id");
pub(crate) const ANTHROPIC_BETA: HeaderName = HeaderName::from_static("anthropic-beta");

/// Client headers forwarded to Anthropic. Everything else is dropped.
const FORWARDED_REQUEST_HEADERS: [HeaderName; 4] = [
    header::CONTENT_TYPE,
    header::ACCEPT,
    HeaderName::from_static("anthropic-version"),
    ANTHROPIC_BETA,
];

/// Anthropic headers returned to the client, plus any rate-limit header
/// (`anthropic-ratelimit-*`), which SDKs use for backoff.
/// `content-encoding` is returned because the body is passed through as-is
/// (reqwest has no decompression features enabled).
const RETURNED_RESPONSE_HEADERS: [HeaderName; 5] = [
    header::CONTENT_TYPE,
    header::CONTENT_ENCODING,
    header::RETRY_AFTER,
    UPSTREAM_REQUEST_ID,
    HeaderName::from_static("x-should-retry"),
];
const RATE_LIMIT_HEADER_PREFIX: &str = "anthropic-ratelimit-";

/// Longest Anthropic `request-id` kept; theirs are about 30 characters.
const MAX_UPSTREAM_REQUEST_ID_LEN: usize = 128;
/// Kept in place of a malformed `request-id`.
const INVALID_UPSTREAM_REQUEST_ID: &str = "invalid";

/// Anthropic's `request-id` header, to store with the record. Upstream
/// controls it, so anything but a short `[A-Za-z0-9_-]` value is replaced by
/// `invalid` before it reaches logs or the ledger.
pub(crate) fn upstream_request_id(headers: &HeaderMap) -> Option<String> {
    let value = headers.get(UPSTREAM_REQUEST_ID)?;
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

/// The allowlisted client headers, plus the operator's key.
pub(crate) fn upstream_request_headers(
    client_headers: &HeaderMap,
    auth: Option<(&HeaderName, &HeaderValue)>,
) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in &FORWARDED_REQUEST_HEADERS {
        for value in client_headers.get_all(name) {
            headers.append(name, value.clone());
        }
    }
    if let Some((name, value)) = auth {
        headers.insert(name, value.clone());
    }
    headers
}

pub(crate) fn client_response_headers(upstream_headers: &HeaderMap) -> HeaderMap {
    upstream_headers
        .iter()
        .filter(|(name, _)| {
            RETURNED_RESPONSE_HEADERS.contains(name)
                || name.as_str().starts_with(RATE_LIMIT_HEADER_PREFIX)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");

    #[test]
    fn upstream_request_ids_are_kept_only_when_well_formed() {
        // Arrange
        let header = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(UPSTREAM_REQUEST_ID, HeaderValue::from_str(value).unwrap());
            headers
        };
        let cases = [
            ("req_011CUpstream-1", "req_011CUpstream-1"),
            ("req 1", "invalid"),
            ("req_1\"x", "invalid"),
            ("", "invalid"),
        ];

        for (value, expected) in cases {
            // Act + Assert
            assert_eq!(
                upstream_request_id(&header(value)).as_deref(),
                Some(expected),
                "{value}"
            );
        }
        assert_eq!(
            upstream_request_id(&header(&"a".repeat(129))).as_deref(),
            Some("invalid")
        );
        assert_eq!(
            upstream_request_id(&header(&"a".repeat(128))).map(|id| id.len()),
            Some(128)
        );
        assert_eq!(upstream_request_id(&HeaderMap::new()), None);
    }

    #[test]
    fn only_allowlisted_request_headers_are_forwarded() {
        let mut client = HeaderMap::new();
        client.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        client.insert(header::HOST, HeaderValue::from_static("gateway.internal"));
        client.insert(
            header::PROXY_AUTHORIZATION,
            HeaderValue::from_static("Basic x"),
        );
        client.insert("forwarded", HeaderValue::from_static("for=1.2.3.4"));
        client.insert(X_API_KEY, HeaderValue::from_static("sk-garmr-client"));
        client.append("anthropic-beta", HeaderValue::from_static("a"));
        client.append("anthropic-beta", HeaderValue::from_static("b"));

        let operator_key = HeaderValue::from_static("sk-ant");
        let forwarded = upstream_request_headers(&client, Some((&X_API_KEY, &operator_key)));

        assert_eq!(forwarded.len(), 4); // content-type, 2x anthropic-beta, x-api-key
        assert_eq!(forwarded[X_API_KEY], "sk-ant");
        assert_eq!(forwarded.get_all("anthropic-beta").iter().count(), 2);
    }

    #[test]
    fn hop_by_hop_response_headers_are_dropped() {
        let mut upstream = HeaderMap::new();
        upstream.insert(header::CONNECTION, HeaderValue::from_static("close"));
        upstream.insert(
            header::TRANSFER_ENCODING,
            HeaderValue::from_static("chunked"),
        );
        upstream.insert("request-id", HeaderValue::from_static("req_1"));

        let returned = client_response_headers(&upstream);

        assert_eq!(returned.len(), 1);
        assert_eq!(returned["request-id"], "req_1");
    }
}
