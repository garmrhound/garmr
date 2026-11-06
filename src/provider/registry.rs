//! [`Providers`]: every configured provider, found by slug or by model.
//!
//! Anthropic is always there (from `[upstream]`, its `[[providers]]` entry
//! or the defaults) and takes every Anthropic Messages request, whatever the
//! model, as it always has: an unknown model follows `on_unknown_model`.
//! OpenAI Chat requests route by exact model name to the one provider that
//! lists it; there is no fallback.

use std::collections::{BTreeMap, HashMap, HashSet};

use super::{
    ANTHROPIC, Quirks, Upstream, UpstreamInitError, WireFormat, upstream::is_cleartext_remote,
};
use crate::config::{ModelConfig, ProviderConfig, UpstreamConfig};

/// One provider: who it is, how it differs from its format, its models and
/// how to reach it.
pub struct Provider {
    slug: String,
    quirks: Quirks,
    /// The built-in price catalog it uses, if any.
    catalog: Option<String>,
    /// Models listed in the config, with their rates and limits.
    models: BTreeMap<String, ModelConfig>,
    upstream: Upstream,
}

impl Provider {
    /// Anthropic at `upstream`. Its models and prices come from the built-in
    /// catalog. Only [`Providers`] builds providers, after its checks.
    fn anthropic(upstream: Upstream) -> Self {
        Self {
            slug: ANTHROPIC.to_owned(),
            quirks: Quirks::none(upstream.format()),
            catalog: Some(ANTHROPIC.to_owned()),
            models: BTreeMap::new(),
            upstream,
        }
    }

    /// # Errors
    /// As [`Upstream::new`].
    fn new(config: &ProviderConfig) -> Result<Self, UpstreamInitError> {
        Ok(Self {
            slug: config.slug.clone(),
            quirks: config.quirks,
            catalog: config.catalog.clone(),
            models: config.models.clone(),
            upstream: Upstream::new(&config.upstream)?,
        })
    }

    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    #[must_use]
    pub fn format(&self) -> WireFormat {
        self.upstream.format()
    }

    #[must_use]
    pub fn quirks(&self) -> Quirks {
        self.quirks
    }

    #[must_use]
    pub fn catalog(&self) -> Option<&str> {
        self.catalog.as_deref()
    }

    /// A model listed for this provider in the config.
    #[must_use]
    pub fn model(&self, name: &str) -> Option<&ModelConfig> {
        self.models.get(name)
    }

    #[must_use]
    pub fn upstream(&self) -> &Upstream {
        &self.upstream
    }

    /// Whether requests, and any key, go unencrypted to another machine.
    #[must_use]
    pub fn is_cleartext_remote(&self) -> bool {
        is_cleartext_remote(self.upstream.endpoint())
    }
}

/// Why the providers could not be set up. Names the provider, never its
/// URL or key.
#[derive(Debug, thiserror::Error)]
pub enum ProvidersError {
    #[error("provider {slug}")]
    Upstream {
        slug: String,
        #[source]
        source: UpstreamInitError,
    },
    /// The config refuses these first, with more detail.
    #[error("provider {slug}: {problem}")]
    Invalid { slug: String, problem: &'static str },
}

/// Every provider the gateway can send to.
pub struct Providers {
    anthropic: Provider,
    others: Vec<Provider>,
    /// OpenAI Chat model name → index in `others`.
    openai_chat: HashMap<String, usize>,
}

impl Providers {
    /// Anthropic at `upstream`, the only provider.
    ///
    /// # Errors
    /// `upstream` isn't in the Anthropic Messages format.
    pub fn anthropic_only(upstream: Upstream) -> Result<Self, ProvidersError> {
        Ok(Self {
            anthropic: anthropic_provider(upstream)?,
            others: Vec::new(),
            openai_chat: HashMap::new(),
        })
    }

    /// Anthropic at `anthropic`, plus `others`, each with its own client.
    ///
    /// # Errors
    /// A provider's client can't be built, Anthropic's upstream isn't in
    /// its format, or the others break a rule the config checks first: a
    /// bad or repeated slug, a second Anthropic Messages provider, or an
    /// OpenAI Chat model listed twice.
    pub fn from_config(
        anthropic: &UpstreamConfig,
        others: &[ProviderConfig],
    ) -> Result<Self, ProvidersError> {
        let built = |slug: &str, upstream: Result<Provider, UpstreamInitError>| {
            upstream.map_err(|source| ProvidersError::Upstream {
                slug: slug.to_owned(),
                source,
            })
        };
        let upstream = Upstream::new(anthropic).map_err(|source| ProvidersError::Upstream {
            slug: ANTHROPIC.to_owned(),
            source,
        })?;
        let anthropic = anthropic_provider(upstream)?;
        let others = others
            .iter()
            .map(|config| built(&config.slug, Provider::new(config)))
            .collect::<Result<Vec<_>, _>>()?;
        let openai_chat = openai_chat_routes(&others)?;
        Ok(Self {
            anthropic,
            others,
            openai_chat,
        })
    }

