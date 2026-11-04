//! Forwards `POST /v1/messages` to Anthropic with the operator's key.
//!
//! Security rules (from the review of Tasks 3–4):
//! - The upstream URL is fixed at startup; nothing from the client changes it.
//! - Only allowlisted request headers go upstream, so the gateway key, cookies
//!   and proxy headers never leave the gateway.
//! - Redirects are never followed: the operator's key would follow them.
//! - Upstream 401/403 means the *operator's* key is wrong, so clients get 502.
//! - Only allowlisted response headers come back, so operator details (such as
//!   the Anthropic organisation id) stay private.

use std::{borrow::Cow, sync::Arc};

use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{State, rejection::BytesRejection},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header},
    response::Response,
};
use futures_util::TryStreamExt;
use serde::Deserialize;
use url::{Host, Url};

use crate::{
    AppState,
    config::UpstreamConfig,
    error::GatewayError,
    identity::Identity,
    metering::{Meter, MeteredBody},
    record::UsageRecorder,
    request_id::RequestId,
};

/// Largest request body accepted. Matches the Messages API limit; images and
/// PDFs make requests far bigger than axum's 2 MB default.
pub const MAX_REQUEST_BODY_BYTES: usize = 32 * 1024 * 1024;

/// Longest model name kept in the usage record.
const MAX_MODEL_LEN: usize = 128;
/// Usage-record label for a `model` that is not a plausible model name.
const INVALID_MODEL_LABEL: &str = "invalid";
const USER_AGENT: &str = concat!("garmr/", env!("CARGO_PKG_VERSION"));
const MESSAGES_PATH: &str = "v1/messages";
const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");

/// Client headers forwarded to Anthropic. Everything else is dropped.
const FORWARDED_REQUEST_HEADERS: [HeaderName; 4] = [
    header::CONTENT_TYPE,
    header::ACCEPT,
    HeaderName::from_static("anthropic-version"),
    HeaderName::from_static("anthropic-beta"),
];

/// Anthropic headers returned to the client, plus any rate-limit header
/// (`anthropic-ratelimit-*`), which SDKs use for backoff.
/// `content-encoding` is returned because the body is passed through as-is
/// (reqwest has no decompression features enabled).
const RETURNED_RESPONSE_HEADERS: [HeaderName; 5] = [
    header::CONTENT_TYPE,
    header::CONTENT_ENCODING,
    header::RETRY_AFTER,
    HeaderName::from_static("request-id"),
    HeaderName::from_static("x-should-retry"),
];
const RATE_LIMIT_HEADER_PREFIX: &str = "anthropic-ratelimit-";

