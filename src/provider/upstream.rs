//! The HTTP side of a provider: one client (connection pool), one fixed
//! endpoint and the operator's key as a header.
//!
//! Security rules (from the review of milestone 1, Tasks 3–4):
//! - The endpoint is fixed at startup; nothing from the client changes it.
//! - Redirects are never followed: the operator's key would follow them.
//! - `HTTP(S)_PROXY` is ignored: a proxy would see the operator's key.
//! - The key header is marked sensitive, so it never shows in `Debug`.

use axum::http::{HeaderName, HeaderValue, header};
use url::{Host, Url};

use super::{UpstreamAuth, WireFormat};
use crate::config::UpstreamConfig;

const USER_AGENT: &str = concat!("garmr/", env!("CARGO_PKG_VERSION"));
const X_API_KEY: HeaderName = HeaderName::from_static("x-api-key");

#[derive(Debug, thiserror::Error)]
pub enum UpstreamInitError {
    #[error("the API key contains characters that are not allowed in an HTTP header")]
    InvalidApiKey,
    #[error("base_url cannot carry a query or fragment")]
    InvalidBaseUrl,
    #[error("cannot build the upstream HTTP client")]
    Client(#[source] reqwest::Error),
}

/// A provider's API as seen by the gateway.
#[derive(Clone)]
pub struct Upstream {
    format: WireFormat,
    client: reqwest::Client,
    endpoint: Url,
    /// The operator's key, marked sensitive; `None` for a keyless server.
    auth: Option<(HeaderName, HeaderValue)>,
}

impl Upstream {
    /// # Errors
    /// The base URL has a query or fragment, the API key is not a valid
    /// header value, or the TLS stack fails to initialise.
    pub fn new(config: &UpstreamConfig) -> Result<Self, UpstreamInitError> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .user_agent(USER_AGENT)
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .build()
            .map_err(UpstreamInitError::Client)?;
        Ok(Self {
            format: config.format,
            client,
            endpoint: endpoint_url(&config.base_url, config.format.endpoint_path())?,
            auth: auth_header(&config.auth)?,
        })
    }

    #[must_use]
    pub fn format(&self) -> WireFormat {
        self.format
    }

    #[must_use]
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Where every request to this provider goes.
    #[must_use]
    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    /// The header carrying the operator's key, if the provider takes one.
    #[must_use]
    pub fn auth_header(&self) -> Option<(&HeaderName, &HeaderValue)> {
        self.auth.as_ref().map(|(name, value)| (name, value))
    }
}

fn auth_header(
    auth: &UpstreamAuth,
) -> Result<Option<(HeaderName, HeaderValue)>, UpstreamInitError> {
    let (name, text) = match auth {
        UpstreamAuth::XApiKey(key) => (X_API_KEY, key.expose().to_owned()),
        UpstreamAuth::Bearer(key) => (header::AUTHORIZATION, format!("Bearer {}", key.expose())),
        UpstreamAuth::None => return Ok(None),
    };
    let mut value = HeaderValue::from_str(&text).map_err(|_| UpstreamInitError::InvalidApiKey)?;
    value.set_sensitive(true);
    Ok(Some((name, value)))
}

/// `base_url` + `path`, keeping any path prefix on `base_url`
/// (e.g. `https://proxy.internal/anthropic`, or OpenAI's `/v1`).
fn endpoint_url(base_url: &Url, path: &str) -> Result<Url, UpstreamInitError> {
    // A query or fragment would be silently dropped by `join`; refuse instead.
    if has_query_or_fragment(base_url) {
        return Err(UpstreamInitError::InvalidBaseUrl);
    }
    let mut base = base_url.clone();
    if !base.path().ends_with('/') {
        let with_slash = format!("{}/", base.path());
        base.set_path(&with_slash);
    }
    base.join(path)
        .map_err(|_| UpstreamInitError::InvalidBaseUrl)
}

/// A base URL Garmr can't append an endpoint to.
pub(crate) fn has_query_or_fragment(url: &Url) -> bool {
    url.query().is_some() || url.fragment().is_some()
}

/// True when `url` sends traffic, and the operator's key, unencrypted to
/// another machine.
#[must_use]
pub fn is_cleartext_remote(url: &Url) -> bool {
    url.scheme() == "http" && !is_loopback(url)
}

