//! [`Providers`]: every configured provider, found by slug or by model.
//!
//! Anthropic is always there (from `[upstream]`, its `[[providers]]` entry
//! or the defaults) and takes every Anthropic Messages request, whatever the
//! model, as it always has: an unknown model follows `on_unknown_model`.
//! OpenAI Chat requests route by exact model name to the one provider that
//! lists it, in its config or its catalog. A valid name no provider lists
//! goes to the one provider with `unlisted_models = "forward"`, if any, and
//! is a 404 otherwise: there is no other fallback. A Claude-looking name is
//! just another unlisted name here (`/v1/messages` serves Claude).
//!
//! Each provider's prices are built here, once: a built-in catalog (under
//! the provider's own slug), or its configured models and `default_model`.
//! A provider with neither has no prices, so admission refuses it.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use super::{
    ANTHROPIC, Quirks, UnlistedModels, Upstream, UpstreamInitError, WireFormat,
    upstream::is_cleartext_remote,
};
use crate::{
    config::{ModelConfig, ProviderConfig, UpstreamConfig},
    model_name,
    pricing::{Catalog, CatalogError, Catalogs, ConfiguredPrice},
};

/// One provider: who it is, how it differs from its format, its models and
/// how to reach it.
pub struct Provider {
    slug: String,
    quirks: Quirks,
    /// The built-in price catalog it uses, if any.
    catalog: Option<String>,
    /// Models listed in the config, with their rates and limits.
    models: BTreeMap<String, ModelConfig>,
    /// The rates and limits of every model `models` doesn't list.
    default_model: Option<ModelConfig>,
    /// Its base prices: the catalog, or the configured rates.
    prices: Option<Arc<Catalog>>,
    /// Whether models no provider lists are sent here.
    unlisted_models: UnlistedModels,
    upstream: Upstream,
}

impl Provider {
    /// Anthropic at `upstream`. Its models and prices come from the built-in
    /// catalog. Only [`Providers`] builds providers, after its checks.
    fn anthropic(upstream: Upstream) -> Result<Self, ProvidersError> {
        let prices = Catalog::built_in().map_err(|source| ProvidersError::Prices {
            slug: ANTHROPIC.to_owned(),
            source,
        })?;
        Ok(Self {
            slug: ANTHROPIC.to_owned(),
            quirks: Quirks::none(upstream.format()),
            catalog: Some(ANTHROPIC.to_owned()),
            models: BTreeMap::new(),
            default_model: None,
            prices: Some(Arc::new(prices)),
            unlisted_models: UnlistedModels::Refuse,
            upstream,
        })
    }

