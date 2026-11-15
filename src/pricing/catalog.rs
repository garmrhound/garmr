//! The price catalogs: parsing and validating `catalog/anthropic.toml` here,
//! and `catalog/openai.toml` and self-hosted prices in `pricing::chat`.
//!
//! Validation runs at startup (and in a unit test on each built-in file), so
//! a mistyped price stops the gateway instead of charging the wrong amount.

use serde::Deserialize;
use time::{Date, Month};

use super::chat::{ChatPrices, ConfiguredPrice};
use crate::{
    model_name::{self, NameMatch},
    money::Micros,
    provider::WireFormat,
};

/// The Anthropic catalog shipped in this release.
const BUILT_IN: &str = include_str!("../../catalog/anthropic.toml");
/// The OpenAI catalog shipped in this release.
const BUILT_IN_OPENAI: &str = include_str!("../../catalog/openai.toml");
/// The built-in catalogs by name (`catalog = "<name>"` in `[[providers]]`),
/// with the wire format their prices are for.
pub const BUILT_IN_CATALOGS: [(&str, WireFormat); 2] = [
    ("anthropic", WireFormat::AnthropicMessages),
    ("openai", WireFormat::OpenAiChat),
];
/// One million, as a multiplier in parts per million (1.0x).
pub(super) const ONE_X_PPM: i64 = 1_000_000;
/// Largest multiplier the catalog accepts (10x), to catch typos.
const MAX_MULTIPLIER_PPM: i64 = 10 * ONE_X_PPM;
/// Largest rate the catalog accepts ($1,000 per million tokens), to catch typos.
pub(super) const MAX_RATE: Micros = Micros::new(1_000 * 1_000_000);

/// Rates in micro-USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rates {
    pub input: Micros,
    pub output: Micros,
    pub cache_write_5m: Micros,
    pub cache_write_1h: Micros,
    pub cache_read: Micros,
}

/// Higher rates for prompts over a size threshold (Claude Haiku 5.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LongPrompt {
    /// Prompts with more tokens than this (input, cache reads and writes).
    pub above_tokens: u64,
    pub rates: Rates,
}

/// One model's prices from one date on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPrice {
    pub(super) name: String,
    /// Every ID the API may report for this model (alias and dated snapshot).
    pub(super) ids: Vec<String>,
    pub(super) effective_from: Date,
    pub(super) context_window: u64,
    pub(super) max_output: u64,
    pub(super) rates: Rates,
    pub long_prompt: Option<LongPrompt>,
    /// `inference_geo: "us"`; `None` if the model has no such option.
    pub(super) us_multiplier_ppm: Option<i64>,
    /// `speed: "fast"`; `None` if the model has no fast mode.
    pub(super) fast_multiplier_ppm: Option<i64>,
}

impl ModelPrice {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Every ID the API may report for this model.
    #[must_use]
    pub fn ids(&self) -> &[String] {
        &self.ids
    }

    #[must_use]
    pub fn effective_from(&self) -> Date {
        self.effective_from
    }

    #[must_use]
    pub fn context_window(&self) -> u64 {
        self.context_window
    }

    #[must_use]
    pub fn max_output(&self) -> u64 {
        self.max_output
    }

    /// The standard rates (below any long-prompt threshold).
    #[must_use]
    pub fn rates(&self) -> Rates {
        self.rates
    }

    /// The multiplier for `inference_geo: "us"`, in parts per million.
    #[must_use]
    pub fn us_multiplier_ppm(&self) -> Option<i64> {
        self.us_multiplier_ppm
    }

    /// The multiplier for `speed: "fast"`, in parts per million.
    #[must_use]
    pub fn fast_multiplier_ppm(&self) -> Option<i64> {
        self.fast_multiplier_ppm
    }

    /// The rates for a prompt of `prompt_tokens`: the long-prompt ones above
    /// the threshold, if the model has them.
    #[must_use]
    pub fn rates_for(&self, prompt_tokens: u64) -> Rates {
        self.long_prompt
            .filter(|long| prompt_tokens > long.above_tokens)
            .map_or(self.rates, |long| long.rates)
    }
}

/// A validated price catalog: one provider's prices, in its format's shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    /// The provider these prices are for, such as `anthropic`.
    pub(super) provider: String,
    pub(super) version: String,
    pub(super) prices: CatalogPrices,
}

/// A catalog's prices, in the shape of the format they price.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CatalogPrices {
    Anthropic(AnthropicPrices),
    OpenAiChat(ChatPrices),
}

