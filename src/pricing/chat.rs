//! OpenAI Chat Completions prices: the hosted catalog
//! (`catalog/openai.toml`) and self-hosted prices from config.
//!
//! Rules:
//! - Settlement prices the reported model and `service_tier`. Each tier is
//!   marked as one a Chat Completions request can get or not (`ultrafast`
//!   is Responses-only). A tier the model lists is priced at its own rates,
//!   reachable or not. A missing or unknown tier is priced at the dearest
//!   tier Chat Completions can reach; a named tier the model doesn't list,
//!   at its dearest listed tier (each rate the highest any of them has).
//!   Both are flagged ([`PriceNotes::assumed_service_tier`]): never $0,
//!   never the cheapest tier.
//! - Long context: once a request's input (uncached, cached and written) is
//!   above the model's threshold, the whole request is at its tier's
//!   long-context rates.
//! - `output_tokens` is `completion_tokens`, which already includes
//!   reasoning: reasoning is never counted again.
//! - A non-zero audio count is [`Unpriced::AudioTokens`].
//! - A hosted catalog's rates are above $0 and order `cached_input <= input
//!   <= cache_write`. Without a `cache_write`, writes cost the input rate.
//! - Self-hosted rates come from config and may be an explicit $0. They are
//!   one price whatever the tier, with cached and written input at the
//!   input rate and no long-context rates. A response model the provider
//!   lists is priced as itself. One it doesn't list takes the provider's
//!   default, unless that could under-charge: if the request named a
//!   different listed model, it is priced at the dearer of that model's
//!   rates and the default's and flagged ([`PriceNotes::assumed_model`]);
//!   if the requested model isn't known and the provider lists models, it
//!   is [`Unpriced::UnknownModel`]. With no default it is unknown. When the
//!   applied rates are $0, the charge is marked
//!   [`PriceNotes::configured_free`].
//! - A hosted catalog prices a dated snapshot, `<listed id>-YYYY-MM-DD`
//!   (a real date), as the listed model, in the estimate, the reservation
//!   and settlement. Configured prices match exact names only.
//! - An override's discount applies; an override with rates is left out
//!   whole, discount included (the rate columns are Anthropic-shaped).
//! - The reservation uses the model's dearest reachable tier, its
//!   long-context rates near or past the threshold, and the dearest
//!   input-side rate for every input token. A model the book can't price
//!   reserves at the dearest reachable rates of every model, without
//!   overrides.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
};

use serde::Deserialize;
use time::{Date, UtcDateTime};

use super::{
    Estimate, Limits, PriceBook, PriceNotes, Priced, Rates, Unpriced,
    catalog::{CatalogError, MAX_RATE, check_header, date_only},
    cost::{self, Tokens},
    near_threshold,
};
use crate::{
    model_name,
    money::Micros,
    usage::{Dimension, OpenAiServiceTier, OpenAiUsage, Usage},
};

/// The version recorded for prices that come from config.
const CONFIGURED_VERSION: &str = "config";

/// One tier's rates for an OpenAI Chat model, in micro-USD per million
/// tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatRates {
    pub input: Micros,
    pub cached_input: Micros,
    /// 30-minute cache writes; `None` charges them at `input`.
    pub cache_write: Option<Micros>,
    pub output: Micros,
}

impl ChatRates {
    /// The rate a cache write costs.
    fn write(&self) -> Micros {
        self.cache_write.unwrap_or(self.input)
    }

    /// The higher of each rate.
    fn max(self, other: Self) -> Self {
        Self {
            input: self.input.max(other.input),
            cached_input: self.cached_input.max(other.cached_input),
            cache_write: Some(self.write().max(other.write())),
            output: self.output.max(other.output),
        }
    }

    /// The dearest input-side rate, for input whose kind isn't known yet.
    fn dearest_input(&self) -> Micros {
        self.input.max(self.cached_input).max(self.write())
    }

    /// As the cost formula's rates: cache writes in the 5-minute slot (the
    /// one [`Usage::cache_writes`] fills for this format).
    fn as_rates(self) -> Rates {
        Rates {
            input: self.input,
            output: self.output,
            cache_write_5m: self.write(),
            cache_write_1h: self.write(),
            cache_read: self.cached_input,
        }
    }