/// True when `url`'s host is `localhost` or a loopback IP: traffic to it
/// never leaves the machine.
#[must_use]
pub fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::{config::Secret, proxy::test_support::upstream_config};

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn openai_config(base_url: &str, auth: UpstreamAuth) -> UpstreamConfig {
        UpstreamConfig {
            format: WireFormat::OpenAiChat,
            base_url: url(base_url),
            auth,
            connect_timeout: Duration::from_secs(1),
            read_timeout: Duration::from_secs(1),
            tokens_per_minute: None,
        }
    }

    #[test]
    fn messages_url_appends_fixed_path_to_host() {
        assert_eq!(
            endpoint_url(&url("https://api.anthropic.com"), "v1/messages")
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
                endpoint_url(&url(base), "v1/messages").unwrap().as_str(),
                "https://proxy.internal/anthropic/v1/messages"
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
                endpoint_url(&url(base), "v1/messages"),
                Err(UpstreamInitError::InvalidBaseUrl)
            ));
        }
    }

    #[test]
    fn each_format_has_its_endpoint_under_the_base_url() {
        // Arrange
        let anthropic = upstream_config("https://api.anthropic.com");
        let openai = openai_config("https://api.openai.com/v1", UpstreamAuth::None);

        // Act
        let anthropic = Upstream::new(&anthropic).unwrap();
        let openai = Upstream::new(&openai).unwrap();

        // Assert
        assert_eq!(anthropic.format(), WireFormat::AnthropicMessages);
        assert_eq!(
            anthropic.endpoint().as_str(),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(openai.format(), WireFormat::OpenAiChat);
        assert_eq!(
            openai.endpoint().as_str(),
            "https://api.openai.com/v1/chat/completions"
        );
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
    fn only_true_loopback_hosts_count_as_local() {
        // Arrange: the URL parser lowercases the scheme and host.
        let local = [
            "HTTP://LOCALHOST:8080",
            "http://LocalHost",
            "http://127.0.0.2",
        ];
        let remote = [
            "http://[::ffff:127.0.0.1]:9",
            "http://0.0.0.0:9",
            "http://[::]:9",
            "http://localhost.:9",
            "http://localhost.evil.com",
            "http://localhost@evil.com",
            "http://127.0.0.1@evil.com",
            "http://user:pw@evil.com",
        ];

        // Act + Assert
        for ok in local {
            assert!(!is_cleartext_remote(&url(ok)), "{ok}");
        }
        for far in remote {
            assert!(is_cleartext_remote(&url(far)), "{far}");
        }
    }

    #[test]
    fn api_key_with_newline_is_rejected_at_startup() {
        for auth in [
            UpstreamAuth::XApiKey(Secret::new("sk-ant\nx")),
            UpstreamAuth::Bearer(Secret::new("sk-openai\nx")),
        ] {
            // Arrange
            let config = openai_config("https://api.openai.com/v1", auth);

            // Act + Assert
            assert!(matches!(
                Upstream::new(&config),
                Err(UpstreamInitError::InvalidApiKey)
            ));
        }
    }

    #[test]
    fn the_key_goes_in_the_formats_header_marked_sensitive() {
        // Arrange
        let anthropic = upstream_config("https://api.anthropic.com");
        let openai = openai_config(
            "https://api.openai.com/v1",
            UpstreamAuth::Bearer(Secret::new("sk-openai")),
        );

        // Act
        let anthropic = Upstream::new(&anthropic).unwrap();
        let openai = Upstream::new(&openai).unwrap();

        // Assert
        let (name, value) = anthropic.auth_header().unwrap();
        assert_eq!(name, "x-api-key");
        assert_eq!(value, "sk-ant-test");
        assert!(value.is_sensitive());
        let (name, value) = openai.auth_header().unwrap();
        assert_eq!(name, header::AUTHORIZATION);
        assert_eq!(value, "Bearer sk-openai");
        assert!(value.is_sensitive());
    }

    #[test]
    fn a_keyless_provider_sends_no_auth_header() {
        // Arrange
        let config = openai_config("http://127.0.0.1:11434/v1", UpstreamAuth::None);

        // Act
        let upstream = Upstream::new(&config).unwrap();

        // Assert
        assert!(upstream.auth_header().is_none());
    }
}
