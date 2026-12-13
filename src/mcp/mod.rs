//! Declared remote MCP servers (milestone 17, behind `--features mcp`).
//!
//! Each server is configured by `[[mcp_servers]]` and stays separate from the
//! LLM provider registry ([`crate::provider::Providers`]): MCP is a third
//! endpoint, never a provider `WireFormat` (ADR 0009 section 5).

pub mod endpoint;
pub mod grants;
pub mod response;
pub mod uri;
pub mod wire;

use std::{collections::HashMap, fmt, time::Duration};

use axum::http::{HeaderValue, header};
use url::Url;

use crate::{
    config::{McpServerConfig, Secret},
    provider::is_cleartext_remote,
};

const USER_AGENT: &str = concat!("garmr/", env!("CARGO_PKG_VERSION"));

/// Why a declared MCP server registry could not be built. Never echoes a URL
/// or credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpServersError {
    #[error("MCP server `{slug}` is declared more than once")]
    Duplicate { slug: String },
    #[error("MCP server `{slug}` credential contains characters not allowed in an HTTP header")]
    InvalidCredential { slug: String },
    #[error("MCP server `{slug}` HTTP client could not be initialised")]
    ClientInit { slug: String },
}

/// One declared remote MCP server. `Debug` hides any URL userinfo and redacts
/// the credential.
#[derive(Clone)]
pub struct McpServer {
    slug: String,
    base_url: Url,
    credential: Option<Secret>,
    auth_header: Option<HeaderValue>,
    client: reqwest::Client,
    trusted: bool,
    allowed_origins: Vec<String>,
    connect_timeout: Duration,
    read_timeout: Duration,
}

impl McpServer {
    fn from_config(config: &McpServerConfig) -> Result<Self, McpServersError> {
        let auth_header = match &config.credential {
            Some(secret) => {
                let mut value = HeaderValue::from_str(&format!("Bearer {}", secret.expose()))
                    .map_err(|_| McpServersError::InvalidCredential {
                        slug: config.slug.clone(),
                    })?;
                value.set_sensitive(true);
                Some(value)
            }
            None => None,
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .user_agent(USER_AGENT)
            .connect_timeout(config.connect_timeout)
            .read_timeout(config.read_timeout)
            .build()
            .map_err(|_| McpServersError::ClientInit {
                slug: config.slug.clone(),
            })?;
        Ok(Self {
            slug: config.slug.clone(),
            base_url: config.base_url.clone(),
            credential: config.credential.clone(),
            auth_header,
            client,
            trusted: config.trusted,
            allowed_origins: config.allowed_origins.clone(),
            connect_timeout: config.connect_timeout,
            read_timeout: config.read_timeout,
        })
    }

    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// The path on Garmr's listener where this MCP server is mounted
    /// (`/mcp/{slug}`, matching `GET /admin/v1/mcp/servers`).
    #[must_use]
    pub fn path(&self) -> String {
        format!("/mcp/{}", self.slug)
    }

    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    #[must_use]
    pub fn credential(&self) -> Option<&Secret> {
        self.credential.as_ref()
    }

    /// The upstream `Authorization` header (marked sensitive), if a credential
    /// is configured for this server.
    #[must_use]
    pub fn auth_header(&self) -> Option<(&'static header::HeaderName, &HeaderValue)> {
        self.auth_header
            .as_ref()
            .map(|value| (&header::AUTHORIZATION, value))
    }

    /// Reusable HTTP client for this server (no redirects, no proxy).
    #[must_use]
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    #[must_use]
    pub fn has_credential(&self) -> bool {
        self.credential.is_some()
    }

    #[must_use]
    pub const fn is_trusted(&self) -> bool {
        self.trusted
    }

    #[must_use]
    pub fn allowed_origins(&self) -> &[String] {
        &self.allowed_origins
    }

    #[must_use]
    pub fn is_cleartext_remote(&self) -> bool {
        is_cleartext_remote(&self.base_url)
    }

    #[must_use]
    pub const fn connect_timeout(&self) -> Duration {
        self.connect_timeout
    }

    #[must_use]
    pub const fn read_timeout(&self) -> Duration {
        self.read_timeout
    }
}

impl fmt::Debug for McpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut shown = self.base_url.clone();
        if !shown.username().is_empty() || shown.password().is_some() {
            let _ = shown.set_username("***");
            let _ = shown.set_password(None);
        }
        f.debug_struct("McpServer")
            .field("slug", &self.slug)
            .field("base_url", &shown.as_str())
            .field("credential", &self.credential)
            .field("trusted", &self.trusted)
            .field("allowed_origins", &self.allowed_origins)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .finish()
    }
}