    fn not_cheaper_than(&self, base: &Self) -> bool {
        self.input >= base.input
            && self.cached_input >= base.cached_input
            && self.write() >= base.write()
            && self.output >= base.output
    }
}

/// A tier's rates, and its long-context ones if the model has them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChatTier {
    pub rates: ChatRates,
    pub long_context: Option<ChatRates>,
    /// Whether a Chat Completions request can get this tier. `ultrafast`
    /// can't (it is a Responses API tier); it is listed only so that a
    /// response reporting it is priced exactly.
    pub chat_completions: bool,
}

impl ChatTier {
    /// The higher of each rate, short and long; reachable if either is.
    fn max(self, other: Self) -> Self {
        let long_context = match (self.long_context, other.long_context) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (one, None) | (None, one) => one,
        };
        Self {
            rates: self.rates.max(other.rates),
            long_context,
            chat_completions: self.chat_completions || other.chat_completions,
        }
    }

    /// The rates for a request of `prompt` input tokens on a model whose
    /// long context starts above `above`.
    fn rates_for(&self, prompt: u64, above: Option<u64>) -> ChatRates {
        match (above, self.long_context) {
            (Some(above), Some(long)) if prompt > above => long,
            _ => self.rates,
        }
    }
}

/// One OpenAI Chat model's prices from one date on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatModel {
    name: String,
    /// Every ID a response may report for this model.
    ids: Vec<String>,
    effective_from: Date,
    context_window: u64,
    max_output: u64,
    /// Long-context rates apply above this many input tokens.
    long_context_above: Option<u64>,
    /// At least `default`, validated.
    tiers: BTreeMap<OpenAiServiceTier, ChatTier>,
}

impl ChatModel {
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn tier(&self, tier: OpenAiServiceTier) -> Option<&ChatTier> {
        self.tiers.get(&tier)
    }

    #[must_use]
    pub fn long_context_above(&self) -> Option<u64> {
        self.long_context_above
    }

    /// Each rate at the highest any listed tier has.
    fn dearest_tier(&self) -> Option<ChatTier> {
        self.tiers.values().copied().reduce(ChatTier::max)
    }

    /// Each rate at the highest any tier a Chat Completions request can
    /// get has. The default tier is always one, validated.
    fn dearest_reachable_tier(&self) -> Option<ChatTier> {
        self.tiers
            .values()
            .copied()
            .filter(|tier| tier.chat_completions)
            .reduce(ChatTier::max)
    }

    /// The reported tier's rates, exactly, if the model lists it (even one
    /// Chat Completions can't request). Otherwise, with `true` for "assumed":
    /// a named tier the model doesn't list is its dearest listed tier, and a
    /// missing or unknown one its dearest reachable tier.
    fn tier_for(&self, reported: Option<OpenAiServiceTier>) -> Option<(ChatTier, bool)> {
        match reported {
            None | Some(OpenAiServiceTier::Unknown) => {
                self.dearest_reachable_tier().map(|tier| (tier, true))
            }
            Some(named) => match self.tiers.get(&named) {
                Some(tier) => Some((*tier, false)),
                None => self.dearest_tier().map(|tier| (tier, true)),
            },
        }
    }

    /// This model with each rate and limit at the higher of its own and
    /// `other`'s, tier by tier (configured models have only `default`).
    fn dearer(&self, other: &Self) -> Self {
        let tiers = self
            .tiers
            .iter()
            .map(|(name, tier)| {
                let theirs = other.tiers.get(name).copied().unwrap_or(*tier);
                (*name, tier.max(theirs))
            })
            .collect();
        Self {
            context_window: self.context_window.max(other.context_window),
            max_output: self.max_output.max(other.max_output),
            tiers,
            ..self.clone()
        }
    }

    /// Whether an override for `model` applies to a request for `id` here.
    fn covers(&self, id: &str, model: &str) -> bool {
        model == id || self.ids.iter().any(|known| known == model)
    }

    fn limits(&self) -> Limits {
        Limits {
            context_window: self.context_window,
            max_output: self.max_output,
        }
    }
}

