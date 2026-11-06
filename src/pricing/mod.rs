//! Prices requests from the catalog and the organisation's overrides
//! (ADR 0001).
//!
//! Rules:
//! - Settlement prices the model Anthropic **reports**, never the requested
//!   one. An unknown or `invalid` model is [`Unpriced`], never $0.
//! - Tier, region and speed scale every token rate. An unreported tier is
//!   standard (the only one a Messages request gets by default); an
//!   unreported region or speed is the dearest the model offers, so a
//!   response that omits them is never billed low. A setting the catalog
//!   has no price for (the priority tier, `us` or `fast` on a model without
//!   it, an unrecognised value) is [`Unpriced`].
//! - A prompt beyond the model's context window is [`Unpriced`]: some
//!   models price longer prompts differently.
//! - Scaled rates are rounded up to a whole micro-dollar per million tokens
//!   (exact for every published price); the cost is rounded up once.
//! - An override's rates replace the catalog's at every prompt length, and
//!   its discount applies to the whole cost. A model-specific override wins
//!   over an organisation-wide one; they never stack. Override rates need
//!   only be positive: negotiated prices need not keep the catalog's order.
//! - A reservation for a model the catalog doesn't list ignores overrides:
//!   settlement may land on a different one.
//!
//! Unpriced requests are charged their reservation and flagged.

mod books;
mod catalog;
mod cost;

use std::sync::Arc;

use time::UtcDateTime;

pub use books::{Catalogs, PriceBooks};
pub use catalog::{Catalog, CatalogError, LongPrompt, ModelPrice, Rates};

use catalog::{MAX_RATE, ONE_X_PPM};
use cost::{Tokens, ToolUses};

use crate::{
    money::Micros,
    usage::{AnthropicUsage, InferenceGeo, ServiceTier, Speed, Usage, UsageDetail},
};

/// The largest discount: 99.9999%. A free model needs no gateway budget.
const MAX_DISCOUNT_PPM: i64 = 999_999;
/// A reservation uses the long-prompt rates once the estimate reaches this
/// share of the threshold (in percent): the estimate is only an estimate.
const LONG_PROMPT_MARGIN_PERCENT: u64 = 75;

/// A negotiated price for one organisation (ADR 0001, layer 3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PriceOverride {
    version: i64,
    model: Option<String>,
    effective_from: UtcDateTime,
    rates: Option<Rates>,
    discount_ppm: i64,
}

/// Why an override was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OverrideError {
    #[error("discount must be from 0 up to 99.9999%")]
    Discount,
    #[error("every override rate must be above zero and at most $1,000 per million tokens")]
    Rate,
}

impl PriceOverride {
    /// `model: None` applies to every model.
    ///
    /// # Errors
    ///
    /// See [`PriceOverride::check_terms`].
    pub fn new(
        version: i64,
        model: Option<String>,
        effective_from: UtcDateTime,
        rates: Option<Rates>,
        discount_ppm: i64,
    ) -> Result<Self, OverrideError> {
        Self::check_terms(rates.as_ref(), discount_ppm)?;
        Ok(Self {
            version,
            model,
            effective_from,
            rates,
            discount_ppm,
        })
    }

    /// Checks an override's prices, as the admin service does before storing
    /// one.
    ///
    /// # Errors
    ///
    /// A discount outside 0..=99.9999%, or a rate that is not above zero or
    /// is above the catalog's $1,000-per-million-tokens ceiling.
    pub fn check_terms(rates: Option<&Rates>, discount_ppm: i64) -> Result<(), OverrideError> {
        if !(0..=MAX_DISCOUNT_PPM).contains(&discount_ppm) {
            return Err(OverrideError::Discount);
        }
        let in_range = |rates: &Rates| {
            [
                rates.input,
                rates.output,
                rates.cache_write_5m,
                rates.cache_write_1h,
                rates.cache_read,
            ]
            .iter()
            .all(|rate| *rate > Micros::ZERO && *rate <= MAX_RATE)
        };
        if rates.is_some_and(|rates| !in_range(rates)) {
            return Err(OverrideError::Rate);
        }
        Ok(())
    }

    #[must_use]
    pub fn version(&self) -> i64 {
        self.version
    }
}

/// What a finished request cost.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priced {
    Cost {
        amount: Micros,
        /// The override used, for the ledger; `None` for catalog prices.
        override_version: Option<i64>,
    },
    Unpriced(Unpriced),
}

impl Priced {
    /// The amount to charge: the cost, or `reservation` if unpriced.
    pub fn charge_or(self, reservation: Micros) -> Micros {
        match self {
            Self::Cost { amount, .. } => amount,
            Self::Unpriced(_) => reservation,
        }
    }
}

/// Why a request could not be priced. It is charged its reservation.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unpriced {
    /// No reported model, or one the catalog doesn't list.
    UnknownModel,
    /// The priority tier has no published price.
    PriorityTier,
    /// `us` or `fast` on a model the catalog has no price for it on.
    UnsupportedFeature,
    /// An unrecognised tier, region or speed.
    UnknownDimension,
    /// More prompt tokens than the model's context window.
    PromptBeyondContextWindow,
    /// The amount does not fit; only absurd counts get here.
    Overflow,
}

