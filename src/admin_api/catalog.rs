//! `GET /admin/v1/catalog[?provider=<slug>]`: a configured provider's base
//! prices in force today, before any org's overrides. Without `provider`,
//! Anthropic's. The shape follows the provider's format (`format`):
//! Anthropic's five rates with its multipliers, or OpenAI Chat's rates by
//! service tier (hosted catalogs and self-hosted prices from config alike).

use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
};
use serde::{Deserialize, Serialize};
use time::{Date, OffsetDateTime};

use super::{AdminState, error::ApiError};
use crate::{
    money::Micros,
    pricing::{
        Catalog, ChatModel, ChatPrices, ChatRates, ChatTier, ModelPrice, PriceSource, Rates,
    },
    provider::{self, WireFormat},
};

/// `?provider=<slug>`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogParams {
    provider: Option<String>,
}

/// The provider's base prices in force today.
///
/// # Errors
/// 404 `not_found` if no configured provider of that name has prices.
pub async fn catalog(
    State(state): State<AdminState>,
    params: Result<Query<CatalogParams>, QueryRejection>,
) -> Result<Json<CatalogView>, ApiError> {
    // This route's own hint: the shared one is about paging. The value is
    // never echoed.
    let Query(params) = params.map_err(|_| {
        ApiError::bad_request("the query string is not valid: use provider=<slug> or nothing")
    })?;
    let slug = params.provider.as_deref().unwrap_or(provider::ANTHROPIC);
    let catalog = state
        .catalogs
        .get(slug)
        .ok_or_else(|| ApiError::not_found("no configured provider of that name has prices"))?;
    let today = OffsetDateTime::now_utc().date();
    Ok(Json(CatalogView::of(catalog, today)))
}

/// One catalog, in its format's shape; `format` tells them apart.
#[derive(Serialize)]
#[serde(untagged)]
pub enum CatalogView {
    Anthropic(AnthropicCatalog),
    Chat(ChatCatalog),
}

impl CatalogView {
    fn of(catalog: &Catalog, today: Date) -> Self {
        let provider = catalog.provider().to_owned();
        let version = catalog.version().to_owned();
        match catalog.chat() {
            None => Self::Anthropic(AnthropicCatalog {
                provider,
                format: WireFormat::AnthropicMessages.as_str(),
                version,
                models: catalog.models_on(today).map(ModelView::from).collect(),
            }),
            Some(prices) => Self::Chat(ChatCatalog::of(provider, version, prices, today)),
        }
    }
}

#[derive(Serialize)]
pub struct AnthropicCatalog {
    provider: String,
    format: &'static str,
    version: String,
    /// The models priced today, with their current rates.
    models: Vec<ModelView>,
}

#[derive(Serialize)]
struct ModelView {
    name: String,
    ids: Vec<String>,
    /// `YYYY-MM-DD`.
    effective_from: String,
    context_window: u64,
    max_output: u64,
    rates_micros_per_mtok: RatesView<i64>,
    rates_usd_per_mtok: RatesView<String>,
    long_prompt: Option<LongPromptView>,
    us_multiplier_ppm: Option<i64>,
    fast_multiplier_ppm: Option<i64>,
}

#[derive(Serialize)]
struct LongPromptView {
    above_tokens: u64,
    rates_micros_per_mtok: RatesView<i64>,
    rates_usd_per_mtok: RatesView<String>,
}

/// Rates in micros (`i64`) or as decimal dollars (`String`).
#[derive(Serialize)]
struct RatesView<T> {
    input: T,
    output: T,
    cache_write_5m: T,
    cache_write_1h: T,
    cache_read: T,
}

impl<T> RatesView<T> {
    fn of(rates: Rates, shown: fn(Micros) -> T) -> Self {
        Self {
            input: shown(rates.input),
            output: shown(rates.output),
            cache_write_5m: shown(rates.cache_write_5m),
            cache_write_1h: shown(rates.cache_write_1h),
            cache_read: shown(rates.cache_read),
        }
    }
}

fn micros(amount: Micros) -> i64 {
    amount.get()
}

fn usd(amount: Micros) -> String {
    amount.to_string()
}