/// Anthropic's prices: per-model rates, server tools and the batch tier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AnthropicPrices {
    /// Micro-USD per 1,000 web searches.
    pub(super) web_search_per_thousand: Micros,
    /// Micro-USD per 1,000 web fetches.
    pub(super) web_fetch_per_thousand: Micros,
    pub(super) batch_multiplier_ppm: i64,
    pub(super) models: Vec<ModelPrice>,
}

/// Why a catalog was rejected.
#[derive(Debug, thiserror::Error)]
pub enum CatalogError {
    #[error("price catalog is not valid TOML")]
    Toml(#[source] toml::de::Error),
    #[error("price catalog: {0}")]
    Invalid(&'static str),
    #[error("price catalog, model {model:?}: {problem}")]
    InvalidModel {
        model: String,
        problem: &'static str,
    },
}

impl Catalog {
    /// The version recorded with every charge priced from this catalog.
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// The provider these prices are for.
    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    /// The wire format these prices are for.
    #[must_use]
    pub fn format(&self) -> WireFormat {
        match self.prices {
            CatalogPrices::Anthropic(_) => WireFormat::AnthropicMessages,
            CatalogPrices::OpenAiChat(_) => WireFormat::OpenAiChat,
        }
    }

    /// The Anthropic catalog built into this release.
    ///
    /// # Errors
    ///
    /// Only if the shipped file is broken, which a unit test rules out.
    pub fn built_in() -> Result<Self, CatalogError> {
        Self::from_toml(BUILT_IN)
    }

    /// The built-in catalog called `name` (see [`BUILT_IN_CATALOGS`]).
    ///
    /// # Errors
    ///
    /// No built-in catalog has that name, or the shipped file is broken
    /// (which a unit test rules out).
    pub fn built_in_named(name: &str) -> Result<Self, CatalogError> {
        match name {
            "anthropic" => Self::from_toml(BUILT_IN),
            "openai" => Self::from_openai_chat_toml(BUILT_IN_OPENAI),
            _ => Err(CatalogError::Invalid("no built-in catalog has that name")),
        }
    }

    /// Parses and validates an Anthropic catalog.
    ///
    /// # Errors
    ///
    /// Malformed TOML, unknown fields, or any rule in the module docs.
    pub fn from_toml(text: &str) -> Result<Self, CatalogError> {
        let raw: RawCatalog = toml::from_str(text).map_err(CatalogError::Toml)?;
        let catalog = raw.validate()?;
        catalog.check_unique_ids()?;
        Ok(catalog)
    }

    /// Parses and validates an OpenAI Chat catalog, such as
    /// `catalog/openai.toml`. Every rate must be above $0.
    ///
    /// # Errors
    ///
    /// Malformed TOML, unknown fields, or any rule in `pricing::chat`.
    pub fn from_openai_chat_toml(text: &str) -> Result<Self, CatalogError> {
        let (provider, version, prices) = ChatPrices::from_toml(text)?;
        Ok(Self {
            provider,
            version,
            prices: CatalogPrices::OpenAiChat(prices),
        })
    }

    /// A self-hosted OpenAI Chat provider's prices, from its config:
    /// `models` by name, matched by `names` (exactly, or as Ollama resolves
    /// names), and `default_model` for every other name. Rates may be $0.
    ///
    /// # Errors
    ///
    /// A bad provider or model name, a rate above $1,000 or below $0, bad
    /// limits, or neither models nor a default.
    pub fn configured(
        provider: &str,
        models: impl IntoIterator<Item = (String, ConfiguredPrice)>,
        default_model: Option<ConfiguredPrice>,
        names: NameMatch,
    ) -> Result<Self, CatalogError> {
        let version = ChatPrices::configured_version();
        check_header(provider, &version)?;
        Ok(Self {
            provider: provider.to_owned(),
            version,
            prices: CatalogPrices::OpenAiChat(ChatPrices::configured(
                models,
                default_model,
                names,
            )?),
        })
    }

    /// The OpenAI Chat prices, if this is an OpenAI Chat catalog.
    #[must_use]
    pub fn chat(&self) -> Option<&ChatPrices> {
        match &self.prices {
            CatalogPrices::OpenAiChat(prices) => Some(prices),
            CatalogPrices::Anthropic(_) => None,
        }
    }

    /// This catalog's prices for the provider `slug`, which uses it: books,
    /// overrides and the ledger are keyed by the provider, not the file.
    #[must_use]
    pub fn for_provider(self, slug: &str) -> Self {
        Self {
            provider: slug.to_owned(),
            ..self
        }
    }

    /// The Anthropic entry for `model_id` in force on `day`: the latest one
    /// whose `effective_from` is not after `day`. `None` in another format's
    /// catalog.
    #[must_use]
    pub fn model(&self, model_id: &str, day: Date) -> Option<&ModelPrice> {
        self.anthropic_models()
            .iter()
            .filter(|model| {
                model.effective_from <= day && model.ids.iter().any(|id| id == model_id)
            })
            .max_by_key(|model| model.effective_from)
    }

    /// Whether this catalog can price `model_id` on `day`: it lists the
    /// model, or (for self-hosted prices) has a default for every model.
    ///
    /// A `default_model` makes every name listed, so the org's
    /// `on_unpriced_model = "block"` never applies to such a provider: the
    /// default prices whatever it is sent (and, on a forwarding provider,
    /// whatever is forwarded to it).
    #[must_use]
    pub fn lists(&self, model_id: &str, day: Date) -> bool {
        match &self.prices {
            CatalogPrices::Anthropic(_) => self.model(model_id, day).is_some(),
            CatalogPrices::OpenAiChat(prices) => prices.model(model_id, day).is_some(),
        }
    }

    /// Every Anthropic entry in force on `day`, one per model (by first
    /// ID). Empty in another format's catalog.
    pub fn models_on(&self, day: Date) -> impl Iterator<Item = &ModelPrice> {
        self.anthropic_models().iter().filter(move |candidate| {
            self.model(&candidate.ids[0], day)
                .is_some_and(|in_force| std::ptr::eq(in_force, *candidate))
        })
    }

    /// The human-readable name of `model_id` in an Anthropic catalog, from
    /// its latest entry; `None` in another format's catalog or for an ID it
    /// doesn't list. For `GET /v1/models`.
    #[must_use]
    pub fn display_name(&self, model_id: &str) -> Option<&str> {
        self.anthropic_models()
            .iter()
            .filter(|model| model.ids.iter().any(|id| id == model_id))
            .max_by_key(|model| model.effective_from)
            .map(ModelPrice::name)
    }

    /// Every model ID this catalog lists, in any format, for routing.
    pub fn model_ids(&self) -> Vec<&str> {
        match &self.prices {
            CatalogPrices::Anthropic(prices) => prices
                .models
                .iter()
                .flat_map(|model| model.ids.iter().map(String::as_str))
                .collect(),
            CatalogPrices::OpenAiChat(prices) => prices.model_ids().collect(),
        }
    }

    fn anthropic_models(&self) -> &[ModelPrice] {
        match &self.prices {
            CatalogPrices::Anthropic(prices) => &prices.models,
            CatalogPrices::OpenAiChat(_) => &[],
        }
    }

    fn check_unique_ids(&self) -> Result<(), CatalogError> {
        let mut seen = std::collections::HashSet::new();
        for model in self.anthropic_models() {
            for id in &model.ids {
                if !seen.insert((id.as_str(), model.effective_from)) {
                    return Err(invalid(model, "an ID is listed twice for the same date"));
                }
            }
        }
        Ok(())
    }
}

/// The catalog's header: who it prices, and its version.
pub(super) fn check_header(provider: &str, version: &str) -> Result<(), CatalogError> {
    if version.trim().is_empty() {
        return Err(CatalogError::Invalid("version is empty"));
    }
    if !crate::provider::is_valid(provider) {
        return Err(CatalogError::Invalid(
            "provider is not a valid provider name",
        ));
    }
    Ok(())
}

fn invalid(model: &ModelPrice, problem: &'static str) -> CatalogError {
    CatalogError::InvalidModel {
        model: model.name.clone(),
        problem,
    }
}

// --- the file format ---

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCatalog {
    provider: String,
    version: String,
    web_search_per_thousand: String,
    web_fetch_per_thousand: String,
    batch_multiplier: String,
    models: Vec<RawModel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModel {
    name: String,
    ids: Vec<String>,
    effective_from: toml::value::Datetime,
    context_window: u64,
    max_output: u64,
    #[serde(flatten)]
    rates: RawRates,
    long_prompt: Option<RawLongPrompt>,
    us_multiplier: Option<String>,
    fast_multiplier: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRates {
    input: String,
    output: String,
    cache_write_5m: String,
    cache_write_1h: String,
    cache_read: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLongPrompt {
    above_tokens: u64,
    #[serde(flatten)]
    rates: RawRates,
}

impl RawCatalog {
    fn validate(self) -> Result<Catalog, CatalogError> {
        check_header(&self.provider, &self.version)?;
        let per_search = |text: &str| {
            Micros::parse_usd(text)
                .map_err(|_| CatalogError::Invalid("server tool price is invalid"))
        };
        let batch_multiplier_ppm = parse_ppm(&self.batch_multiplier)
            .filter(|ppm| (1..=ONE_X_PPM).contains(ppm))
            .ok_or(CatalogError::Invalid(
                "batch_multiplier must be above 0 and at most 1",
            ))?;
        if self.models.is_empty() {
            return Err(CatalogError::Invalid("no models"));
        }
        let prices = AnthropicPrices {
            web_search_per_thousand: per_search(&self.web_search_per_thousand)?,
            web_fetch_per_thousand: per_search(&self.web_fetch_per_thousand)?,
            batch_multiplier_ppm,
            models: self
                .models
                .into_iter()
                .map(RawModel::validate)
                .collect::<Result<_, _>>()?,
        };
        Ok(Catalog {
            version: self.version,
            provider: self.provider,
            prices: CatalogPrices::Anthropic(prices),
        })
    }
}

impl RawModel {
    fn validate(self) -> Result<ModelPrice, CatalogError> {
        let fail = |problem| CatalogError::InvalidModel {
            model: self.name.clone(),
            problem,
        };
        if self.ids.is_empty() || self.ids.iter().any(|id| model_name::exact_label(id) != *id) {
            return Err(fail("ids must be non-empty model names"));
        }
        if self.context_window == 0 || self.max_output == 0 || self.max_output > self.context_window
        {
            return Err(fail(
                "limits must be above 0, with max_output within the context window",
            ));
        }
        let effective_from = date_only(&self.effective_from)
            .ok_or_else(|| fail("effective_from must be a plain date, such as 2026-11-05"))?;
        let rates = self.rates.validate().map_err(fail)?;
        let long_prompt = self
            .long_prompt
            .map(|long| long.validate(&rates, self.context_window))
            .transpose()
            .map_err(fail)?;
        let multiplier = |text: Option<&String>| {
            text.map(|text| {
                parse_ppm(text)
                    .filter(|ppm| (ONE_X_PPM..=MAX_MULTIPLIER_PPM).contains(ppm))
                    .ok_or_else(|| fail("us and fast multipliers must be from 1 to 10"))
            })
            .transpose()
        };
        Ok(ModelPrice {
            us_multiplier_ppm: multiplier(self.us_multiplier.as_ref())?,
            fast_multiplier_ppm: multiplier(self.fast_multiplier.as_ref())?,
            name: self.name,
            ids: self.ids,
            effective_from,
            context_window: self.context_window,
            max_output: self.max_output,
            rates,
            long_prompt,
        })
    }
}

impl RawRates {
    fn validate(&self) -> Result<Rates, &'static str> {
        let rate = |text: &str| {
            Micros::parse_usd(text)
                .ok()
                .filter(|rate| *rate > Micros::ZERO && *rate <= MAX_RATE)
                .ok_or("every rate must be above $0 and at most $1,000, with at most 6 decimals")
        };
        let rates = Rates {
            input: rate(&self.input)?,
            output: rate(&self.output)?,
            cache_write_5m: rate(&self.cache_write_5m)?,
            cache_write_1h: rate(&self.cache_write_1h)?,
            cache_read: rate(&self.cache_read)?,
        };
        let ordered = rates.cache_read <= rates.input
            && rates.input <= rates.cache_write_5m
            && rates.cache_write_5m <= rates.cache_write_1h;
        if !ordered {
            return Err("rates must order cache_read <= input <= cache_write_5m <= cache_write_1h");
        }
        Ok(rates)
    }
}

impl RawLongPrompt {
    fn validate(&self, base: &Rates, context_window: u64) -> Result<LongPrompt, &'static str> {
        if self.above_tokens == 0 || self.above_tokens >= context_window {
            return Err("long_prompt.above_tokens must be inside the context window");
        }
        let rates = self.rates.validate()?;
        let not_cheaper = rates.input >= base.input
            && rates.output >= base.output
            && rates.cache_write_5m >= base.cache_write_5m
            && rates.cache_write_1h >= base.cache_write_1h
            && rates.cache_read >= base.cache_read;
        if !not_cheaper {
            return Err("long_prompt rates must not be cheaper than the base rates");
        }
        Ok(LongPrompt {
            above_tokens: self.above_tokens,
            rates,
        })
    }
}

/// A multiplier such as "1.1", in parts per million.
pub(super) fn parse_ppm(text: &str) -> Option<i64> {
    Micros::parse_usd(text).ok().map(Micros::get)
}

/// A TOML date with no time or offset.
pub(super) fn date_only(value: &toml::value::Datetime) -> Option<Date> {
    if value.time.is_some() || value.offset.is_some() {
        return None;
    }
    let date = value.date?;
    let month = Month::try_from(date.month).ok()?;
    Date::from_calendar_date(i32::from(date.year), month, date.day).ok()
}

#[cfg(test)]
#[path = "catalog_tests.rs"]
mod tests;
