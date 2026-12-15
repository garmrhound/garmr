//! [`ModelLabels`]: the only provider and model label values a scrape can
//! show. A provider is a configured slug; a model is one that provider's
//! catalog or config lists. Anything else is `other`, so what clients send
//! (or a provider reports) can't add series.

use std::collections::{BTreeMap, BTreeSet};
#[cfg(feature = "mcp")]
use std::sync::Arc;

use super::OTHER;
#[cfg(feature = "mcp")]
use crate::{
    control::ControlCache,
    identity::Identity,
    mcp::{
        McpServer, McpServers,
        grants::{PrincipalGrants, Target, TargetKind, filter_tools},
    },
};
use crate::{model_name, pricing::Catalog, provider::Providers};

/// The provider label of a request that was never routed (on
/// `/v1/chat/completions`, a model no provider lists).
pub const UNROUTED: &str = "none";

/// Each configured provider's slug and the models it lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelLabels(BTreeMap<String, BTreeSet<String>>);

impl ModelLabels {
    /// `providers` as (slug, the model names it lists).
    #[must_use]
    pub fn new<S, M>(providers: impl IntoIterator<Item = (S, M)>) -> Self
    where
        S: Into<String>,
        M: IntoIterator,
        M::Item: Into<String>,
    {
        Self(
            providers
                .into_iter()
                .map(|(slug, models)| (slug.into(), models.into_iter().map(Into::into).collect()))
                .collect(),
        )
    }

    /// Every provider in the registry, with its catalog and configured
    /// models: what `main` gives the metrics.
    #[must_use]
    pub fn from_providers(providers: &Providers) -> Self {
        Self::new(
            providers
                .iter()
                .map(|provider| (provider.slug(), provider.model_names())),
        )
    }

    /// One provider, the catalog's, with the models it lists.
    #[must_use]
    pub fn from_catalog(catalog: &Catalog) -> Self {
        Self::new([(catalog.provider(), catalog.model_ids())])
    }

    /// `slug` if it is a configured provider; [`UNROUTED`] for none;
    /// otherwise `other`.
    #[must_use]
    pub fn provider<'a>(&'a self, slug: Option<&str>) -> &'a str {
        match slug {
            None => UNROUTED,
            Some(slug) => self
                .0
                .get_key_value(slug)
                .map_or(OTHER, |(known, _)| known.as_str()),
        }
    }

    /// `raw` if `provider` lists it by that exact name; otherwise `other`.
    /// `provider` is a label from [`Self::provider`].
    #[must_use]
    pub fn model<'a>(&'a self, provider: &str, raw: Option<&str>) -> &'a str {
        let Some(models) = self.0.get(provider) else {
            return OTHER;
        };
        raw.map(model_name::exact_label)
            .and_then(|label| models.get(&label))
            .map_or(OTHER, String::as_str)
    }
}

/// The declared MCP server slugs a scrape may show as `server` labels, and the
/// concrete-grant allowlist for `tool` labels (milestone 17, ADR 0009 section 4).
///
/// A server must be one of the declared slugs; anything else is `other` (or
/// [`UNROUTED`] when absent). A tool name is kept only when:
/// - `server` is a declared slug,
/// - the name holds safe identifier bytes (never URLs, arguments, whitespace,
///   control characters or overlong strings), and
/// - the caller holds a **concrete** `TargetKind::Tool` grant naming that exact
///   tool on `server`.
///
/// Wildcard grants (`server:*` and `tool:*`) do not bound tool-name
/// cardinality, so calls authorised only by a wildcard emit `tool="other"`.
/// Refused calls (never forwarded upstream) are collapsed to `tool="other"` in
/// [`super::MetricsSink`] before this allowlist is consulted.
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, Default)]
pub struct ToolLabels {
    servers: BTreeSet<String>,
    cache: Option<Arc<ControlCache>>,
}

#[cfg(feature = "mcp")]
impl ToolLabels {
    /// `servers`: the declared MCP server slugs. Without a [`ControlCache`]
    /// attached via [`Self::with_cache`], [`Self::tool_for_identity`] always
    /// returns `other`.
    #[must_use]
    pub fn new<S>(servers: impl IntoIterator<Item = S>) -> Self
    where
        S: Into<String>,
    {
        Self {
            servers: servers.into_iter().map(Into::into).collect(),
            cache: None,
        }
    }