    /// The provider behind `/v1/messages`.
    #[must_use]
    pub fn anthropic(&self) -> &Provider {
        &self.anthropic
    }

    #[must_use]
    pub fn get(&self, slug: &str) -> Option<&Provider> {
        self.iter().find(|provider| provider.slug == slug)
    }

    /// The provider for a request in `format` naming `model`: Anthropic for
    /// every Anthropic Messages request; for OpenAI Chat, the provider that
    /// lists exactly `model`, or none.
    #[must_use]
    pub fn route(&self, format: WireFormat, model: &str) -> Option<&Provider> {
        match format {
            WireFormat::AnthropicMessages => Some(&self.anthropic),
            WireFormat::OpenAiChat => self
                .openai_chat
                .get(model)
                .and_then(|&index| self.others.get(index)),
        }
    }

    /// Anthropic first, then the others in config order.
    pub fn iter(&self) -> impl Iterator<Item = &Provider> {
        std::iter::once(&self.anthropic).chain(&self.others)
    }
}

/// Anthropic at `upstream`, which must speak Anthropic Messages: otherwise
/// `/v1/messages` would be sent to another format's endpoint.
fn anthropic_provider(upstream: Upstream) -> Result<Provider, ProvidersError> {
    if upstream.format() == WireFormat::AnthropicMessages {
        Ok(Provider::anthropic(upstream))
    } else {
        Err(ProvidersError::Invalid {
            slug: ANTHROPIC.to_owned(),
            problem: "the anthropic provider's format must be anthropic_messages",
        })
    }
}

/// Each OpenAI Chat model's provider, refusing a bad or repeated slug, a
/// second Anthropic Messages provider, or a model listed twice.
fn openai_chat_routes(others: &[Provider]) -> Result<HashMap<String, usize>, ProvidersError> {
    let invalid = |provider: &Provider, problem| ProvidersError::Invalid {
        slug: provider.slug.clone(),
        problem,
    };
    let mut slugs = HashSet::from([ANTHROPIC]);
    let mut routes = HashMap::new();
    for (index, provider) in others.iter().enumerate() {
        if !super::is_valid(&provider.slug) {
            return Err(invalid(provider, "the slug is not a valid provider name"));
        }
        if !slugs.insert(provider.slug.as_str()) {
            return Err(invalid(provider, "the slug is already used"));
        }
        if provider.format() != WireFormat::OpenAiChat {
            return Err(invalid(provider, "only anthropic uses anthropic_messages"));
        }
        for model in provider.models.keys() {
            if routes.insert(model.clone(), index).is_some() {
                return Err(invalid(provider, "a model belongs to another provider"));
            }
        }
    }
    Ok(routes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{ANTHROPIC_API_KEY_ENV, Config, DATABASE_URL_ENV, Secret},
        provider::{StreamUsage, UpstreamAuth},
        proxy::test_support::upstream_config,
    };

    const LLAMA: &str = "llama3.1:latest";

    /// Anthropic plus a local Ollama serving [`LLAMA`], from config text.
    fn config() -> Config {
        let source = format!(
            "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
             [[providers]]\nslug = \"ollama\"\nformat = \"openai_chat\"\n\
             base_url = \"http://127.0.0.1:11434/v1\"\nquirks = [\"ollama\"]\n\
             [providers.models.\"{LLAMA}\"]\ninput_usd_per_mtok = \"0\"\n\
             output_usd_per_mtok = \"0.5\"\ncontext_window = 131072\nmax_output_tokens = 8192\n"
        );
        Config::parse(&source, |name| match name {
            ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
            DATABASE_URL_ENV => Some("postgres://unused/garmr".to_string()),
            _ => None,
        })
        .unwrap()
    }

    fn providers() -> Providers {
        let config = config();
        Providers::from_config(&config.upstream, &config.providers).unwrap()
    }

    fn slug(provider: Option<&Provider>) -> Option<&str> {
        provider.map(Provider::slug)
    }

    #[test]
    fn every_anthropic_messages_request_routes_to_anthropic() {
        // Arrange
        let providers = providers();

        // Act + Assert
        for model in ["claude-sonnet-5-5", "claude-unknown", LLAMA, ""] {
            assert_eq!(
                slug(providers.route(WireFormat::AnthropicMessages, model)),
                Some(ANTHROPIC),
                "{model}"
            );
        }
    }

    #[test]
    fn openai_chat_routes_by_exact_model_name_only() {
        // Arrange
        let providers = providers();

        // Act + Assert
        assert_eq!(
            slug(providers.route(WireFormat::OpenAiChat, LLAMA)),
            Some("ollama")
        );
        for model in [
            "llama3.1",
            "LLAMA3.1:latest",
            "llama3.1:latest ",
            "claude-sonnet-5-5",
        ] {
            assert!(
                providers.route(WireFormat::OpenAiChat, model).is_none(),
                "{model}"
            );
        }
    }

    #[test]
    fn providers_are_found_by_slug_with_their_settings() {
        // Arrange
        let providers = providers();

        // Act
        let anthropic = providers.get(ANTHROPIC).unwrap();
        let ollama = providers.get("ollama").unwrap();

        // Assert
        assert!(providers.get("openai").is_none());
        assert_eq!(
            providers.iter().map(Provider::slug).collect::<Vec<_>>(),
            [ANTHROPIC, "ollama"]
        );
        assert_eq!(anthropic.format(), WireFormat::AnthropicMessages);
        assert_eq!(anthropic.catalog(), Some(ANTHROPIC));
        assert_eq!(anthropic.quirks().stream_usage, StreamUsage::AlwaysSent);
        assert!(anthropic.model(LLAMA).is_none());
        assert_eq!(ollama.format(), WireFormat::OpenAiChat);
        assert_eq!(ollama.catalog(), None);
        assert!(ollama.quirks().ollama_max_tokens);
        assert_eq!(ollama.quirks().stream_usage, StreamUsage::Inject);
        assert_eq!(ollama.model(LLAMA).unwrap().max_output_tokens, 8192);
        assert_eq!(
            ollama.upstream().endpoint().as_str(),
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        assert!(!ollama.is_cleartext_remote());
    }

    #[test]
    fn a_single_provider_registry_holds_only_anthropic() {
        // Arrange
        let upstream = Upstream::new(&upstream_config("http://10.0.0.5:8080")).unwrap();

        // Act
        let providers = Providers::anthropic_only(upstream).unwrap();

        // Assert
        assert_eq!(providers.iter().count(), 1);
        assert_eq!(providers.anthropic().slug(), ANTHROPIC);
        assert!(providers.anthropic().is_cleartext_remote());
        assert!(providers.route(WireFormat::OpenAiChat, LLAMA).is_none());
    }

    #[test]
    fn a_providers_bad_key_fails_naming_the_provider_not_the_key() {
        // Arrange
        let mut config = config();
        config.providers[0].upstream.auth = UpstreamAuth::Bearer(Secret::new("sk-bad\nkey"));

        // Act
        let error = Providers::from_config(&config.upstream, &config.providers)
            .err()
            .unwrap();

        // Assert
        let shown = format!("{:#}", anyhow::Error::from(error));
        assert_eq!(
            shown,
            "provider ollama: the API key contains characters that are not allowed in an HTTP \
             header"
        );
    }

    #[test]
    fn providers_that_clash_are_refused_even_without_the_config_checks() {
        // Arrange
        let config = config();
        let ollama = config.providers[0].clone();
        let renamed = |slug: &str| ProviderConfig {
            slug: slug.to_owned(),
            ..ollama.clone()
        };
        let messages = ProviderConfig {
            slug: "claude-proxy".to_owned(),
            upstream: upstream_config("https://proxy.internal"),
            models: BTreeMap::new(),
            ..ollama.clone()
        };
        let cases = [
            (
                vec![ollama.clone(), ollama.clone()],
                "the slug is already used",
            ),
            (vec![renamed(ANTHROPIC)], "the slug is already used"),
            (
                vec![ollama.clone(), renamed("vllm")],
                "a model belongs to another provider",
            ),
            (vec![messages], "only anthropic uses anthropic_messages"),
            (
                vec![renamed("Ollama")],
                "the slug is not a valid provider name",
            ),
        ];

        for (others, problem) in cases {
            // Act
            let error = Providers::from_config(&config.upstream, &others)
                .err()
                .unwrap();

            // Assert
            assert!(
                matches!(&error, ProvidersError::Invalid { problem: found, .. } if *found == problem),
                "{error}"
            );
        }
    }

    #[test]
    fn an_anthropic_upstream_in_another_format_is_refused_by_both_constructors() {
        // Arrange: only a hand-built config can do this.
        let openai_shaped = UpstreamConfig {
            format: WireFormat::OpenAiChat,
            ..upstream_config("https://api.anthropic.com")
        };
        let upstream = Upstream::new(&openai_shaped).unwrap();

        // Act
        let from_config = Providers::from_config(&openai_shaped, &[]).err().unwrap();
        let only = Providers::anthropic_only(upstream).err().unwrap();

        // Assert
        for error in [from_config, only] {
            assert_eq!(
                error.to_string(),
                "provider anthropic: the anthropic provider's format must be anthropic_messages"
            );
        }
    }
}
