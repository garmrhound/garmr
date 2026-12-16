//! [`Providers`]: every configured provider, found by slug or by model.
//!
//! Anthropic, when configured (from its `[[providers]]` entry, the deprecated
//! `[upstream]` or just its key), takes every Anthropic Messages request,
//! whatever the model, as it always has: an unpriced model follows
//! `on_unpriced_model`.
//! Without it, no Anthropic Messages request routes.
//! OpenAI Chat requests route by exact model name to the one provider that
//! lists it, in its config or its catalog; under the `ollama` quirk, also by
//! any name Ollama resolves to a listed model ([`NameMatch::Ollama`]), so a
//! client can't reach a listed model under a name priced at the default. A
//! valid name no provider lists goes to the one provider with
//! `unlisted_models = "forward"`, if any, and is a 404 otherwise: there is
//! no other fallback. A Claude-looking name is just another unlisted name
//! here (`/v1/messages` serves Claude).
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
    config::{AliasConfig, ModelConfig, ProviderConfig, UpstreamConfig},
    model_name::{self, NameMatch},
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
    /// Shared per-provider tokens-per-minute ceiling (milestone 5b slice 1).
    tokens_per_minute: Option<u64>,
    upstream: Upstream,
}

impl Provider {
    /// Anthropic at `upstream`. Its models and prices come from the built-in
    /// catalog. Only [`Providers`] builds providers, after its checks.
    fn anthropic(
        upstream: Upstream,
        tokens_per_minute: Option<u64>,
    ) -> Result<Self, ProvidersError> {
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
            tokens_per_minute,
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
            tokens_per_minute: config.tokens_per_minute,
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

    /// A model listed for this provider in the config: by exact name, or
    /// under the `ollama` quirk by any name Ollama resolves to it.
    #[must_use]
    pub fn model(&self, name: &str) -> Option<&ModelConfig> {
        self.models.get(name).or_else(|| {
            let names = self.quirks.name_match();
            if names == NameMatch::Exact {
                return None;
            }
            let key = names.key(name);
            self.models
                .iter()
                .find(|(listed, _)| names.key(listed) == key)
                .map(|(_, model)| model)
        })
    }

    /// Whether a forwarding config-priced provider's `default_model` is
    /// cheaper on input or output than a model it lists: a misspelling of
    /// that model (one its server still resolves) would be charged the
    /// default. `main` warns about it at startup.
    #[must_use]
    pub fn default_undercuts_listed(&self) -> bool {
        self.unlisted_models == UnlistedModels::Forward
            && self.is_config_priced()
            && undercuts(&self.models, self.default_model.as_ref())
    }

    /// Whether its prices come from its config (`[providers.models]`,
    /// `default_model`), not a built-in catalog: a self-hosted server,
    /// whose output cap Garmr enforces by rewriting the body.
    #[must_use]
    pub fn is_config_priced(&self) -> bool {
        self.catalog.is_none()
    }

    /// The configured maximum output of `model`: the listed model's
    /// `max_output_tokens` (matched as [`Provider::model`] does), else
    /// `default_model`'s. `None` when neither covers it (and always for a
    /// catalog provider such as `anthropic`). The same limit the estimate
    /// clamps to for a configured model.
    #[must_use]
    pub fn max_output(&self, model: Option<&str>) -> Option<u64> {
        model
            .and_then(|name| self.model(name))
            .or(self.default_model.as_ref())
            .map(|model| model.max_output_tokens)
    }

    /// Whether a non-2xx answer's body goes back to the client as sent. A
    /// hosted (catalog-priced) provider's errors are written for API
    /// clients, and their codes and messages help them retry or fix a
    /// request; a self-hosted server's may carry hostnames, paths or stack
    /// traces, so the gateway sends a static body instead.
    #[must_use]
    pub fn passes_upstream_error_bodies(&self) -> bool {
        !self.is_config_priced()
    }

    #[must_use]
    pub fn upstream(&self) -> &Upstream {
        &self.upstream
    }

    /// Shared per-provider tokens-per-minute ceiling, if configured.
    #[must_use]
    pub fn tokens_per_minute(&self) -> Option<u64> {
        self.tokens_per_minute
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
    /// An `[aliases]` entry the catalogs refuse. `alias` is a name the
    /// config has already checked holds only model-name characters.
    #[error("[aliases] {alias}: {problem}")]
    Alias {
        alias: String,
        problem: &'static str,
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
        config.quirks.name_match(),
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

/// One target of a model alias: the provider to try and the model to ask
/// it for, exactly as that provider lists it.
#[derive(Clone, Copy)]
pub struct Candidate<'a> {
    pub provider: &'a Provider,
    pub model: &'a str,
}

/// Every provider the gateway can send to.
pub struct Providers {
    anthropic: Option<Provider>,
    others: Vec<Provider>,
    /// OpenAI Chat model name → index in `others`.
    openai_chat: HashMap<String, usize>,
    /// [`NameMatch::Ollama`] key of each model an `ollama`-quirk provider
    /// lists → index in `others`.
    ollama: HashMap<String, usize>,
    /// The index in `others` of the provider that takes unlisted models.
    forward: Option<usize>,
    /// `[aliases]`: each name's targets, in order, as (index in `others`,
    /// model).
    aliases: BTreeMap<String, Vec<(usize, String)>>,
    /// Whether any configured provider has a `tokens_per_minute` ceiling.
    has_rate_limits: bool,
}

impl Providers {
    /// Anthropic at `upstream`, the only provider.
    ///
    /// # Errors
    /// `upstream` isn't in the Anthropic Messages format.
    pub fn anthropic_only(upstream: Upstream) -> Result<Self, ProvidersError> {
        Ok(Self {
            anthropic: Some(anthropic_provider(upstream, None)?),
            others: Vec::new(),
            openai_chat: HashMap::new(),
            ollama: HashMap::new(),
            forward: None,
            aliases: BTreeMap::new(),
            has_rate_limits: false,
        })
    }

    /// Whether any configured provider has a `tokens_per_minute` ceiling.
    #[must_use]
    pub fn has_rate_limits(&self) -> bool {
        self.has_rate_limits
    }

    /// Every provider's base prices, for the price books.
    #[must_use]
    pub fn catalogs(&self) -> Catalogs {
        Catalogs::new(self.iter().filter_map(|provider| provider.prices.clone()))
    }

    /// Anthropic at `anthropic` (if configured), plus `others`, each with
    /// its own client.
    ///
    /// # Errors
    /// A provider's client or prices can't be built, Anthropic's upstream
    /// isn't in its format, or the others break a rule the config checks
    /// first: a bad or repeated slug, a second Anthropic Messages provider,
    /// an OpenAI Chat model (configured or in a catalog) listed twice, or a
    /// second provider forwarding unlisted models, or one that would forward
    /// them with no price or cap for them.
    pub fn from_config(
        anthropic: Option<&UpstreamConfig>,
        others: &[ProviderConfig],
    ) -> Result<Self, ProvidersError> {
        let anthropic = anthropic
            .map(|config| {
                let upstream =
                    Upstream::new(config).map_err(|source| ProvidersError::Upstream {
                        slug: ANTHROPIC.to_owned(),
                        source,
                    })?;
                anthropic_provider(upstream, config.tokens_per_minute)
            })
            .transpose()?;
        let others = others
            .iter()
            .map(Provider::new)
            .collect::<Result<Vec<_>, _>>()?;
        let openai_chat = openai_chat_routes(&others)?;
        let ollama = ollama_routes(&others)?;
        let forward = forward_route(&others)?;
        let has_rate_limits = anthropic
            .as_ref()
            .is_some_and(|p| p.tokens_per_minute().is_some())
            || others.iter().any(|p| p.tokens_per_minute().is_some());
        Ok(Self {
            anthropic,
            others,
            openai_chat,
            ollama,
            forward,
            aliases: BTreeMap::new(),
            has_rate_limits,
        })
    }

    /// These providers serving `aliases` too (the config's `[aliases]`,
    /// already checked there for shape and slugs).
    ///
    /// # Errors
    /// An alias reuses a name a provider lists (a client could no longer
    /// tell which it reaches), or a target's model is not one its provider
    /// lists: exactly, as a dated snapshot of a catalog model, or as a name
    /// an `ollama` provider's server resolves to a listed model. A model
    /// that would only be forwarded is refused too: nothing prices it, and
    /// an alias is a promise of the operator's choice of provider and
    /// price.
    pub fn with_aliases(mut self, aliases: &[AliasConfig]) -> Result<Self, ProvidersError> {
        let mut resolved = BTreeMap::new();
        for alias in aliases {
            let fail = |problem| ProvidersError::Alias {
                alias: alias.name.clone(),
                problem,
            };
            if self
                .route_chat(&alias.name)
                .is_some_and(|routed| !routed.forwarded)
            {
                return Err(fail("an alias can't reuse a name a provider lists"));
            }
            let mut targets = Vec::with_capacity(alias.targets.len());
            for target in &alias.targets {
                let index = self
                    .route_chat(&target.model)
                    .filter(|routed| !routed.forwarded && routed.provider.slug == target.provider)
                    .and_then(|_| self.others.iter().position(|p| p.slug == target.provider))
                    .ok_or_else(|| fail("a target's model is not one its provider lists"))?;
                targets.push((index, target.model.clone()));
            }
            resolved.insert(alias.name.clone(), targets);
        }
        self.aliases = resolved;
        Ok(self)
    }

    /// The targets of the alias `name`, in the order to try them, or `None`
    /// when `name` is no alias. Check this before [`Self::route_chat`]: an
    /// alias never shadows a listed name (refused at load), but it does
    /// take precedence over forwarding.
    #[must_use]
    pub fn alias(&self, name: &str) -> Option<Vec<Candidate<'_>>> {
        self.alias_entry(name).map(|(_, targets)| targets)
    }

    /// [`Self::alias`], with the alias's own name as the registry holds it,
    /// so a caller can keep it for as long as the registry lives.
    #[must_use]
    pub fn alias_entry(&self, name: &str) -> Option<(&str, Vec<Candidate<'_>>)> {
        let (name, targets) = self.aliases.get_key_value(name)?;
        let targets = targets
            .iter()
            .map(|(index, model)| {
                self.others.get(*index).map(|provider| Candidate {
                    provider,
                    model: model.as_str(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some((name.as_str(), targets))
    }

    /// Every alias name, sorted.
    pub fn alias_names(&self) -> impl Iterator<Item = &str> {
        self.aliases.keys().map(String::as_str)
    }

    /// The provider behind `/v1/messages`, if configured.
    #[must_use]
    pub fn anthropic(&self) -> Option<&Provider> {
        self.anthropic.as_ref()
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
            WireFormat::AnthropicMessages => self.anthropic.as_ref(),
            WireFormat::OpenAiChat => self.route_chat(model).map(|routed| routed.provider),
        }
    }

    /// The provider for an OpenAI Chat request naming `model`, and whether
    /// it was forwarded. A listed name, a dated snapshot (`<id>-YYYY-MM-DD`)
    /// of a model a catalog-priced provider lists, or a name an `ollama`
    /// provider's server resolves to a model it lists goes to that provider
    /// and is not forwarded, in that order. Any other valid name goes to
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
        if !is_exact_name(model) {
            return None;
        }
        if let Some(&index) = self.ollama.get(NameMatch::Ollama.key(model).as_ref()) {
            return listed(index);
        }
        let index = self.forward?;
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
        self.anthropic.iter().chain(&self.others)
    }
}

/// Anthropic at `upstream`, which must speak Anthropic Messages: otherwise
/// `/v1/messages` would be sent to another format's endpoint.
fn anthropic_provider(
    upstream: Upstream,
    tokens_per_minute: Option<u64>,
) -> Result<Provider, ProvidersError> {
    if upstream.format() == WireFormat::AnthropicMessages {
        Provider::anthropic(upstream, tokens_per_minute)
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

/// Whether `default` is cheaper on input or output than any of `models`.
fn undercuts(models: &BTreeMap<String, ModelConfig>, default: Option<&ModelConfig>) -> bool {
    default.is_some_and(|default| {
        models.values().any(|model| {
            default.input_usd_per_mtok < model.input_usd_per_mtok
                || default.output_usd_per_mtok < model.output_usd_per_mtok
        })
    })
}

/// The [`NameMatch::Ollama`] key of every model an `ollama`-quirk provider
/// lists, refusing a key two such providers list (a request could name
/// either). One provider listing two names for a model is refused by its
/// prices first.
fn ollama_routes(others: &[Provider]) -> Result<HashMap<String, usize>, ProvidersError> {
    let mut routes = HashMap::new();
    for (index, provider) in others.iter().enumerate() {
        if provider.quirks.name_match() != NameMatch::Ollama {
            continue;
        }
        for model in provider.models.keys() {
            let key = NameMatch::Ollama.key(model).into_owned();
            match routes.insert(key, index) {
                Some(owner) if owner != index => {
                    return Err(ProvidersError::Invalid {
                        slug: provider.slug.clone(),
                        problem: "a model belongs to another provider",
                    });
                }
                _ => {}
            }
        }
    }
    Ok(routes)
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
#[path = "registry_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "forward_tests.rs"]
mod forward_tests;

#[cfg(test)]
#[path = "ollama_tests.rs"]
mod ollama_tests;

#[cfg(test)]
#[path = "alias_tests.rs"]
mod alias_tests;
