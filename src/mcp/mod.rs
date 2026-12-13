//! Declared remote MCP servers (milestone 17, behind `--features mcp`).
//!
//! Each server is configured by `[[mcp_servers]]` and stays separate from the
//! LLM provider registry ([`crate::provider::Providers`]): MCP is a third
//! endpoint, never a provider `WireFormat` (ADR 0009 section 5).

use std::{collections::HashMap, fmt, time::Duration};

use url::Url;

use crate::{
    config::{McpServerConfig, Secret},
    metrics::{OTHER, UNROUTED},
    provider::{self, has_query_or_fragment, is_cleartext_remote},
};

/// Slugs reserved for metric overflow / unrouted labels.
const RESERVED_SLUGS: [&str; 2] = [OTHER, UNROUTED];

/// Why a declared MCP server registry could not be built. Never echoes a URL
/// or credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum McpServersError {
    #[error("invalid MCP server: {problem}")]
    Invalid { problem: &'static str },
    #[error("MCP server `{slug}`: {problem}")]
    InvalidServer { slug: String, problem: &'static str },
    #[error("MCP server `{slug}` is declared more than once")]
    Duplicate { slug: String },
}

/// One declared remote MCP server. `Debug` hides any URL userinfo and redacts
/// the credential.
#[derive(Clone)]
pub struct McpServer {
    slug: String,
    base_url: Url,
    credential: Option<Secret>,
    trusted: bool,
    connect_timeout: Duration,
    read_timeout: Duration,
}

impl McpServer {
    fn from_config(config: &McpServerConfig) -> Result<Self, McpServersError> {
        if !provider::is_valid(&config.slug) {
            return Err(McpServersError::Invalid {
                problem: "slug is not a valid server name",
            });
        }
        if RESERVED_SLUGS.contains(&config.slug.as_str()) {
            return Err(McpServersError::InvalidServer {
                slug: config.slug.clone(),
                problem: "slug is reserved for metrics labels",
            });
        }
        if !matches!(config.base_url.scheme(), "http" | "https") {
            return Err(McpServersError::InvalidServer {
                slug: config.slug.clone(),
                problem: "base_url must use http or https",
            });
        }
        if !config.base_url.username().is_empty() || config.base_url.password().is_some() {
            return Err(McpServersError::InvalidServer {
                slug: config.slug.clone(),
                problem: "base_url cannot carry a user name or password",
            });
        }
        if has_query_or_fragment(&config.base_url) {
            return Err(McpServersError::InvalidServer {
                slug: config.slug.clone(),
                problem: "base_url cannot carry a query or fragment",
            });
        }
        Ok(Self {
            slug: config.slug.clone(),
            base_url: config.base_url.clone(),
            credential: config.credential.clone(),
            trusted: config.trusted,
            connect_timeout: config.connect_timeout,
            read_timeout: config.read_timeout,
        })
    }

    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    #[must_use]
    pub fn credential(&self) -> Option<&Secret> {
        self.credential.as_ref()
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
    /// A server has an invalid or reserved slug, an unsafe base URL, or a
    /// duplicate slug.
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
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(600),
        }
    }

    #[test]
    fn registry_builds_and_looks_up_servers_in_config_order() {
        // Arrange
        let configs = vec![
            server_config("search", "https://search.internal/mcp", false),
            server_config("files", "http://127.0.0.1:9001/mcp", true),
        ];

        // Act
        let registry = McpServers::from_config(&configs).unwrap();

        // Assert
        assert_eq!(registry.len(), 2);
        assert!(!registry.is_empty());
        let slugs: Vec<&str> = registry.iter().map(McpServer::slug).collect();
        assert_eq!(slugs, vec!["search", "files"]);
        let files = registry.get("files").unwrap();
        assert!(files.is_trusted());
        assert!(files.has_credential());
        assert!(!files.is_cleartext_remote());
        assert!(registry.get("missing").is_none());
    }

    #[test]
    fn registry_refuses_duplicate_invalid_and_reserved_slugs() {
        // Arrange
        let dup = vec![
            server_config("search", "https://a.internal/mcp", false),
            server_config("search", "https://b.internal/mcp", false),
        ];
        let invalid = vec![server_config("BadSlug", "https://a.internal/mcp", false)];
        let reserved = vec![server_config("other", "https://a.internal/mcp", false)];

        // Act + Assert
        assert!(matches!(
            McpServers::from_config(&dup),
            Err(McpServersError::Duplicate { slug }) if slug == "search"
        ));
        assert!(matches!(
            McpServers::from_config(&invalid),
            Err(McpServersError::Invalid { .. })
        ));
        assert!(matches!(
            McpServers::from_config(&reserved),
            Err(McpServersError::InvalidServer { slug, .. }) if slug == "other"
        ));
    }

    #[test]
    fn registry_refuses_url_userinfo_and_query_strings() {
        // Arrange
        let with_userinfo = vec![server_config(
            "search",
            "https://alice:s3cr3t-pw@search.internal/mcp",
            false,
        )];
        let with_query = vec![server_config(
            "search",
            "https://search.internal/mcp?token=s3cr3t-tok",
            false,
        )];

        // Act + Assert
        let err_userinfo = McpServers::from_config(&with_userinfo)
            .unwrap_err()
            .to_string();
        let err_query = McpServers::from_config(&with_query)
            .unwrap_err()
            .to_string();
        assert!(!err_userinfo.contains("s3cr3t-pw"), "{err_userinfo}");
        assert!(!err_query.contains("s3cr3t-tok"), "{err_query}");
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