#[derive(Debug, thiserror::Error)]
pub enum UpstreamInitError {
    #[error("ANTHROPIC_API_KEY contains characters that are not allowed in an HTTP header")]
    InvalidApiKey,
    #[error("upstream.base_url cannot carry a query or fragment")]
    InvalidBaseUrl,
    #[error("cannot build the upstream HTTP client")]
    Client(#[source] reqwest::Error),
}

/// The Anthropic API as seen by the gateway: one HTTP client (connection pool),
/// one fixed URL and the operator's key.
pub struct Upstream {
    client: reqwest::Client,
    messages_url: Url,
    api_key: HeaderValue,
}

impl Upstream {
    /// # Errors
    /// The API key is not a valid header value, or the TLS stack fails to
    /// initialise.
    pub fn new(config: &UpstreamConfig) -> Result<Self, UpstreamInitError> {
        let mut api_key = HeaderValue::from_str(config.api_key.expose())
            .map_err(|_| UpstreamInitError::InvalidApiKey)?;
        api_key.set_sensitive(true);

        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            // Ignore HTTP(S)_PROXY: a proxy would see the operator's key.
            .no_proxy()
            .user_agent(USER_AGENT)
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .build()
            .map_err(UpstreamInitError::Client)?;

        Ok(Self {
            client,
            messages_url: messages_url(&config.base_url)?,
            api_key,
        })
    }
}

/// `base_url` + `/v1/messages`, keeping any path prefix on `base_url`
/// (e.g. `https://proxy.internal/anthropic`).
fn messages_url(base_url: &Url) -> Result<Url, UpstreamInitError> {
    // A query or fragment would be silently dropped by `join`; refuse instead.
    if base_url.query().is_some() || base_url.fragment().is_some() {
        return Err(UpstreamInitError::InvalidBaseUrl);
    }
    let mut base = base_url.clone();
    if !base.path().ends_with('/') {
        let with_slash = format!("{}/", base.path());
        base.set_path(&with_slash);
    }
    base.join(MESSAGES_PATH)
        .map_err(|_| UpstreamInitError::InvalidBaseUrl)
}

/// True when `url` sends traffic, and the operator's key, unencrypted to
/// another machine. `main` warns about this at startup.
pub fn is_cleartext_remote(url: &Url) -> bool {
    let is_loopback = match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    url.scheme() == "http" && !is_loopback
}

/// `POST /v1/messages`. Runs after [`crate::auth::require_identity`], so the
/// identity and request ID are in the request extensions.
///
/// Owns the request's [`UsageRecorder`]; every exit path hands it on, so
/// exactly one usage record is written.
pub async fn messages(
    State(state): State<AppState>,
    Extension(request_id): Extension<RequestId>,
    Extension(identity): Extension<Arc<Identity>>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let recorder = UsageRecorder::start(Arc::clone(&state.usage_sink), request_id, identity);
    let body = match body {
        Ok(body) => body,
        Err(rejection) => return recorder.fail(body_rejection(rejection), None, false),
    };
    let recorder = recorder.with_model(requested_model(&body)).sent_upstream();

    let upstream = &state.upstream;
    let sent = upstream
        .client
        .post(upstream.messages_url.clone())
        .headers(upstream_request_headers(&headers, &upstream.api_key))
        .body(body)
        .send()
        .await;
    let response = match sent {
        Ok(response) => response,
        Err(error) => {
            let (error, usage_uncertain) = upstream_send_error(error);
            return recorder.fail(error, None, usage_uncertain);
        }
    };

    let status = response.status();
    if let Err(error) = check_upstream_status(status) {
        // Anthropic answered with a status it does not bill for.
        return recorder.fail(error, Some(status), false);
    }

    let headers = client_response_headers(response.headers());
    let meter = Meter::for_response(status, response.headers());
    // Stream the body through as it arrives, metering each chunk on the way.
    let upstream_body = Box::pin(response.bytes_stream().map_err(reqwest::Error::without_url));
    let metered = MeteredBody::new(upstream_body, meter, status, recorder);
    let mut client_response = Response::new(Body::from_stream(metered));
    *client_response.status_mut() = status;
    *client_response.headers_mut() = headers;
    client_response
}

/// The `model` named in the request body, cut to [`MAX_MODEL_LEN`] bytes, or
/// [`INVALID_MODEL_LABEL`] if it holds anything but model-name characters.
/// Client-supplied: only a label. M2 prices from the model Anthropic reports.
fn requested_model(body: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct MessagesRequest<'a> {
        #[serde(borrow)]
        model: Option<Cow<'a, str>>,
    }
    let request: MessagesRequest = serde_json::from_slice(body).ok()?;
    let model = request.model?;
    let is_model_name = !model.is_empty() && model.bytes().all(is_model_name_byte);
    if !is_model_name {
        return Some(INVALID_MODEL_LABEL.to_string());
    }
    // ASCII only, so any byte index is a char boundary.
    Some(model[..model.len().min(MAX_MODEL_LEN)].to_string())
}

/// Characters seen in Anthropic, Bedrock and Vertex model IDs.
fn is_model_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"._:@/-".contains(&byte)
}

fn upstream_request_headers(client_headers: &HeaderMap, api_key: &HeaderValue) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for name in &FORWARDED_REQUEST_HEADERS {
        for value in client_headers.get_all(name) {
            headers.append(name, value.clone());
        }
    }
    headers.insert(X_API_KEY, api_key.clone());
    headers
}

fn client_response_headers(upstream_headers: &HeaderMap) -> HeaderMap {
    upstream_headers
        .iter()
        .filter(|(name, _)| {
            RETURNED_RESPONSE_HEADERS.contains(name)
                || name.as_str().starts_with(RATE_LIMIT_HEADER_PREFIX)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// Rejects upstream statuses that must not reach the client as-is.
///
/// 403 is mapped too, although Anthropic sometimes uses it for request-level
/// permission errors: telling those apart needs the body, which is streamed.
fn check_upstream_status(status: StatusCode) -> Result<(), GatewayError> {
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        tracing::error!(%status, "upstream rejected the operator's Anthropic key");
        return Err(GatewayError::UpstreamUnavailable);
    }
    if status.is_redirection() {
        tracing::error!(%status, "upstream sent a redirect; check upstream.base_url");
        return Err(GatewayError::UpstreamUnavailable);
    }
    Ok(())
}

/// Turns axum's plain-text body rejection into an Anthropic-shaped error.
fn body_rejection(rejection: BytesRejection) -> GatewayError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        GatewayError::PayloadTooLarge
    } else {
        tracing::info!(error = %rejection.body_text(), "cannot read request body");
        GatewayError::BadRequest("cannot read request body")
    }
}