/// Where a book's OpenAI Chat prices come from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PriceSource {
    /// A built-in catalog: every rate above $0, by tier.
    Hosted,
    /// `[providers.models]` and `default_model`: any rate, one tier.
    Configured,
}

/// A self-hosted model's price, from config. A rate may be $0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfiguredPrice {
    pub input: Micros,
    pub output: Micros,
    pub context_window: u64,
    pub max_output: u64,
}

/// OpenAI Chat prices: a hosted catalog, or a self-hosted provider's config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatPrices {
    source: PriceSource,
    models: Vec<ChatModel>,
    /// Prices every model `models` doesn't list (self-hosted only).
    default_model: Option<ChatModel>,
}

impl ChatPrices {
    #[must_use]
    pub fn source(&self) -> PriceSource {
        self.source
    }

    /// The provider, version and prices in an OpenAI Chat catalog file.
    pub(super) fn from_toml(text: &str) -> Result<(String, String, Self), CatalogError> {
        let raw: RawChatCatalog = toml::from_str(text).map_err(CatalogError::Toml)?;
        check_header(&raw.provider, &raw.version)?;
        if raw.models.is_empty() {
            return Err(CatalogError::Invalid("no models"));
        }
        let models = raw
            .models
            .into_iter()
            .map(RawChatModel::validate)
            .collect::<Result<Vec<_>, _>>()?;
        let prices = Self {
            source: PriceSource::Hosted,
            models,
            default_model: None,
        };
        prices.check_unique_ids()?;
        Ok((raw.provider, raw.version, prices))
    }

    /// Self-hosted prices: `models` by exact name, and `default_model` for
    /// every other name.
    pub(super) fn configured(
        models: impl IntoIterator<Item = (String, ConfiguredPrice)>,
        default_model: Option<ConfiguredPrice>,
    ) -> Result<Self, CatalogError> {
        let models = models
            .into_iter()
            .map(|(name, price)| configured_model(name, price))
            .collect::<Result<Vec<_>, _>>()?;
        let default_model = default_model
            .map(|price| configured_model(String::new(), price))
            .transpose()?;
        if models.is_empty() && default_model.is_none() {
            return Err(CatalogError::Invalid("no models and no default_model"));
        }
        let prices = Self {
            source: PriceSource::Configured,
            models,
            default_model,
        };
        prices.check_unique_ids()?;
        Ok(prices)
    }

    /// The version recorded with charges from configured prices.
    pub(super) fn configured_version() -> String {
        CONFIGURED_VERSION.to_owned()
    }

    /// The entry for `model_id` in force on `day`, else the default model.
    #[must_use]
    pub fn model(&self, model_id: &str, day: Date) -> Option<&ChatModel> {
        self.listed(model_id, day).or(self.default_model.as_ref())
    }

    /// The listed entry for `model_id` in force on `day`, never the default.
    /// In a hosted catalog a dated snapshot (`<id>-YYYY-MM-DD`) is its
    /// listed base model: providers bill snapshots at the base's price.
    fn listed(&self, model_id: &str, day: Date) -> Option<&ChatModel> {
        let exact = |name: &str| {
            self.models
                .iter()
                .filter(|model| {
                    model.effective_from <= day && model.ids.iter().any(|id| id == name)
                })
                .max_by_key(|model| model.effective_from)
        };
        exact(model_id).or_else(|| match self.source {
            PriceSource::Hosted => model_name::dated_base(model_id).and_then(exact),
            PriceSource::Configured => None,
        })
    }

    /// The model to price a response reporting `response`, for a request
    /// naming `requested` (`None` if unknown), with `true` if it was
    /// assumed. A listed response model is itself. Otherwise the default
    /// applies, unless that could under-charge: if the request named a
    /// different listed model, the dearer of its rates and the default's;
    /// if the request isn't known and the book lists models, `None`.
    fn model_for_response(
        &self,
        requested: Option<&str>,
        response: &str,
        day: Date,
    ) -> Option<(Cow<'_, ChatModel>, bool)> {
        if let Some(model) = self.listed(response, day) {
            return Some((Cow::Borrowed(model), false));
        }
        let default = self.default_model.as_ref()?;
        let requested_listed = requested
            .filter(|requested| *requested != response)
            .and_then(|requested| self.listed(requested, day));
        match (requested, requested_listed) {
            (_, Some(listed)) => Some((Cow::Owned(listed.dearer(default)), true)),
            (None, None) if !self.models.is_empty() => None,
            _ => Some((Cow::Borrowed(default), false)),
        }
    }

