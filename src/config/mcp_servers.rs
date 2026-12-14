//! `[[mcp_servers]]`: declared remote MCP servers (milestone 17).
//!
//! Errors name the entry (`mcp_servers[0] (search)`) only once its slug is
//! valid, and never echo a URL or a value that failed to parse.
//! `credential_env` is named (when its variable is missing) only after it
//! passes the variable-name check, so a token-shaped value is refused before
//! any error names it.

use std::{
    collections::{HashMap, HashSet},
    fmt,
    time::Duration,
};

use serde::{Deserialize, de::IgnoredAny};
use url::Url;

use super::{
    ConfigError, Secret, base_url,
    providers::{RESERVED_SLUGS, check_env_var_name},
    secret, timeouts, without_userinfo,
};
use crate::provider::{self, has_query_or_fragment, is_cleartext_remote};

/// One declared remote MCP server, validated.
/// `Debug` hides any `user:password` in the URL and redacts the credential.
#[derive(Clone)]
pub struct McpServerConfig {
    pub slug: String,
    /// Never log or display: may be internal or carry host details.
    pub base_url: Url,
    /// Garmr's own upstream credential for this server, or `None`.
    pub credential: Option<Secret>,
    /// Whether the operator trusts this server's tool annotations.
    pub trusted: bool,
    /// Allowed `Origin` header values for browser clients, canonicalised
    /// (`scheme://host[:port]`). Empty by default, so any request carrying an
    /// `Origin` header is refused with HTTP 403.
    pub allowed_origins: Vec<String>,
    pub connect_timeout: Duration,
    /// Longest silence from upstream.
    pub read_timeout: Duration,
}

impl McpServerConfig {
    /// Whether this server uses plain `http://` beyond loopback.
    #[must_use]
    pub fn is_cleartext_remote(&self) -> bool {
        is_cleartext_remote(&self.base_url)
    }
}

impl fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("slug", &self.slug)
            .field("base_url", &without_userinfo(&self.base_url).as_str())
            .field("credential", &self.credential)
            .field("trusted", &self.trusted)
            .field("allowed_origins", &self.allowed_origins)
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .finish()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FileMcpServer {
    slug: String,
    base_url: String,
    credential_env: Option<String>,
    #[serde(default)]
    trusted: bool,
    /// Allowed `Origin` header values for browser clients (empty by default,
    /// so any `Origin` is refused with HTTP 403).
    #[serde(default)]
    allowed_origins: Vec<String>,
    /// Plain `http://` beyond loopback, such as a server on a private network.
    #[serde(default)]
    allow_cleartext: bool,
    connect_timeout_secs: Option<u64>,
    read_timeout_secs: Option<u64>,
    /// Refused in [`validate`] with a pointer to ADR 0009; `IgnoredAny` avoids
    /// echoing raw values in TOML type errors.
    #[serde(default)]
    prices: Option<IgnoredAny>,
    /// Refused in [`validate`] with a pointer to ADR 0009; `IgnoredAny` avoids
    /// echoing raw values in TOML type errors.
    #[serde(default)]
    price_per_call: Option<IgnoredAny>,
}