impl Unpriced {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownModel => "unknown_model",
            Self::PriorityTier => "priority_tier",
            Self::UnsupportedFeature => "unsupported_feature",
            Self::UnknownDimension => "unknown_dimension",
            Self::PromptBeyondContextWindow => "prompt_beyond_context_window",
            Self::Overflow => "overflow",
        }
    }
}

/// The most a request might use, for its reservation. Every field must be
/// an upper bound: a reservation is only as safe as its estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Estimate {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub web_searches: u64,
    pub web_fetches: u64,
}

/// A model's size limits, for the estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub context_window: u64,
    pub max_output: u64,
}

/// The catalog plus one organisation's overrides.
#[derive(Debug, Clone)]
pub struct PriceBook {
    catalog: Arc<Catalog>,
    overrides: Vec<PriceOverride>,
}

impl PriceBook {
    #[must_use]
    pub fn new(catalog: Arc<Catalog>, overrides: Vec<PriceOverride>) -> Self {
        Self { catalog, overrides }
    }

    #[must_use]
    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// This organisation's overrides for the catalog's provider.
    #[must_use]
    pub fn overrides(&self) -> &[PriceOverride] {
        &self.overrides
    }

    /// The cost of a finished request, from what Anthropic reported.
    pub fn price(&self, response_model: Option<&str>, usage: &Usage, at: UtcDateTime) -> Priced {
        self.try_price(response_model, usage, at)
            .unwrap_or_else(Priced::Unpriced)
    }

    /// Each wire format's usage is priced by its own rules.
    fn try_price(
        &self,
        response_model: Option<&str>,
        usage: &Usage,
        at: UtcDateTime,
    ) -> Result<Priced, Unpriced> {
        match &usage.detail {
            UsageDetail::Anthropic(detail) => {
                self.price_anthropic(response_model, usage, detail, at)
            }
        }
    }

    fn price_anthropic(
        &self,
        response_model: Option<&str>,
        usage: &Usage,
        detail: &AnthropicUsage,
        at: UtcDateTime,
    ) -> Result<Priced, Unpriced> {
        let model = response_model
            .and_then(|id| self.catalog.model(id, at.date()))
            .ok_or(Unpriced::UnknownModel)?;
        let tokens = Tokens::from_usage(usage);
        if tokens.prompt() > model.context_window {
            return Err(Unpriced::PromptBeyondContextWindow);
        }
        let multipliers = self.multipliers(model, detail)?;
        let chosen = self.override_for(&model.ids, at);
        let base = chosen
            .and_then(|chosen| chosen.rates)
            .unwrap_or_else(|| model.rates_for(tokens.prompt()));
        let rates = cost::scale(base, &multipliers).ok_or(Unpriced::Overflow)?;
        let amount = cost::total(
            &tokens,
            &rates,
            &self.server_tools(detail.web_search_requests, detail.web_fetch_requests),
            chosen.map_or(0, |chosen| chosen.discount_ppm),
        )
        .ok_or(Unpriced::Overflow)?;
        Ok(Priced::Cost {
            amount,
            override_version: chosen.map(|chosen| chosen.version),
        })
    }

    /// Tier, region and speed multipliers for `model`, or why one can't be priced.
    fn multipliers(
        &self,
        model: &ModelPrice,
        detail: &AnthropicUsage,
    ) -> Result<[i64; 3], Unpriced> {
        let tier = match detail.service_tier {
            None | Some(ServiceTier::Standard) => ONE_X_PPM,
            Some(ServiceTier::Batch) => self.catalog.batch_multiplier_ppm,
            Some(ServiceTier::Priority) => return Err(Unpriced::PriorityTier),
            Some(ServiceTier::Unknown) => return Err(Unpriced::UnknownDimension),
        };
        let region = match detail.inference_geo {
            None => model.us_multiplier_ppm.unwrap_or(ONE_X_PPM),
            Some(InferenceGeo::Global) => ONE_X_PPM,
            Some(InferenceGeo::Us) => model
                .us_multiplier_ppm
                .ok_or(Unpriced::UnsupportedFeature)?,
            Some(InferenceGeo::Unknown) => return Err(Unpriced::UnknownDimension),
        };
        let speed = match detail.speed {
            None => model.fast_multiplier_ppm.unwrap_or(ONE_X_PPM),
            Some(Speed::Standard) => ONE_X_PPM,
            Some(Speed::Fast) => model
                .fast_multiplier_ppm
                .ok_or(Unpriced::UnsupportedFeature)?,
            Some(Speed::Unknown) => return Err(Unpriced::UnknownDimension),
        };
        Ok([tier, region, speed])
    }

    /// The override in force for a model with `ids`: a model-specific one
    /// over an organisation-wide one, then the latest, then the highest
    /// version.
    fn override_for(&self, ids: &[String], at: UtcDateTime) -> Option<&PriceOverride> {
        self.overrides
            .iter()
            .filter(|candidate| candidate.effective_from <= at)
            .filter(|candidate| {
                candidate
                    .model
                    .as_ref()
                    .is_none_or(|model| ids.contains(model))
            })
            .max_by_key(|candidate| {
                (
                    candidate.model.is_some(),
                    candidate.effective_from,
                    candidate.version,
                )
            })
    }