    /// Every declared MCP server in `servers`: what `main` gives the metrics.
    #[must_use]
    pub fn from_servers(servers: &McpServers) -> Self {
        Self::new(servers.iter().map(McpServer::slug))
    }

    /// Attaches the live [`ControlCache`] so [`Self::tool_for_identity`] reads
    /// concrete tool grants from the current control snapshot (including live
    /// reloads).
    #[must_use]
    pub fn with_cache(mut self, cache: Arc<ControlCache>) -> Self {
        self.cache = Some(cache);
        self
    }

    /// `slug` if it is a declared MCP server; [`UNROUTED`] for none;
    /// otherwise `other`.
    #[must_use]
    pub fn server<'a>(&'a self, slug: Option<&str>) -> &'a str {
        match slug {
            None => UNROUTED,
            Some(slug) => self.servers.get(slug).map_or(OTHER, String::as_str),
        }
    }

    /// `raw` if `server` is a declared server, `raw` is a safe tool name,
    /// `grants` contains a concrete `TargetKind::Tool` grant naming `raw` on
    /// `server`, and the effective grant evaluation (org ceiling plus any
    /// narrower levels) allows calling `raw`; otherwise `other`. Wildcard
    /// grants (`server:*` and `tool:*`) never promote an ungranted name out of
    /// `other`.
    ///
    /// `server` is a label from [`Self::server`].
    #[must_use]
    pub fn tool<'a>(
        &self,
        server: &str,
        raw: Option<&'a str>,
        grants: &PrincipalGrants,
    ) -> &'a str {
        if !self.servers.contains(server) {
            return OTHER;
        }
        let Some(name) = raw else {
            return OTHER;
        };
        if !is_safe_tool_label(name) {
            return OTHER;
        }
        let has_concrete_grant = grants.entries().iter().any(|grant| match &grant.target {
            Target::Mcp(mcp) => {
                mcp.server == server
                    && mcp.kind == TargetKind::Tool
                    && mcp.name != "*"
                    && mcp.name == name
            }
        });
        let effectively_allowed = !filter_tools(grants, server, [name], |tool| *tool).is_empty();
        if has_concrete_grant && effectively_allowed {
            name
        } else {
            OTHER
        }
    }

    /// Resolves the `tool` label for `identity` against the attached
    /// [`ControlCache`]'s current snapshot. Returns `other` when no cache is
    /// attached.
    #[must_use]
    pub fn tool_for_identity<'a>(
        &self,
        server: &str,
        raw: Option<&'a str>,
        identity: &Identity,
    ) -> &'a str {
        let Some(cache) = &self.cache else {
            return OTHER;
        };
        let grants = cache.snapshot().grants_for(identity);
        self.tool(server, raw, &grants)
    }
}