    /// # Errors
    /// As [`Upstream::new`], or its prices are invalid.
    fn new(config: &ProviderConfig) -> Result<Self, ProvidersError> {
        if !super::is_valid(&config.slug) {
            return Err(ProvidersError::Invalid {
                slug: config.slug.clone(),
                problem: "the slug is not a valid provider name",
            });
        }
        let upstream =
            Upstream::new(&config.upstream).map_err(|source| ProvidersError::Upstream {
                slug: config.slug.clone(),
                source,
            })?;
        Ok(Self {
            slug: config.slug.clone(),
            quirks: config.quirks,
            catalog: config.catalog.clone(),
            models: config.models.clone(),
            default_model: config.default_model,
            prices: prices_of(config, upstream.format())?.map(Arc::new),
            unlisted_models: config.unlisted_models,
            upstream,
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

    /// Whether models no provider lists are sent here.
    #[must_use]
    pub fn unlisted_models(&self) -> UnlistedModels {
        self.unlisted_models
    }

    /// A model listed for this provider in the config.
    #[must_use]
    pub fn model(&self, name: &str) -> Option<&ModelConfig> {
        self.models.get(name)
    }

    /// Whether its prices come from its config (`[providers.models]`,
    /// `default_model`), not a built-in catalog: a self-hosted server,
    /// whose output cap Garmr enforces by rewriting the body.
    #[must_use]
    pub fn is_config_priced(&self) -> bool {
        self.catalog.is_none()
    }

    /// The configured maximum output of `model`: the listed model's
    /// `max_output_tokens`, else `default_model`'s. `None` when neither
    /// covers it (and always for a catalog provider such as `anthropic`).
    /// The same limit the estimate clamps to for a configured model.
    #[must_use]
    pub fn max_output(&self, model: Option<&str>) -> Option<u64> {
        model
            .and_then(|name| self.models.get(name))
            .or(self.default_model.as_ref())
            .map(|model| model.max_output_tokens)
    }

    /// Whether a non-2xx answer's body goes back to the client as sent
    /// (decided by the user, 2026-11-15: "pass hosted, replace
    /// self-hosted"). A hosted (catalog-priced) provider's errors are
    /// written for API clients; a self-hosted server's may carry hostnames,
    /// paths or stack traces, so the gateway sends a static body instead.
    #[must_use]
    pub fn passes_upstream_error_bodies(&self) -> bool {
        !self.is_config_priced()
    }

    #[must_use]
    pub fn upstream(&self) -> &Upstream {
        &self.upstream
    }

    /// Its base prices, keyed by its slug; `None` if it has none.
    #[must_use]
    pub fn prices(&self) -> Option<&Arc<Catalog>> {
        self.prices.as_ref()
    }

    /// Every model name that routes here: configured and catalog models
    /// (a name may repeat).
    pub fn model_names(&self) -> impl Iterator<Item = &str> {
        let catalog = self.prices.iter().flat_map(|prices| prices.model_ids());
        self.models.keys().map(String::as_str).chain(catalog)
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
    #[error("provider {slug}: its prices are invalid")]
    Prices {
        slug: String,
        #[source]
        source: CatalogError,
    },
}

/// `config`'s base prices: its built-in catalog under its own slug, or its
/// configured models and default, or none.
fn prices_of(
    config: &ProviderConfig,
    format: WireFormat,
) -> Result<Option<Catalog>, ProvidersError> {
    let prices_error = |source| ProvidersError::Prices {
        slug: config.slug.clone(),
        source,
    };
    if let Some(name) = &config.catalog {
        let catalog = Catalog::built_in_named(name).map_err(prices_error)?;
        if catalog.format() != format {
            return Err(ProvidersError::Invalid {
                slug: config.slug.clone(),
                problem: "its catalog is for another wire format",
            });
        }
        return Ok(Some(catalog.for_provider(&config.slug)));
    }
    if config.models.is_empty() && config.default_model.is_none() {
        return Ok(None);
    }
    let price = |model: &ModelConfig| ConfiguredPrice {
        input: model.input_usd_per_mtok,
        output: model.output_usd_per_mtok,
        context_window: model.context_window,
        max_output: model.max_output_tokens,
    };
    let models = config
        .models
        .iter()
        .map(|(name, model)| (name.clone(), price(model)));
    Catalog::configured(
        &config.slug,
        models,
        config.default_model.as_ref().map(price),
    )
    .map(Some)
    .map_err(prices_error)
}

/// Where an OpenAI Chat request goes.
#[derive(Clone, Copy)]
pub struct Routed<'a> {
    pub provider: &'a Provider,
    /// No provider lists the model: it reached `provider` only because
    /// that provider forwards unlisted models.
    pub forwarded: bool,
}

/// Every provider the gateway can send to.
pub struct Providers {
    anthropic: Provider,
    others: Vec<Provider>,
    /// OpenAI Chat model name → index in `others`.
    openai_chat: HashMap<String, usize>,
    /// The index in `others` of the provider that takes unlisted models.
    forward: Option<usize>,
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
            forward: None,
        })
    }

    /// Every provider's base prices, for the price books.
    #[must_use]
    pub fn catalogs(&self) -> Catalogs {
        Catalogs::new(self.iter().filter_map(|provider| provider.prices.clone()))
    }