    fn server_tools(&self, web_searches: u64, web_fetches: u64) -> [ToolUses; 2] {
        [
            (web_searches, self.catalog.web_search_per_thousand),
            (web_fetches, self.catalog.web_fetch_per_thousand),
        ]
    }

    /// The most `estimate` could cost on `requested_model` (the client's
    /// label), or on the dearest model in the catalog if it isn't listed.
    /// Every dimension is priced at its dearest: input at the highest
    /// input-side rate, the long-prompt rates near or past the threshold,
    /// and the `us` and `fast` multipliers.
    ///
    /// # Errors
    ///
    /// [`Unpriced::Overflow`] if the amount doesn't fit.
    pub fn reservation(
        &self,
        requested_model: Option<&str>,
        estimate: &Estimate,
        at: UtcDateTime,
    ) -> Result<Micros, Unpriced> {
        let known = requested_model.and_then(|id| self.catalog.model(id, at.date()));
        let (base, multipliers, chosen) = match known {
            Some(model) => {
                let chosen = self.override_for(&model.ids, at);
                let base = chosen
                    .and_then(|chosen| chosen.rates)
                    .unwrap_or_else(|| reservation_rates(model, estimate.input_tokens));
                let multipliers = [
                    model.us_multiplier_ppm.unwrap_or(ONE_X_PPM),
                    model.fast_multiplier_ppm.unwrap_or(ONE_X_PPM),
                ];
                (base, multipliers, chosen)
            }
            None => {
                let (base, multipliers) = self.dearest();
                (base, multipliers, None)
            }
        };
        // Every input token at the dearest input-side rate.
        let input = base
            .input
            .max(base.cache_write_5m)
            .max(base.cache_write_1h)
            .max(base.cache_read);
        let rates = cost::scale(Rates { input, ..base }, &multipliers).ok_or(Unpriced::Overflow)?;
        let tokens = Tokens {
            input: estimate.input_tokens,
            output: estimate.output_tokens,
            cache_write_5m: 0,
            cache_write_1h: 0,
            cache_read: 0,
        };
        cost::total(
            &tokens,
            &rates,
            &self.server_tools(estimate.web_searches, estimate.web_fetches),
            chosen.map_or(0, |chosen| chosen.discount_ppm),
        )
        .ok_or(Unpriced::Overflow)
    }

    /// The dearest rate of each kind and the largest `us` and `fast`
    /// multipliers across every catalog entry, for a model it doesn't list.
    fn dearest(&self) -> (Rates, [i64; 2]) {
        let all_rates = self.catalog.models.iter().flat_map(|model| {
            std::iter::once(model.rates).chain(model.long_prompt.map(|long| long.rates))
        });
        let rates = all_rates
            .reduce(|a, b| Rates {
                input: a.input.max(b.input),
                output: a.output.max(b.output),
                cache_write_5m: a.cache_write_5m.max(b.cache_write_5m),
                cache_write_1h: a.cache_write_1h.max(b.cache_write_1h),
                cache_read: a.cache_read.max(b.cache_read),
            })
            .unwrap_or(Rates {
                // A validated catalog has models; this is never reached.
                input: Micros::new(i64::MAX),
                output: Micros::new(i64::MAX),
                cache_write_5m: Micros::new(i64::MAX),
                cache_write_1h: Micros::new(i64::MAX),
                cache_read: Micros::new(i64::MAX),
            });
        let largest = |pick: fn(&ModelPrice) -> Option<i64>| {
            self.catalog
                .models
                .iter()
                .filter_map(pick)
                .max()
                .unwrap_or(ONE_X_PPM)
        };
        let multipliers = [
            largest(|model| model.us_multiplier_ppm),
            largest(|model| model.fast_multiplier_ppm),
        ];
        (rates, multipliers)
    }

    /// The model's limits, or the largest in the catalog if it isn't listed.
    #[must_use]
    pub fn limits(&self, requested_model: Option<&str>, at: UtcDateTime) -> Limits {
        let limits = |model: &ModelPrice| Limits {
            context_window: model.context_window,
            max_output: model.max_output,
        };
        if let Some(model) = requested_model.and_then(|id| self.catalog.model(id, at.date())) {
            return limits(model);
        }
        self.catalog
            .models
            .iter()
            .map(limits)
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

/// The model's rates for a reservation: the long-prompt ones once the
/// estimate is within [`LONG_PROMPT_MARGIN_PERCENT`] of the threshold.
fn reservation_rates(model: &ModelPrice, estimated_input: u64) -> Rates {
    let near = |long: &LongPrompt| {
        u128::from(estimated_input) * 100
            >= u128::from(long.above_tokens) * u128::from(LONG_PROMPT_MARGIN_PERCENT)
    };
    model
        .long_prompt
        .filter(near)
        .map_or(model.rates, |long| long.rates)
}

#[cfg(test)]
mod tests;