/// Safe ASCII identifier bytes for a `tool` metric label: no `:`, `?`, `#`,
/// `=`, whitespace, quotes or control characters, so URLs and JSON arguments
/// are never emitted as labels.
#[cfg(feature = "mcp")]
fn is_safe_tool_label(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= model_name::MAX_MODEL_LEN
        && raw
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-/".contains(&byte))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels() -> ModelLabels {
        ModelLabels::new([
            ("anthropic", vec!["claude-sonnet-5-5"]),
            ("ollama", vec!["llama3.1:latest", "qwen3"]),
        ])
    }

    #[test]
    fn a_configured_provider_and_its_listed_model_are_their_own_labels() {
        // Arrange
        let labels = labels();

        // Act
        let provider = labels.provider(Some("ollama"));
        let model = labels.model(provider, Some("llama3.1:latest"));

        // Assert
        assert_eq!((provider, model), ("ollama", "llama3.1:latest"));
    }

    #[test]
    fn a_model_another_provider_lists_is_other() {
        // Arrange
        let labels = labels();

        // Act
        let model = labels.model("ollama", Some("claude-sonnet-5-5"));

        // Assert
        assert_eq!(model, OTHER);
    }

    #[test]
    fn unknown_unlisted_and_malformed_names_are_other() {
        // Arrange
        let labels = labels();
        let long = format!("qwen3{}", "x".repeat(200));

        // Act + Assert
        assert_eq!(labels.provider(Some("vllm")), OTHER);
        assert_eq!(labels.provider(None), UNROUTED);
        assert_eq!(labels.model("ollama", Some("made-up")), OTHER);
        assert_eq!(labels.model("ollama", Some("qwen3\n")), OTHER);
        assert_eq!(labels.model("ollama", Some(&long)), OTHER);
        assert_eq!(labels.model("ollama", None), OTHER);
        assert_eq!(labels.model(OTHER, Some("qwen3")), OTHER);
        assert_eq!(labels.model(UNROUTED, Some("qwen3")), OTHER);
    }

    #[test]
    fn a_catalog_labels_its_own_provider_s_models() {
        // Arrange
        let catalog = Catalog::built_in().expect("catalog");

        // Act
        let labels = ModelLabels::from_catalog(&catalog);

        // Assert
        assert_eq!(labels.provider(Some("anthropic")), "anthropic");
        assert_eq!(
            labels.model("anthropic", Some("claude-sonnet-5-5")),
            "claude-sonnet-5-5"
        );
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn a_declared_mcp_server_and_concretely_granted_tool_are_their_own_labels() {
        // Arrange
        use crate::mcp::grants::{Grant, McpTarget, PrincipalLevel};
        let labels = ToolLabels::new(["search", "files"]);
        let grants = PrincipalGrants::new().with_grant(Grant::mcp(
            PrincipalLevel::Org,
            McpTarget::tool("search", "web_search-v1.0/run"),
        ));

        // Act
        let server = labels.server(Some("search"));
        let tool = labels.tool(server, Some("web_search-v1.0/run"), &grants);

        // Assert
        assert_eq!((server, tool), ("search", "web_search-v1.0/run"));
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn wildcard_granted_and_ungranted_tools_are_other() {
        // Arrange
        use crate::mcp::grants::{Grant, McpTarget, PrincipalLevel};
        let labels = ToolLabels::new(["search", "files"]);
        let grants = PrincipalGrants::new()
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::kind_all("search", TargetKind::Tool),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::server_all("files"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::prompt("search", "summarise"),
            ));

        // Act + Assert
        assert_eq!(labels.tool("search", Some("web"), &grants), OTHER);
        assert_eq!(labels.tool("search", Some("*"), &grants), OTHER);
        assert_eq!(labels.tool("search", Some("summarise"), &grants), OTHER);
        assert_eq!(labels.tool("files", Some("read"), &grants), OTHER);
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn unknown_servers_urls_arguments_and_malformed_tool_names_are_other() {
        // Arrange
        use crate::mcp::grants::{Grant, McpTarget, PrincipalLevel};
        let labels = ToolLabels::new(["search"]);
        let long = format!("web{}", "x".repeat(model_name::MAX_MODEL_LEN));
        // Even if malformed names somehow appeared in grants, the safe-byte
        // check still forces them to `other`.
        let grants = PrincipalGrants::from_grants(
            [
                "https://evil.example/a",
                "file:///docs/a.md",
                "x://Host/a%7Eb",
                r#"{"q":"secret"}"#,
                "web\nnewline",
                "two words",
                "",
                long.as_str(),
                "web",
            ]
            .into_iter()
            .map(|name| Grant::mcp(PrincipalLevel::Org, McpTarget::tool("search", name))),
        );

        // Act + Assert
        assert_eq!(labels.server(Some("unknown")), OTHER);
        assert_eq!(labels.server(Some("https://evil.example")), OTHER);
        assert_eq!(labels.server(None), UNROUTED);
        assert_eq!(
            labels.tool("search", Some("https://evil.example/a"), &grants),
            OTHER
        );
        assert_eq!(
            labels.tool("search", Some("file:///docs/a.md"), &grants),
            OTHER
        );
        assert_eq!(
            labels.tool("search", Some("x://Host/a%7Eb"), &grants),
            OTHER
        );
        assert_eq!(
            labels.tool("search", Some(r#"{"q":"secret"}"#), &grants),
            OTHER
        );
        assert_eq!(labels.tool("search", Some("web\nnewline"), &grants), OTHER);
        assert_eq!(labels.tool("search", Some("two words"), &grants), OTHER);
        assert_eq!(labels.tool("search", Some(""), &grants), OTHER);
        assert_eq!(labels.tool("search", Some(&long), &grants), OTHER);
        assert_eq!(labels.tool("search", None, &grants), OTHER);
        assert_eq!(labels.tool(OTHER, Some("web"), &grants), OTHER);
        assert_eq!(labels.tool(UNROUTED, Some("web"), &grants), OTHER);
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn tool_for_identity_tracks_live_control_cache_reloads() {
        // Arrange
        use crate::{
            control::{ControlSnapshot, GrantPrincipal, McpGrants},
            identity::test_support::alice,
            mcp::grants::McpTarget,
        };
        let caller = alice();
        let cache = Arc::new(ControlCache::new(ControlSnapshot::default()));
        let labels = ToolLabels::new(["search"]).with_cache(Arc::clone(&cache));

        // Act + Assert: before any grant exists, `web` is `other`.
        assert_eq!(
            labels.tool_for_identity("search", Some("web"), &caller),
            OTHER
        );

        // Replace snapshot with a concrete tool grant for Alice's org.
        let mut grants = McpGrants::new();
        grants.push(
            GrantPrincipal::Org {
                org_id: caller.org_id,
            },
            Some("g1".into()),
            Target::Mcp(McpTarget::tool("search", "web")),
        );
        cache.replace(ControlSnapshot::default().with_mcp_grants(grants));

        assert_eq!(
            labels.tool_for_identity("search", Some("web"), &caller),
            "web"
        );
        assert_eq!(
            labels.tool_for_identity("search", Some("ungranted"), &caller),
            OTHER
        );
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn a_tool_named_only_by_lower_level_when_org_excludes_it_is_other() {
        // Arrange
        use crate::mcp::grants::{Grant, McpTarget, PrincipalLevel};
        let labels = ToolLabels::new(["search"]);
        let no_org = PrincipalGrants::new()
            .with_grant(Grant::mcp(
                PrincipalLevel::Team,
                McpTarget::tool("search", "web"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Member,
                McpTarget::tool("search", "web"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Key,
                McpTarget::tool("search", "web"),
            ));
        let org_other_tool = PrincipalGrants::new()
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::tool("search", "docs"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Team,
                McpTarget::tool("search", "web"),
            ));

        // Act + Assert
        assert_eq!(labels.tool("search", Some("web"), &no_org), OTHER);
        assert_eq!(labels.tool("search", Some("web"), &org_other_tool), OTHER);
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn a_tool_narrowed_out_by_a_lower_level_is_other() {
        // Arrange
        use crate::mcp::grants::{Grant, McpTarget, PrincipalLevel};
        let labels = ToolLabels::new(["search"]);
        let narrowed_by_team = PrincipalGrants::new()
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::tool("search", "web"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::tool("search", "docs"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Team,
                McpTarget::tool("search", "docs"),
            ));
        let narrowed_by_member = PrincipalGrants::new()
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::tool("search", "web"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Team,
                McpTarget::tool("search", "web"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Member,
                McpTarget::tool("search", "docs"),
            ));
        let narrowed_by_key = PrincipalGrants::new()
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::tool("search", "web"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Key,
                McpTarget::tool("search", "docs"),
            ));

        // Act + Assert
        assert_eq!(labels.tool("search", Some("web"), &narrowed_by_team), OTHER);
        assert_eq!(
            labels.tool("search", Some("web"), &narrowed_by_member),
            OTHER
        );
        assert_eq!(labels.tool("search", Some("web"), &narrowed_by_key), OTHER);
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn a_concretely_granted_tool_passing_org_ceiling_and_narrowing_keeps_its_label() {
        // Arrange
        use crate::mcp::grants::{Grant, McpTarget, PrincipalLevel};
        let labels = ToolLabels::new(["search"]);
        let wildcard_org_concrete_team = PrincipalGrants::new()
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::server_all("search"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Team,
                McpTarget::tool("search", "web"),
            ));
        let concrete_org_and_narrowed_levels = PrincipalGrants::new()
            .with_grant(Grant::mcp(
                PrincipalLevel::Org,
                McpTarget::tool("search", "web"),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Team,
                McpTarget::kind_all("search", TargetKind::Tool),
            ))
            .with_grant(Grant::mcp(
                PrincipalLevel::Key,
                McpTarget::tool("search", "web"),
            ));

        // Act + Assert
        assert_eq!(
            labels.tool("search", Some("web"), &wildcard_org_concrete_team),
            "web"
        );
        assert_eq!(
            labels.tool("search", Some("web"), &concrete_org_and_narrowed_levels),
            "web"
        );
    }
}