impl From<&ModelPrice> for ModelView {
    fn from(model: &ModelPrice) -> Self {
        Self {
            name: model.name().to_owned(),
            ids: model.ids().to_vec(),
            effective_from: model.effective_from().to_string(),
            context_window: model.context_window(),
            max_output: model.max_output(),
            rates_micros_per_mtok: RatesView::of(model.rates(), micros),
            rates_usd_per_mtok: RatesView::of(model.rates(), usd),
            long_prompt: model.long_prompt.map(|long| LongPromptView {
                above_tokens: long.above_tokens,
                rates_micros_per_mtok: RatesView::of(long.rates, micros),
                rates_usd_per_mtok: RatesView::of(long.rates, usd),
            }),
            us_multiplier_ppm: model.us_multiplier_ppm(),
            fast_multiplier_ppm: model.fast_multiplier_ppm(),
        }
    }
}

#[derive(Serialize)]
pub struct ChatCatalog {
    provider: String,
    format: &'static str,
    /// `hosted` (a built-in catalog) or `configured` (rates from config).
    source: &'static str,
    version: String,
    models: Vec<ChatModelView>,
    /// What prices a model the provider doesn't list (self-hosted only).
    default_model: Option<ChatModelView>,
}

impl ChatCatalog {
    fn of(provider: String, version: String, prices: &ChatPrices, today: Date) -> Self {
        Self {
            provider,
            format: WireFormat::OpenAiChat.as_str(),
            source: match prices.source() {
                PriceSource::Hosted => "hosted",
                PriceSource::Configured => "configured",
            },
            version,
            models: prices.models_on(today).map(ChatModelView::from).collect(),
            default_model: prices.default_model().map(ChatModelView::from),
        }
    }
}

#[derive(Serialize)]
struct ChatModelView {
    name: String,
    ids: Vec<String>,
    /// `YYYY-MM-DD`.
    effective_from: String,
    context_window: u64,
    max_output: u64,
    /// Long-context rates apply above this many input tokens.
    long_context_above: Option<u64>,
    /// By the `service_tier` a response reports.
    tiers: std::collections::BTreeMap<&'static str, ChatTierView>,
}

impl From<&ChatModel> for ChatModelView {
    fn from(model: &ChatModel) -> Self {
        Self {
            name: model.name().to_owned(),
            ids: model.ids().to_vec(),
            effective_from: model.effective_from().to_string(),
            context_window: model.context_window(),
            max_output: model.max_output(),
            long_context_above: model.long_context_above(),
            tiers: model
                .tiers()
                .map(|(name, tier)| (name.as_str(), ChatTierView::from(tier)))
                .collect(),
        }
    }
}

#[derive(Serialize)]
struct ChatTierView {
    /// Whether a Chat Completions request can get this tier.
    chat_completions: bool,
    rates_micros_per_mtok: ChatRatesView<i64>,
    rates_usd_per_mtok: ChatRatesView<String>,
    /// Micros, as `rates_micros_per_mtok`.
    long_context: Option<ChatRatesView<i64>>,
    long_context_usd_per_mtok: Option<ChatRatesView<String>>,
}

impl From<&ChatTier> for ChatTierView {
    fn from(tier: &ChatTier) -> Self {
        Self {
            chat_completions: tier.chat_completions,
            rates_micros_per_mtok: ChatRatesView::of(tier.rates, micros),
            rates_usd_per_mtok: ChatRatesView::of(tier.rates, usd),
            long_context: tier
                .long_context
                .map(|rates| ChatRatesView::of(rates, micros)),
            long_context_usd_per_mtok: tier.long_context.map(|rates| ChatRatesView::of(rates, usd)),
        }
    }
}

/// Rates in micros (`i64`) or as decimal dollars (`String`).
#[derive(Serialize)]
struct ChatRatesView<T> {
    input: T,
    cached_input: T,
    /// `null`: cache writes cost the input rate.
    cache_write: Option<T>,
    output: T,
}

impl<T> ChatRatesView<T> {
    fn of(rates: ChatRates, shown: fn(Micros) -> T) -> Self {
        Self {
            input: shown(rates.input),
            cached_input: shown(rates.cached_input),
            cache_write: rates.cache_write.map(shown),
            output: shown(rates.output),
        }
    }
}
