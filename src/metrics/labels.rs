//! [`ModelLabels`]: the only provider and model label values a scrape can
//! show. A provider is a configured slug; a model is one that provider's
//! catalog or config lists. Anything else is `other`, so what clients send
//! (or a provider reports) can't add series.

use std::collections::{BTreeMap, BTreeSet};

use super::OTHER;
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
/// sanitisation rule for `tool` labels (milestone 17, ADR 0009 section 4).
///
/// A server must be one of the declared slugs; anything else is `other` (or
/// [`UNROUTED`] when absent). A tool name is kept only when it belongs to a
/// declared server and holds safe identifier bytes (never URLs, arguments,
/// whitespace, control characters or overlong strings); otherwise `other`.
#[cfg(feature = "mcp")]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolLabels(BTreeSet<String>);

#[cfg(feature = "mcp")]
impl ToolLabels {
    /// `servers`: the declared MCP server slugs.
    #[must_use]
    pub fn new<S>(servers: impl IntoIterator<Item = S>) -> Self
    where
        S: Into<String>,
    {
        Self(servers.into_iter().map(Into::into).collect())
    }

    /// `slug` if it is a declared MCP server; [`UNROUTED`] for none;
    /// otherwise `other`.
    #[must_use]
    pub fn server<'a>(&'a self, slug: Option<&str>) -> &'a str {
        match slug {
            None => UNROUTED,
            Some(slug) => self.0.get(slug).map_or(OTHER, String::as_str),
        }
    }

    /// `raw` if `server` is a declared server and `raw` is a safe tool name;
    /// otherwise `other`. `server` is a label from [`Self::server`].
    #[must_use]
    pub fn tool<'a>(&self, server: &str, raw: Option<&'a str>) -> &'a str {
        if !self.0.contains(server) {
            return OTHER;
        }
        match raw {
            Some(name) if is_safe_tool_label(name) => name,
            _ => OTHER,
        }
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
    fn a_declared_mcp_server_and_safe_tool_name_are_their_own_labels() {
        // Arrange
        let labels = ToolLabels::new(["search", "files"]);

        // Act
        let server = labels.server(Some("search"));
        let tool = labels.tool(server, Some("web_search-v1.0/run"));

        // Assert
        assert_eq!((server, tool), ("search", "web_search-v1.0/run"));
    }

    #[cfg(feature = "mcp")]
    #[test]
    fn unknown_servers_urls_arguments_and_malformed_tool_names_are_other() {
        // Arrange
        let labels = ToolLabels::new(["search"]);
        let long = format!("web{}", "x".repeat(model_name::MAX_MODEL_LEN));

        // Act + Assert
        assert_eq!(labels.server(Some("unknown")), OTHER);
        assert_eq!(labels.server(Some("https://evil.example")), OTHER);
        assert_eq!(labels.server(None), UNROUTED);
        assert_eq!(labels.tool("search", Some("https://evil.example/a")), OTHER);
        assert_eq!(labels.tool("search", Some("file:///docs/a.md")), OTHER);
        assert_eq!(labels.tool("search", Some("x://Host/a%7Eb")), OTHER);
        assert_eq!(labels.tool("search", Some(r#"{"q":"secret"}"#)), OTHER);
        assert_eq!(labels.tool("search", Some("web\nnewline")), OTHER);
        assert_eq!(labels.tool("search", Some("two words")), OTHER);
        assert_eq!(labels.tool("search", Some("")), OTHER);
        assert_eq!(labels.tool("search", Some(&long)), OTHER);
        assert_eq!(labels.tool("search", None), OTHER);
        assert_eq!(labels.tool(OTHER, Some("web")), OTHER);
        assert_eq!(labels.tool(UNROUTED, Some("web")), OTHER);
    }
}