/// Maps a failed upstream call to the client error, plus whether Anthropic
/// may have spent tokens: anything but a failed connection means the request
/// may have been delivered.
fn upstream_send_error(error: reqwest::Error) -> (GatewayError, bool) {
    // `without_url`: the base URL may carry credentials for an internal proxy.
    let error = error.without_url();
    let maybe_delivered = !error.is_connect();
    if error.is_timeout() {
        tracing::warn!(error = ?error, "upstream timed out");
        (GatewayError::UpstreamTimeout, maybe_delivered)
    } else {
        tracing::warn!(error = ?error, "upstream request failed");
        (GatewayError::UpstreamUnavailable, maybe_delivered)
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::Arc;

    use super::Upstream;
    use crate::config::{ANTHROPIC_API_KEY_ENV, Config};

    /// Config for an upstream at `base_url`, with a fake operator key.
    pub fn upstream_config(base_url: &str) -> crate::config::UpstreamConfig {
        let source = format!(
            "[server]\nlisten_addr = \"127.0.0.1:0\"\n[upstream]\nbase_url = \"{base_url}\""
        );
        Config::parse(&source, |name| {
            (name == ANTHROPIC_API_KEY_ENV).then(|| "sk-ant-test".to_string())
        })
        .unwrap()
        .upstream
    }

    /// An upstream for tests that never reach it.
    pub fn unused_upstream() -> Arc<Upstream> {
        Arc::new(Upstream::new(&upstream_config("http://127.0.0.1:9")).unwrap())
    }
}

#[cfg(test)]
mod tests {
    use super::{test_support::upstream_config, *};

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn messages_url_appends_fixed_path_to_host() {
        assert_eq!(
            messages_url(&url("https://api.anthropic.com"))
                .unwrap()
                .as_str(),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn messages_url_keeps_base_path_prefix() {
        for base in [
            "https://proxy.internal/anthropic",
            "https://proxy.internal/anthropic/",
        ] {
            assert_eq!(
                messages_url(&url(base)).unwrap().as_str(),
                "https://proxy.internal/anthropic/v1/messages"
            );
        }
    }

    #[test]
    fn requested_model_is_read_from_the_body() {
        let model = requested_model(br#"{"max_tokens":1,"model":"claude-sonnet-5-5"}"#);

        assert_eq!(model.as_deref(), Some("claude-sonnet-5-5"));
    }

    #[test]
    fn requested_model_is_none_for_odd_bodies() {
        for body in [&b"not json"[..], br#"{"model":7}"#, br#"{}"#] {
            assert_eq!(requested_model(body), None);
        }
    }

    #[test]
    fn long_model_name_is_cut_to_the_limit() {
        let body = serde_json::json!({ "model": "m".repeat(1000) }).to_string();

        assert_eq!(
            requested_model(body.as_bytes()).unwrap().len(),
            MAX_MODEL_LEN
        );
    }

    #[test]
    fn model_names_from_all_providers_are_kept() {
        for model in [
            "claude-sonnet-5-5",
            "anthropic.claude-v2:1",
            "claude@20250101",
            "org/model_1",
        ] {
            let body = serde_json::json!({ "model": model }).to_string();

            assert_eq!(requested_model(body.as_bytes()).as_deref(), Some(model));
        }
    }

    #[test]
    fn model_name_with_other_characters_is_labelled_invalid() {
        for model in ["é", "a b", "a\nb", "a\"b", ""] {
            let body = serde_json::json!({ "model": model }).to_string();

            assert_eq!(
                requested_model(body.as_bytes()).as_deref(),
                Some(INVALID_MODEL_LABEL)
            );
        }
    }

    #[test]
    fn base_url_with_query_or_fragment_is_rejected() {
        for base in [
            "https://proxy.internal/?team=x",
            "https://proxy.internal/#x",
        ] {
            assert!(matches!(
                messages_url(&url(base)),
                Err(UpstreamInitError::InvalidBaseUrl)
            ));
        }
    }

    #[test]
    fn cleartext_remote_is_detected() {
        assert!(is_cleartext_remote(&url("http://api.example.com")));
        assert!(is_cleartext_remote(&url("http://10.0.0.5:8080")));
    }

    #[test]
    fn https_and_loopback_are_not_cleartext_remote() {
        for ok in [
            "https://api.anthropic.com",
            "http://localhost:8080",
            "http://127.0.0.1:9",
            "http://[::1]:9",
        ] {
            assert!(!is_cleartext_remote(&url(ok)), "{ok}");
        }
    }

    #[test]
    fn api_key_with_newline_is_rejected_at_startup() {
        let mut config = upstream_config("https://api.anthropic.com");
        config.api_key = crate::config::Secret::for_tests("sk-ant\nx");

        assert!(matches!(
            Upstream::new(&config),
            Err(UpstreamInitError::InvalidApiKey)
        ));
    }

    #[test]
    fn api_key_header_is_marked_sensitive() {
        let upstream = Upstream::new(&upstream_config("https://api.anthropic.com")).unwrap();

        assert!(upstream.api_key.is_sensitive());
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

        let forwarded = upstream_request_headers(&client, &HeaderValue::from_static("sk-ant"));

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
