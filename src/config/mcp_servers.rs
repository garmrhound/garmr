//! `[[mcp_servers]]`: declared remote MCP servers (milestone 17).
//!
//! Errors name the entry (`mcp_servers[0] (search)`) only once its slug is
//! valid, and never echo a URL or a value that failed to parse.
//! `credential_env` is named (when its variable is missing) only after it
//! passes the variable-name check, so a token-shaped value is refused before
//! any error names it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    time::Duration,
};

use serde::Deserialize;
use url::Url;

use super::{
    ConfigError, Secret, base_url,
    providers::{RESERVED_SLUGS, check_env_var_name},
    secret, timeouts, without_userinfo,
};
use crate::{
    money::Micros,
    provider::{self, has_query_or_fragment, is_cleartext_remote},
};

/// The dearest configured per-call price accepted, matching model rates:
/// $1,000 per call, to catch typos.
const MAX_PRICE_PER_CALL: Micros = Micros::new(1_000 * 1_000_000);
/// Longest MCP tool name accepted in `[mcp_servers.prices]`, matching grant
/// target name validation.
const MAX_TOOL_NAME_CHARS: usize = 2048;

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
    /// Optional server-wide default price per `tools/call`, used when a tool
    /// has no explicit entry in [`Self::prices`]. Explicit `$0` is distinct
    /// from `None` (unpriced).
    pub price_per_call: Option<Micros>,
    /// Optional per-tool prices per `tools/call`, keyed by exact
    /// case-sensitive tool name.
    pub prices: BTreeMap<String, Micros>,
}

impl McpServerConfig {
    /// Whether this server uses plain `http://` beyond loopback.
    #[must_use]
    pub fn is_cleartext_remote(&self) -> bool {
        is_cleartext_remote(&self.base_url)
    }

    /// The configured price for one `tools/call` to `tool`: the explicit
    /// per-tool entry if present, otherwise the server default
    /// ([`Self::price_per_call`]), otherwise `None` (unpriced).
    #[must_use]
    pub fn price_for_tool(&self, tool: &str) -> Option<Micros> {
        self.prices.get(tool).copied().or(self.price_per_call)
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
            .field("price_per_call", &self.price_per_call)
            .field("prices", &self.prices)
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
    /// Optional per-tool prices per `tools/call` (exact USD decimal strings).
    #[serde(default)]
    prices: BTreeMap<String, String>,
    /// Optional server-wide default price per `tools/call` (exact USD decimal
    /// string).
    price_per_call: Option<String>,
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
        let (price_per_call, prices) =
            validate_prices(&entry, raw.price_per_call.as_deref(), &raw.prices)?;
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
            price_per_call,
            prices,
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

fn validate_prices(
    entry: &str,
    raw_default: Option<&str>,
    raw_tools: &BTreeMap<String, String>,
) -> Result<(Option<Micros>, BTreeMap<String, Micros>), ConfigError> {
    let price_per_call = raw_default
        .map(|raw| validate_price(entry, "price_per_call", raw))
        .transpose()?;
    let mut prices = BTreeMap::new();
    for (tool, raw) in raw_tools {
        validate_tool_name(entry, tool)?;
        let field = format!("prices[\"{tool}\"]");
        let micros = validate_price(entry, &field, raw)?;
        prices.insert(tool.clone(), micros);
    }
    Ok((price_per_call, prices))
}

fn validate_price(entry: &str, field: &str, raw: &str) -> Result<Micros, ConfigError> {
    let micros =
        Micros::parse_usd(raw).map_err(|error| invalid(entry, format!("{field}: {error}")))?;
    if micros > MAX_PRICE_PER_CALL {
        return Err(invalid(
            entry,
            format!("{field} must be at most $1,000 per call"),
        ));
    }
    Ok(micros)
}

fn validate_tool_name(entry: &str, name: &str) -> Result<(), ConfigError> {
    if name == "*" {
        return Err(invalid(
            entry,
            "prices tool name cannot be \"*\"; use price_per_call for a server default",
        ));
    }
    let valid = !name.is_empty()
        && name.trim() == name
        && name.chars().count() <= MAX_TOOL_NAME_CHARS
        && !name.bytes().any(|byte| byte.is_ascii_control());
    if !valid {
        return Err(invalid(
            entry,
            format!(
                "prices tool name must be 1 to {MAX_TOOL_NAME_CHARS} characters with no leading \
                 or trailing whitespace or ASCII control characters"
            ),
        ));
    }
    Ok(())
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
