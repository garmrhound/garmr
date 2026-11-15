//! The OpenAI Chat catalog file format (`catalog/openai.toml`): its serde
//! shape and the checks that turn it into [`ChatPrices`].

use std::collections::BTreeMap;

use serde::Deserialize;

use super::{ChatModel, ChatPrices, ChatRates, ChatTier, PriceSource, check_id, check_limits};
use crate::{
    model_name::NameMatch,
    money::Micros,
    pricing::catalog::{CatalogError, MAX_RATE, check_header, date_only},
    usage::{Dimension, OpenAiServiceTier},
};

impl ChatPrices {
    /// The provider, version and prices in an OpenAI Chat catalog file.
    pub(in crate::pricing) fn from_toml(
        text: &str,
    ) -> Result<(String, String, Self), CatalogError> {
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
            names: NameMatch::Exact,
        };
        prices.check_unique_ids()?;
        Ok((raw.provider, raw.version, prices))
    }
}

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
