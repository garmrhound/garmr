//! OpenAI Chat's header rules: which client headers go upstream, which
//! response headers come back, and how its `x-request-id` is kept. Both
//! directions are allowlists, so the gateway key, cookies, proxy headers
//! and a client's `OpenAI-Organization` or `OpenAI-Project` never cross.
//! The request's `content-type` is always `application/json`: the facts
//! parse the body as JSON whatever the client labelled it, so the upstream
//! must read it the same way.
//!
//! `POST /v1/chat/completions` uses them (`proxy`).

use axum::http::{HeaderMap, HeaderName, HeaderValue, header};

use crate::provider::headers as shared;

const UPSTREAM_REQUEST_ID: HeaderName = HeaderName::from_static("x-request-id");

/// Client headers forwarded to the provider. Everything else is dropped.
/// `content-type` is not among them: the body is always sent as JSON
/// ([`JSON`]), which is how the gateway read it, whatever the client said.
const FORWARDED_REQUEST_HEADERS: [HeaderName; 1] = [header::ACCEPT];

/// The one `content-type` sent upstream.
const JSON: HeaderValue = HeaderValue::from_static("application/json");

/// Provider headers returned to the client, plus any rate-limit header
/// (`x-ratelimit-*`), which SDKs use for backoff. `content-encoding` is
/// returned because the body is passed through as-is (reqwest decompresses
/// nothing), so dropping it would hand the client bytes it can't read.
const RETURNED_RESPONSE_HEADERS: [HeaderName; 5] = [
    header::CONTENT_TYPE,
    header::CONTENT_ENCODING,
    header::RETRY_AFTER,
    UPSTREAM_REQUEST_ID,
    HeaderName::from_static("x-should-retry"),
];
const RATE_LIMIT_HEADER_PREFIX: &str = "x-ratelimit-";
/// At most this many `x-ratelimit-*` headers come back (OpenAI sends six);
/// any more are dropped.
const MAX_RATE_LIMIT_HEADERS: usize = 16;
/// Longest `x-ratelimit-*` value returned; a longer one is dropped.
const MAX_RATE_LIMIT_VALUE_BYTES: usize = 256;

/// The provider's `x-request-id`, to store with the record: a short
/// `[A-Za-z0-9_-]` value, else `invalid`.
#[must_use]
pub fn upstream_request_id(headers: &HeaderMap) -> Option<String> {
    shared::upstream_request_id(headers, &UPSTREAM_REQUEST_ID)
}