/// Every declared MCP server, in configuration order and indexed by slug.
#[derive(Debug, Clone, Default)]
pub struct McpServers {
    servers: Vec<McpServer>,
    by_slug: HashMap<String, usize>,
}

impl McpServers {
    /// Builds the registry from validated [`McpServerConfig`] entries.
    ///
    /// # Errors
    /// A server slug is declared more than once.
    pub fn from_config(configs: &[McpServerConfig]) -> Result<Self, McpServersError> {
        let mut servers = Vec::with_capacity(configs.len());
        let mut by_slug = HashMap::with_capacity(configs.len());
        for config in configs {
            let server = McpServer::from_config(config)?;
            let index = servers.len();
            if by_slug.insert(server.slug.clone(), index).is_some() {
                return Err(McpServersError::Duplicate { slug: server.slug });
            }
            servers.push(server);
        }
        Ok(Self { servers, by_slug })
    }

    /// Every declared server, in configuration order.
    pub fn iter(&self) -> impl Iterator<Item = &McpServer> {
        self.servers.iter()
    }

    /// Finds a declared server by its slug.
    #[must_use]
    pub fn get(&self, slug: &str) -> Option<&McpServer> {
        self.by_slug.get(slug).map(|&index| &self.servers[index])
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.servers.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server_config(slug: &str, base_url: &str, trusted: bool) -> McpServerConfig {
        McpServerConfig {
            slug: slug.to_owned(),
            base_url: Url::parse(base_url).unwrap(),
            credential: Some(Secret::new("mcp-registry-secret")),
            trusted,
            allowed_origins: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(600),
            price_per_call: None,
            prices: Default::default(),
        }
    }

    #[test]
    fn registry_builds_and_looks_up_servers_in_config_order() {
        // Arrange
        let mut files_cfg = server_config("files", "http://127.0.0.1:9001/mcp", true);
        files_cfg.allowed_origins = vec!["https://app.example".to_owned()];
        let configs = vec![
            server_config("search", "https://search.internal/mcp", false),
            files_cfg,
        ];

        // Act
        let registry = McpServers::from_config(&configs).unwrap();

        // Assert
        assert_eq!(registry.len(), 2);
        assert!(!registry.is_empty());
        let slugs: Vec<&str> = registry.iter().map(McpServer::slug).collect();
        assert_eq!(slugs, vec!["search", "files"]);
        let search = registry.get("search").unwrap();
        assert!(search.allowed_origins().is_empty());
        let files = registry.get("files").unwrap();
        assert!(files.is_trusted());
        assert!(files.has_credential());
        assert!(!files.is_cleartext_remote());
        assert_eq!(files.allowed_origins(), &["https://app.example"]);
        assert!(registry.get("missing").is_none());
    }

    #[test]
    fn registry_refuses_duplicate_slugs() {
        // Arrange
        let dup = vec![
            server_config("search", "https://a.internal/mcp", false),
            server_config("search", "https://b.internal/mcp", false),
        ];

        // Act + Assert
        assert!(matches!(
            McpServers::from_config(&dup),
            Err(McpServersError::Duplicate { slug }) if slug == "search"
        ));
    }

    #[test]
    fn mcp_server_debug_redacts_credential() {
        // Arrange
        let configs = vec![server_config(
            "search",
            "https://search.internal/mcp",
            false,
        )];
        let registry = McpServers::from_config(&configs).unwrap();

        // Act
        let debug = format!("{:?}", registry.get("search").unwrap());

        // Assert
        assert!(!debug.contains("mcp-registry-secret"), "{debug}");
        assert!(debug.contains("Secret(***)"), "{debug}");
    }
}