/// Validates every `[[mcp_servers]]` entry in file order.
///
/// `provider_slugs` holds every configured provider slug (including
/// `anthropic` when configured); `key_owners` already holds every provider's
/// `api_key_env` so a server cannot reuse a provider's key variable.
pub(super) fn validate(
    entries: Vec<FileMcpServer>,
    provider_slugs: &HashSet<&str>,
    key_owners: &mut HashMap<String, String>,
    env: &impl Fn(&str) -> Option<String>,
) -> Result<Vec<McpServerConfig>, ConfigError> {
    let mut slugs = HashSet::new();
    let mut servers = Vec::with_capacity(entries.len());
    for (index, raw) in entries.into_iter().enumerate() {
        let entry = entry_name(index, &raw.slug)?;
        if RESERVED_SLUGS.contains(&raw.slug.as_str()) {
            return Err(invalid(
                &entry,
                "the slug is reserved: the metrics use `other` and `none` as labels",
            ));
        }
        if provider_slugs.contains(raw.slug.as_str()) {
            return Err(invalid(&entry, "the slug is already used by a provider"));
        }
        if !slugs.insert(raw.slug.clone()) {
            return Err(invalid(&entry, "the slug is already used"));
        }
        if let Some(name) = &raw.credential_env {
            check_env_var_name(&entry, "credential_env", name, None)?;
            if let Some(owner) = key_owners.insert(name.clone(), entry.clone()) {
                return Err(invalid(
                    &entry,
                    format!(
                        "credential_env is already used by {owner}; give each server its own \
                         credential"
                    ),
                ));
            }
        }
        let base_url = validate_base_url(&entry, &raw)?;
        let allowed_origins = validate_allowed_origins(&entry, &raw.allowed_origins)?;
        let (connect_timeout, read_timeout) =
            timeouts(raw.connect_timeout_secs, raw.read_timeout_secs)
                .map_err(|problem| invalid(&entry, problem))?;
        if raw.price_per_call.is_some() || raw.prices.is_some() {
            return Err(invalid(
                &entry,
                "tool calls are not priced: per the board's decision in \
                 docs/adr/0009-mcp-gateway.md, MCP tool calls carry no price or cost; \
                 remove price_per_call / prices",
            ));
        }
        let credential = raw
            .credential_env
            .as_deref()
            .map(|name| secret(env, name))
            .transpose()?;
        servers.push(McpServerConfig {
            slug: raw.slug,
            base_url,
            credential,
            trusted: raw.trusted,
            allowed_origins,
            connect_timeout,
            read_timeout,
        });
    }
    Ok(servers)
}

/// `mcp_servers[<index>] (<slug>)`, once the slug is known to be safe to show.
fn entry_name(index: usize, slug: &str) -> Result<String, ConfigError> {
    if provider::is_valid(slug) {
        Ok(format!("mcp_servers[{index}] ({slug})"))
    } else {
        Err(invalid(
            &format!("mcp_servers[{index}]"),
            "slug must be a lowercase letter, then lowercase letters, digits, _ or -, up to 32 \
             characters",
        ))
    }
}

fn validate_base_url(entry: &str, raw: &FileMcpServer) -> Result<Url, ConfigError> {
    let url = base_url(&raw.base_url).map_err(|problem| invalid(entry, problem))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(
            entry,
            "base_url cannot carry a user name or password; put the credential in credential_env",
        ));
    }
    if has_query_or_fragment(&url) {
        return Err(invalid(entry, "base_url cannot carry a query or fragment"));
    }
    if is_cleartext_remote(&url) && !raw.allow_cleartext {
        return Err(invalid(
            entry,
            "base_url uses plain http beyond loopback; use https, or set allow_cleartext = \
             true on a private network",
        ));
    }
    Ok(url)
}

fn validate_allowed_origins(
    entry: &str,
    raw_origins: &[String],
) -> Result<Vec<String>, ConfigError> {
    let mut seen = HashSet::with_capacity(raw_origins.len());
    let mut origins = Vec::with_capacity(raw_origins.len());
    for raw in raw_origins {
        let Ok(url) = Url::parse(raw) else {
            return Err(invalid_origin(entry));
        };
        let valid_shape = matches!(url.scheme(), "http" | "https")
            && url.has_host()
            && url.username().is_empty()
            && url.password().is_none()
            && !has_query_or_fragment(&url)
            && url.path() == "/"
            && !raw.ends_with('/');
        if !valid_shape {
            return Err(invalid_origin(entry));
        }
        let canonical = url.origin().ascii_serialization();
        if !seen.insert(canonical.clone()) {
            return Err(invalid(
                entry,
                "allowed_origins has an origin listed more than once",
            ));
        }
        origins.push(canonical);
    }
    Ok(origins)
}

fn invalid_origin(entry: &str) -> ConfigError {
    invalid(
        entry,
        "allowed_origins entries must be http or https origins (scheme://host[:port]) with no \
         path, query, fragment or credentials",
    )
}

fn invalid(entry: &str, problem: impl fmt::Display) -> ConfigError {
    ConfigError::Invalid(format!("{entry}: {problem}"))
}

#[cfg(test)]
#[path = "mcp_servers_tests.rs"]
mod tests;