    /// Every listed model ID (not the default model's: it has none).
    pub(super) fn model_ids(&self) -> impl Iterator<Item = &str> {
        let unique: HashSet<&str> = self
            .models
            .iter()
            .flat_map(|model| model.ids.iter().map(String::as_str))
            .collect();
        let mut ids: Vec<&str> = unique.into_iter().collect();
        ids.sort_unstable();
        ids.into_iter()
    }

    /// Every model, the default last.
    fn all_models(&self) -> impl Iterator<Item = &ChatModel> {
        self.models.iter().chain(&self.default_model)
    }

    /// Each rate at the highest any model's reachable tier has, short or
    /// long.
    fn dearest_rates(&self) -> Option<ChatRates> {
        self.all_models()
            .flat_map(|model| model.tiers.values())
            .filter(|tier| tier.chat_completions)
            .flat_map(|tier| std::iter::once(tier.rates).chain(tier.long_context))
            .reduce(ChatRates::max)
    }

    fn check_unique_ids(&self) -> Result<(), CatalogError> {
        let mut seen = HashSet::new();
        for model in &self.models {
            for id in &model.ids {
                if !seen.insert((id.as_str(), model.effective_from)) {
                    return Err(CatalogError::InvalidModel {
                        model: model.name.clone(),
                        problem: "an ID is listed twice for the same date",
                    });
                }
            }
        }
        Ok(())
    }
}

/// A configured model: its one price at every tier, from the start of time.
fn configured_model(name: String, price: ConfiguredPrice) -> Result<ChatModel, CatalogError> {
    let fail = |problem| CatalogError::InvalidModel {
        model: name.clone(),
        problem,
    };
    let rate_ok = |rate: Micros| rate >= Micros::ZERO && rate <= MAX_RATE;
    if !rate_ok(price.input) || !rate_ok(price.output) {
        return Err(fail("every rate must be from $0 up to $1,000"));
    }
    check_limits(price.context_window, price.max_output).map_err(fail)?;
    let ids = if name.is_empty() {
        Vec::new()
    } else {
        check_id(&name).map_err(fail)?;
        vec![name.clone()]
    };
    let rates = ChatRates {
        input: price.input,
        cached_input: price.input,
        cache_write: None,
        output: price.output,
    };
    Ok(ChatModel {
        name,
        ids,
        effective_from: Date::MIN,
        context_window: price.context_window,
        max_output: price.max_output,
        long_context_above: None,
        tiers: BTreeMap::from([(
            OpenAiServiceTier::Default,
            ChatTier {
                rates,
                long_context: None,
                chat_completions: true,
            },
        )]),
    })
}

fn check_id(id: &str) -> Result<(), &'static str> {
    if model_name::exact_label(id) == id && id != model_name::INVALID_MODEL_LABEL {
        Ok(())
    } else {
        Err("ids must be model names, and not \"invalid\"")
    }
}

fn check_limits(context_window: u64, max_output: u64) -> Result<(), &'static str> {
    if context_window == 0 || max_output == 0 || max_output > context_window {
        return Err("limits must be above 0, with max_output within the context window");
    }
    Ok(())
}

// --- pricing ---