    /// Anthropic at `anthropic`, plus `others`, each with its own client.
    ///
    /// # Errors
    /// A provider's client or prices can't be built, Anthropic's upstream
    /// isn't in its format, or the others break a rule the config checks
    /// first: a bad or repeated slug, a second Anthropic Messages provider,
    /// an OpenAI Chat model (configured or in a catalog) listed twice, or a
    /// second provider forwarding unlisted models, or one that would forward
    /// them with no price or cap for them.
    pub fn from_config(
        anthropic: &UpstreamConfig,
        others: &[ProviderConfig],
    ) -> Result<Self, ProvidersError> {
        let upstream = Upstream::new(anthropic).map_err(|source| ProvidersError::Upstream {
            slug: ANTHROPIC.to_owned(),
            source,
        })?;
        let anthropic = anthropic_provider(upstream)?;
        let others = others
            .iter()
            .map(Provider::new)
            .collect::<Result<Vec<_>, _>>()?;
        let openai_chat = openai_chat_routes(&others)?;
        let forward = forward_route(&others)?;
        Ok(Self {
            anthropic,
            others,
            openai_chat,
            forward,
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

    /// The provider for a request in `format` naming `model` (the exact
    /// name sent): Anthropic for every Anthropic Messages request; for
    /// OpenAI Chat, the provider that lists exactly `model`, else the one
    /// forwarding unlisted models (only for a name that is a valid model
    /// label, so nothing a provider couldn't list is sent), else none.
    #[must_use]
    pub fn route(&self, format: WireFormat, model: &str) -> Option<&Provider> {
        match format {
            WireFormat::AnthropicMessages => Some(&self.anthropic),
            WireFormat::OpenAiChat => self.route_chat(model).map(|routed| routed.provider),
        }
    }

    /// The provider for an OpenAI Chat request naming `model`, and whether
    /// it was forwarded. A listed name, or a dated snapshot
    /// (`<id>-YYYY-MM-DD`) of a model a catalog-priced provider lists, goes
    /// to that provider and is not forwarded. Any other valid name goes to
    /// the provider forwarding unlisted models, marked forwarded.
    #[must_use]
    pub fn route_chat(&self, model: &str) -> Option<Routed<'_>> {
        let listed = |index: usize| {
            self.others.get(index).map(|provider| Routed {
                provider,
                forwarded: false,
            })
        };
        if let Some(&index) = self.openai_chat.get(model) {
            return listed(index);
        }
        let snapshot = model_name::dated_base(model)
            .and_then(|base| self.openai_chat.get(base))
            .filter(|&&index| {
                self.others
                    .get(index)
                    .is_some_and(|p| !p.is_config_priced())
            });
        if let Some(&index) = snapshot {
            return listed(index);
        }
        let index = self.forward.filter(|_| is_exact_name(model))?;
        self.others.get(index).map(|provider| Routed {
            provider,
            forwarded: true,
        })
    }

    /// The provider that takes OpenAI Chat models no provider lists.
    #[must_use]
    pub fn forward(&self) -> Option<&Provider> {
        self.forward.and_then(|index| self.others.get(index))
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
        Provider::anthropic(upstream)
    } else {
        Err(ProvidersError::Invalid {
            slug: ANTHROPIC.to_owned(),
            problem: "the anthropic provider's format must be anthropic_messages",
        })
    }
}

/// Whether `model` is a name a provider could list: a model label as sent
/// (never cut), and not `invalid`. The same rule as
/// `RequestedModel::exact` and the configured model names.
fn is_exact_name(model: &str) -> bool {
    model != model_name::INVALID_MODEL_LABEL && model_name::exact_label(model) == model
}

/// The one provider forwarding unlisted models, if any. Refuses a second,
/// and one priced in its config with no `default_model` (nothing to price
/// or cap a forwarded model with). The config refuses both first.
fn forward_route(others: &[Provider]) -> Result<Option<usize>, ProvidersError> {
    let mut forward = None;
    for (index, provider) in others.iter().enumerate() {
        if provider.unlisted_models != UnlistedModels::Forward {
            continue;
        }
        let problem = if forward.is_some() {
            "only one provider may forward unlisted models"
        } else if provider.is_config_priced() && provider.default_model.is_none() {
            "forwarding unlisted models needs a catalog or a default_model"
        } else {
            forward = Some(index);
            continue;
        };
        return Err(ProvidersError::Invalid {
            slug: provider.slug.clone(),
            problem,
        });
    }
    Ok(forward)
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
        for model in provider.model_names() {
            match routes.insert(model.to_owned(), index) {
                Some(owner) if owner != index => {
                    return Err(invalid(provider, "a model belongs to another provider"));
                }
                _ => {}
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

    /// [`config`]'s Ollama, plus OpenAI on its catalog (as `openai-eu`) and
    /// a vLLM with no prices.
    fn with_openai() -> Config {
        let source = "[server]\nlisten_addr = \"127.0.0.1:0\"\n\
             [[providers]]\nslug = \"openai-eu\"\nformat = \"openai_chat\"\n\
             base_url = \"https://eu.api.openai.com/v1\"\napi_key_env = \"OPENAI_API_KEY\"\n\
             catalog = \"openai\"\n\
             [[providers]]\nslug = \"vllm\"\nformat = \"openai_chat\"\n\
             base_url = \"http://127.0.0.1:8000/v1\"\n";
        let mut config = Config::parse(source, |name| match name {
            ANTHROPIC_API_KEY_ENV => Some("sk-ant-test".to_string()),
            DATABASE_URL_ENV => Some("postgres://unused/garmr".to_string()),
            "OPENAI_API_KEY" => Some("sk-openai-test".to_string()),
            _ => None,
        })
        .unwrap();
        config.providers.extend(self::config().providers);
        config
    }

    #[test]
    fn catalog_models_route_to_the_provider_using_the_catalog() {
        // Arrange
        let config = with_openai();

        // Act
        let providers = Providers::from_config(&config.upstream, &config.providers).unwrap();

        // Assert
        for model in [
            "gpt-6-astra",
            "gpt-6-luna",
            "gpt-6-sol",
            "gpt-6.1-sol",
            "gpt-6.1-terra",
        ] {
            assert_eq!(
                slug(providers.route(WireFormat::OpenAiChat, model)),
                Some("openai-eu"),
                "{model}"
            );
        }
        assert_eq!(
            slug(providers.route(WireFormat::OpenAiChat, LLAMA)),
            Some("ollama")
        );
        assert!(
            providers
                .route(WireFormat::OpenAiChat, "gpt-5.6-sol")
                .is_none()
        );
    }

    #[test]
    fn every_provider_with_prices_has_a_catalog_under_its_own_slug() {
        // Arrange
        let config = with_openai();
        let providers = Providers::from_config(&config.upstream, &config.providers).unwrap();

        // Act
        let catalogs = providers.catalogs();

        // Assert
        let anthropic = catalogs.get(ANTHROPIC).unwrap();
        let openai = catalogs.get("openai-eu").unwrap();
        let ollama = catalogs.get("ollama").unwrap();
        assert_eq!(anthropic.format(), WireFormat::AnthropicMessages);
        assert_eq!(openai.provider(), "openai-eu");
        assert_eq!(openai.version(), "2026-11-07");
        assert_eq!(
            ollama.chat().unwrap().source(),
            crate::pricing::PriceSource::Configured
        );
        assert!(ollama.lists(LLAMA, time::macros::date!(2026 - 11 - 07)));
        assert!(catalogs.get("vllm").is_none(), "no prices, no catalog");
        assert!(providers.get("vllm").unwrap().prices().is_none());
    }

    #[test]
    fn a_catalog_model_also_listed_by_another_provider_is_refused() {
        // Arrange: the config would refuse this first.
        let config = with_openai();
        let openai = config.providers[0].clone();
        let twice = vec![
            openai.clone(),
            ProviderConfig {
                slug: "openai-us".to_owned(),
                ..openai.clone()
            },
        ];
        let wrong_format = vec![ProviderConfig {
            catalog: Some(ANTHROPIC.to_owned()),
            ..openai
        }];

        // Act
        let twice = Providers::from_config(&config.upstream, &twice)
            .err()
            .unwrap();
        let wrong_format = Providers::from_config(&config.upstream, &wrong_format)
            .err()
            .unwrap();

        // Assert
        assert_eq!(
            twice.to_string(),
            "provider openai-us: a model belongs to another provider"
        );
        assert_eq!(
            wrong_format.to_string(),
            "provider openai-eu: its catalog is for another wire format"
        );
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

#[cfg(test)]
#[path = "forward_tests.rs"]
mod forward_tests;