/// The allowlisted client headers, `content-type: application/json`, and
/// the operator's key, if the provider takes one.
#[must_use]
pub fn upstream_request_headers(
    client_headers: &HeaderMap,
    auth: Option<(&HeaderName, &HeaderValue)>,
) -> HeaderMap {
    let mut headers = HeaderMap::from_iter([(header::CONTENT_TYPE, JSON)]);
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

/// The allowlisted provider headers, to return to the client, with the
/// rate-limit headers capped in number and length (dropped silently: an
/// upstream can't bloat the response through them).
#[must_use]
pub fn client_response_headers(upstream_headers: &HeaderMap) -> HeaderMap {
    let allowed = shared::allowlisted(
        upstream_headers,
        &RETURNED_RESPONSE_HEADERS,
        RATE_LIMIT_HEADER_PREFIX,
    );
    let mut rate_limits = 0;
    allowed
        .iter()
        .filter(|(name, value)| {
            if !name.as_str().starts_with(RATE_LIMIT_HEADER_PREFIX) {
                return true;
            }
            if value.len() > MAX_RATE_LIMIT_VALUE_BYTES {
                return false;
            }
            rate_limits += 1;
            rate_limits <= MAX_RATE_LIMIT_HEADERS
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect()
    }

    #[test]
    fn x_request_ids_are_kept_only_when_well_formed() {
        // Arrange
        let id = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(UPSTREAM_REQUEST_ID, HeaderValue::from_str(value).unwrap());
            upstream_request_id(&headers)
        };

        // Act + Assert
        assert_eq!(id("req_6a1b2c3d-4e").as_deref(), Some("req_6a1b2c3d-4e"));
        for bad in ["req 1", "req_1\"x", "", "req/1"] {
            assert_eq!(id(bad).as_deref(), Some("invalid"), "{bad}");
        }
        assert_eq!(id(&"a".repeat(128)).map(|id| id.len()), Some(128));
        assert_eq!(id(&"a".repeat(129)).as_deref(), Some("invalid"));
        assert_eq!(upstream_request_id(&HeaderMap::new()), None);
        // Anthropic's header name is not OpenAI's.
        assert_eq!(upstream_request_id(&with(&[("request-id", "req_1")])), None);
    }

    #[test]
    fn only_allowlisted_request_headers_and_the_operator_key_are_forwarded() {
        // Arrange
        let client = with(&[
            ("content-type", "application/json"),
            ("accept", "text/event-stream"),
            ("authorization", "Bearer sk-garmr-client"),
            ("openai-organization", "org-client"),
            ("openai-project", "proj_client"),
            ("host", "gateway.internal"),
            ("cookie", "a=b"),
            ("forwarded", "for=1.2.3.4"),
        ]);
        let operator = HeaderValue::from_static("Bearer sk-operator");

        // Act
        let forwarded =
            upstream_request_headers(&client, Some((&header::AUTHORIZATION, &operator)));
        let keyless = upstream_request_headers(&client, None);

        // Assert
        assert_eq!(forwarded.len(), 3);
        assert_eq!(forwarded[header::CONTENT_TYPE], "application/json");
        assert_eq!(forwarded[header::AUTHORIZATION], "Bearer sk-operator");
        assert_eq!(forwarded[header::ACCEPT], "text/event-stream");
        assert_eq!(keyless.len(), 2);
        assert!(keyless.get(header::AUTHORIZATION).is_none());
    }

    #[test]
    fn the_upstream_always_gets_json_whatever_content_type_the_client_sent() {
        // Arrange: the facts parse the body as JSON whatever it is called.
        let cases = [
            with(&[("content-type", "text/plain")]),
            with(&[
                ("content-type", "application/x-www-form-urlencoded"),
                ("content-type", "multipart/form-data; boundary=x"),
            ]),
            HeaderMap::new(),
        ];

        for client in cases {
            // Act
            let sent = upstream_request_headers(&client, None);

            // Assert
            let types: Vec<_> = sent.get_all(header::CONTENT_TYPE).iter().collect();
            assert_eq!(types, ["application/json"], "{client:?}");
        }
    }

    #[test]
    fn only_allowlisted_and_rate_limit_response_headers_come_back() {
        // Arrange
        let upstream = with(&[
            ("content-type", "text/event-stream"),
            ("x-request-id", "req_1"),
            ("retry-after", "2"),
            ("x-should-retry", "true"),
            ("x-ratelimit-remaining-tokens", "100"),
            ("x-ratelimit-reset-requests", "1s"),
            ("openai-organization", "org-operator"),
            ("openai-project", "proj_operator"),
            ("openai-processing-ms", "12"),
            ("set-cookie", "__cf_bm=x"),
            ("x-garmr-budget-remaining-usd", "999"),
            ("connection", "close"),
            ("anthropic-ratelimit-tokens-remaining", "5"),
        ]);

        // Act
        let returned = client_response_headers(&upstream);

        // Assert
        let mut names: Vec<_> = returned.keys().map(HeaderName::as_str).collect();
        names.sort_unstable();
        assert_eq!(
            names,
            [
                "content-type",
                "retry-after",
                "x-ratelimit-remaining-tokens",
                "x-ratelimit-reset-requests",
                "x-request-id",
                "x-should-retry",
            ]
        );
    }

    #[test]
    fn rate_limit_headers_are_capped_in_number_and_length() {
        // Arrange: 20 rate-limit headers, one of them too long.
        let mut upstream = HeaderMap::new();
        for i in 0..20 {
            upstream.insert(
                HeaderName::try_from(format!("x-ratelimit-h{i:02}")).unwrap(),
                HeaderValue::from_static("1"),
            );
        }
        upstream.insert(
            "x-ratelimit-long",
            HeaderValue::from_str(&"9".repeat(MAX_RATE_LIMIT_VALUE_BYTES + 1)).unwrap(),
        );
        upstream.insert(
            "x-ratelimit-edge",
            HeaderValue::from_str(&"9".repeat(MAX_RATE_LIMIT_VALUE_BYTES)).unwrap(),
        );
        upstream.insert("x-request-id", HeaderValue::from_static("req_1"));

        // Act
        let returned = client_response_headers(&upstream);

        // Assert
        let rate_limits = returned
            .keys()
            .filter(|name| name.as_str().starts_with(RATE_LIMIT_HEADER_PREFIX))
            .count();
        assert_eq!(rate_limits, MAX_RATE_LIMIT_HEADERS);
        assert!(returned.get("x-ratelimit-long").is_none());
        assert_eq!(returned["x-request-id"], "req_1");
    }

    #[test]
    fn every_value_of_a_repeated_header_comes_back() {
        // Arrange
        let mut upstream = HeaderMap::new();
        upstream.append("x-ratelimit-reset", HeaderValue::from_static("1s"));
        upstream.append("x-ratelimit-reset", HeaderValue::from_static("2s"));
        upstream.append(header::RETRY_AFTER, HeaderValue::from_static("3"));
        upstream.append(header::RETRY_AFTER, HeaderValue::from_static("4"));

        // Act
        let returned = client_response_headers(&upstream);

        // Assert
        assert_eq!(returned.get_all("x-ratelimit-reset").iter().count(), 2);
        assert_eq!(returned.get_all(header::RETRY_AFTER).iter().count(), 2);
    }
}