impl PriceBook {
    /// The cost of an OpenAI Chat response, by the rules in the module docs.
    pub(super) fn price_chat(
        &self,
        prices: &ChatPrices,
        requested_model: Option<&str>,
        response_model: Option<&str>,
        usage: &Usage,
        detail: &OpenAiUsage,
        at: UtcDateTime,
    ) -> Result<Priced, Unpriced> {
        if detail.audio_input_tokens > 0 || detail.audio_output_tokens > 0 {
            return Err(Unpriced::AudioTokens);
        }
        let id = response_model.ok_or(Unpriced::UnknownModel)?;
        let (model, assumed_model) = prices
            .model_for_response(requested_model, id, at.date())
            .ok_or(Unpriced::UnknownModel)?;
        let tokens = Tokens::from_usage(usage);
        let prompt = tokens.prompt();
        if prompt > model.context_window {
            return Err(Unpriced::PromptBeyondContextWindow);
        }
        let reported = match prices.source {
            // Self-hosted prices are the same at every tier.
            PriceSource::Configured => Some(OpenAiServiceTier::Default),
            PriceSource::Hosted => detail.service_tier,
        };
        let (tier, assumed_service_tier) =
            model.tier_for(reported).ok_or(Unpriced::UnknownModel)?;
        let rates = tier.rates_for(prompt, model.long_context_above);
        let chosen = self.override_matching(at, |name| model.covers(id, name));
        let amount = cost::total(
            &tokens,
            &rates.as_rates(),
            &[],
            chosen.map_or(0, |chosen| chosen.discount_ppm),
        )
        .ok_or(Unpriced::Overflow)?;
        Ok(Priced::Cost {
            amount,
            override_version: chosen.map(|chosen| chosen.version),
            notes: PriceNotes {
                assumed_service_tier,
                assumed_model,
                configured_free: prices.source == PriceSource::Configured
                    && rates.input == Micros::ZERO
                    && rates.output == Micros::ZERO,
                unpriced: false,
            },
        })
    }

    /// The most `estimate` could cost, by the rules in the module docs.
    pub(super) fn reservation_chat(
        &self,
        prices: &ChatPrices,
        requested_model: Option<&str>,
        estimate: &Estimate,
        at: UtcDateTime,
    ) -> Result<Micros, Unpriced> {
        let known = requested_model.and_then(|id| Some((id, prices.model(id, at.date())?)));
        let (rates, discount_ppm) = match known {
            Some((id, model)) => {
                let tier = model
                    .dearest_reachable_tier()
                    .ok_or(Unpriced::UnknownModel)?;
                let near = model
                    .long_context_above
                    .is_some_and(|above| near_threshold(estimate.input_tokens, above));
                let rates = match tier.long_context {
                    Some(long) if near => long,
                    _ => tier.rates,
                };
                let chosen = self.override_matching(at, |name| model.covers(id, name));
                (rates, chosen.map_or(0, |chosen| chosen.discount_ppm))
            }
            None => (prices.dearest_rates().ok_or(Unpriced::UnknownModel)?, 0),
        };
        let input = rates.dearest_input();
        let rates = Rates {
            input,
            output: rates.output,
            cache_write_5m: input,
            cache_write_1h: input,
            cache_read: input,
        };
        let tokens = Tokens {
            input: estimate.input_tokens,
            output: estimate.output_tokens,
            cache_write_5m: 0,
            cache_write_1h: 0,
            cache_read: 0,
        };
        cost::total(&tokens, &rates, &[], discount_ppm).ok_or(Unpriced::Overflow)
    }

    /// The model's limits, or the largest any model has.
    pub(super) fn limits_chat(
        prices: &ChatPrices,
        requested_model: Option<&str>,
        at: UtcDateTime,
    ) -> Limits {
        if let Some(model) = requested_model.and_then(|id| prices.model(id, at.date())) {
            return model.limits();
        }
        prices
            .all_models()
            .map(ChatModel::limits)
            .reduce(|a, b| Limits {
                context_window: a.context_window.max(b.context_window),
                max_output: a.max_output.max(b.max_output),
            })
            .unwrap_or(Limits {
                context_window: 0,
                max_output: 0,
            })
    }
}

// --- the file format ---

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChatCatalog {
    provider: String,
    version: String,
    models: Vec<RawChatModel>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawChatModel {
    name: String,
    ids: Vec<String>,
    effective_from: toml::value::Datetime,
    context_window: u64,
    max_output: u64,
    long_context_above_tokens: Option<u64>,
    tiers: BTreeMap<String, RawTier>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTier {
    /// `false` for a tier only the Responses API can request.
    #[serde(default = "reachable")]
    chat_completions: bool,
    input: String,
    cached_input: String,
    cache_write: Option<String>,
    output: String,
    long_context: Option<RawRates>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRates {
    input: String,
    cached_input: String,
    cache_write: Option<String>,
    output: String,
}

impl RawChatModel {
    fn validate(self) -> Result<ChatModel, CatalogError> {
        let fail = |problem| CatalogError::InvalidModel {
            model: self.name.clone(),
            problem,
        };
        if self.ids.is_empty() {
            return Err(fail("ids must be non-empty model names"));
        }
        for id in &self.ids {
            check_id(id).map_err(fail)?;
        }
        check_limits(self.context_window, self.max_output).map_err(fail)?;
        let effective_from = date_only(&self.effective_from)
            .ok_or_else(|| fail("effective_from must be a plain date, such as 2026-11-07"))?;
        if let Some(above) = self.long_context_above_tokens
            && (above == 0 || above >= self.context_window)
        {
            return Err(fail(
                "long_context_above_tokens must be inside the context window",
            ));
        }
        let tiers = self
            .tiers
            .iter()
            .map(|(name, raw)| {
                Ok((
                    tier_name(name)?,
                    raw.validate(self.long_context_above_tokens)?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>, &'static str>>()
            .map_err(fail)?;
        if !tiers
            .get(&OpenAiServiceTier::Default)
            .is_some_and(|tier| tier.chat_completions)
        {
            return Err(fail(
                "every model needs a default tier that Chat Completions can reach",
            ));
        }
        Ok(ChatModel {
            name: self.name,
            ids: self.ids,
            effective_from,
            context_window: self.context_window,
            max_output: self.max_output,
            long_context_above: self.long_context_above_tokens,
            tiers,
        })
    }
}

/// A tier key: exactly one of the names a response reports.
fn tier_name(name: &str) -> Result<OpenAiServiceTier, &'static str> {
    let tier = OpenAiServiceTier::from_wire(name);
    if OpenAiServiceTier::KNOWN.contains(&tier) && tier.as_str() == name {
        Ok(tier)
    } else {
        Err("tiers must be default, flex, priority or ultrafast")
    }
}

impl RawTier {
    /// The tier's rates. Its long-context rates must be there exactly when
    /// the model has a threshold, and never cheaper.
    fn validate(&self, long_context_above: Option<u64>) -> Result<ChatTier, &'static str> {
        let rates = hosted_rates(
            &self.input,
            &self.cached_input,
            self.cache_write.as_deref(),
            &self.output,
        )?;
        let long_context = match (long_context_above, &self.long_context) {
            (Some(_), Some(raw)) => {
                let long = raw.validate()?;
                if !long.not_cheaper_than(&rates) {
                    return Err("long_context rates must not be cheaper than the tier's rates");
                }
                Some(long)
            }
            (None, None) => None,
            _ => {
                return Err(
                    "every tier needs long_context rates exactly when the model has \
                     long_context_above_tokens",
                );
            }
        };
        Ok(ChatTier {
            rates,
            long_context,
            chat_completions: self.chat_completions,
        })
    }
}

/// A tier is reachable from Chat Completions unless the catalog says not.
fn reachable() -> bool {
    true
}

impl RawRates {
    fn validate(&self) -> Result<ChatRates, &'static str> {
        hosted_rates(
            &self.input,
            &self.cached_input,
            self.cache_write.as_deref(),
            &self.output,
        )
    }
}

/// A hosted catalog's rates: each above $0 and at most $1,000, ordered
/// `cached_input <= input <= cache_write`.
fn hosted_rates(
    input: &str,
    cached_input: &str,
    cache_write: Option<&str>,
    output: &str,
) -> Result<ChatRates, &'static str> {
    let rate = |text: &str| {
        Micros::parse_usd(text)
            .ok()
            .filter(|rate| *rate > Micros::ZERO && *rate <= MAX_RATE)
            .ok_or("every rate must be above $0 and at most $1,000, with at most 6 decimals")
    };
    let rates = ChatRates {
        input: rate(input)?,
        cached_input: rate(cached_input)?,
        cache_write: cache_write.map(rate).transpose()?,
        output: rate(output)?,
    };
    if rates.cached_input > rates.input || rates.input > rates.write() {
        return Err("rates must order cached_input <= input <= cache_write");
    }
    Ok(rates)
}

#[path = "chat_view.rs"]
mod view;

#[cfg(test)]
#[path = "chat_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "snapshot_tests.rs"]
mod snapshot_tests;
