//! The price catalog: parsing and validating `catalog/anthropic.toml`.
//!
//! Validation runs at startup (and in a unit test on the built-in file), so a
//! mistyped price stops the gateway instead of charging the wrong amount.

use serde::Deserialize;
use time::{Date, Month};

use crate::{model_name, money::Micros};

/// The catalog shipped in this release.
const BUILT_IN: &str = include_str!("../../catalog/anthropic.toml");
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

/// A validated price catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Catalog {
    /// The provider these prices are for, such as `anthropic`.
    pub(super) provider: String,
    pub(super) version: String,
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

    /// The catalog built into this release.
    ///
    /// # Errors
    ///
    /// Only if the shipped file is broken, which a unit test rules out.
    pub fn built_in() -> Result<Self, CatalogError> {
        Self::from_toml(BUILT_IN)
    }

    /// Parses and validates a catalog.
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

    /// The entry for `model_id` in force on `day`: the latest one whose
    /// `effective_from` is not after `day`.
    #[must_use]
    pub fn model(&self, model_id: &str, day: Date) -> Option<&ModelPrice> {
        self.models
            .iter()
            .filter(|model| {
                model.effective_from <= day && model.ids.iter().any(|id| id == model_id)
            })
            .max_by_key(|model| model.effective_from)
    }

    /// Every entry in force on `day`, one per model (by first ID).
    pub fn models_on(&self, day: Date) -> impl Iterator<Item = &ModelPrice> {
        self.models.iter().filter(move |candidate| {
            self.model(&candidate.ids[0], day)
                .is_some_and(|in_force| std::ptr::eq(in_force, *candidate))
        })
    }

    fn check_unique_ids(&self) -> Result<(), CatalogError> {
        let mut seen = std::collections::HashSet::new();
        for model in &self.models {
            for id in &model.ids {
                if !seen.insert((id.as_str(), model.effective_from)) {
                    return Err(invalid(model, "an ID is listed twice for the same date"));
                }
            }
        }
        Ok(())
    }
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
        if self.version.trim().is_empty() {
            return Err(CatalogError::Invalid("version is empty"));
        }
        if !crate::provider::is_valid(&self.provider) {
            return Err(CatalogError::Invalid(
                "provider is not a valid provider name",
            ));
        }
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
        Ok(Catalog {
            web_search_per_thousand: per_search(&self.web_search_per_thousand)?,
            web_fetch_per_thousand: per_search(&self.web_fetch_per_thousand)?,
            batch_multiplier_ppm,
            models: self
                .models
                .into_iter()
                .map(RawModel::validate)
                .collect::<Result<_, _>>()?,
            version: self.version,
            provider: self.provider,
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
fn parse_ppm(text: &str) -> Option<i64> {
    Micros::parse_usd(text).ok().map(Micros::get)
}

/// A TOML date with no time or offset.
fn date_only(value: &toml::value::Datetime) -> Option<Date> {
    if value.time.is_some() || value.offset.is_some() {
        return None;
    }
    let date = value.date?;
    let month = Month::try_from(date.month).ok()?;
    Date::from_calendar_date(i32::from(date.year), month, date.day).ok()
}

#[cfg(test)]
mod tests {
    use time::macros::date;

    use super::*;

    const DAY: Date = date!(2026 - 11 - 05);

    /// A small valid catalog; tests change one line to break it.
    const MINIMAL: &str = r#"
provider = "anthropic"
version = "test-1"
web_search_per_thousand = "10"
web_fetch_per_thousand = "0"
batch_multiplier = "0.5"

[[models]]
name = "Test"
ids = ["test-model"]
effective_from = 2026-11-05
context_window = 1000
max_output = 100
input = "1"
output = "5"
cache_write_5m = "1.25"
cache_write_1h = "2"
cache_read = "0.10"
"#;

    fn broken(from: &str, to: &str) -> Result<Catalog, CatalogError> {
        assert!(MINIMAL.contains(from), "{from}");
        Catalog::from_toml(&MINIMAL.replace(from, to))
    }

    #[test]
    fn built_in_catalog_is_valid() {
        // Act
        let catalog = Catalog::built_in().expect("built-in catalog");

        // Assert
        assert!(!catalog.models.is_empty());
        assert_eq!(catalog.version, "2026-11-05");
    }

    #[test]
    fn built_in_catalog_has_the_published_prices() {
        // Arrange: spot checks against the pricing page (2026-11-05).
        let catalog = Catalog::built_in().unwrap();
        let opus = catalog.model("claude-opus-5-5", DAY).unwrap();
        let haiku = catalog.model("claude-haiku-5-5", DAY).unwrap();

        // Assert
        assert_eq!(opus.rates.input, Micros::new(4_000_000));
        assert_eq!(opus.rates.cache_read, Micros::new(200_000));
        assert_eq!(opus.fast_multiplier_ppm, Some(2_000_000));
        assert_eq!(opus.us_multiplier_ppm, Some(1_100_000));
        assert_eq!(haiku.rates.cache_write_5m, Micros::new(125_000));
        assert_eq!(haiku.long_prompt.unwrap().above_tokens, 100_000);
        assert_eq!(catalog.web_search_per_thousand, Micros::new(10_000_000));
        assert_eq!(catalog.batch_multiplier_ppm, 500_000);
    }

    #[test]
    fn dated_snapshot_ids_resolve_to_the_same_entry() {
        // Arrange
        let catalog = Catalog::built_in().unwrap();

        // Act + Assert
        assert_eq!(
            catalog.model("claude-haiku-4-5", DAY),
            catalog.model("claude-haiku-4-5-20251001", DAY)
        );
        assert!(catalog.model("claude-haiku-4-5", DAY).is_some());
    }

    #[test]
    fn minimal_catalog_parses() {
        // Act
        let catalog = Catalog::from_toml(MINIMAL).unwrap();

        // Assert
        let model = catalog.model("test-model", DAY).unwrap();
        assert_eq!(model.rates.cache_write_5m, Micros::new(1_250_000));
        assert_eq!(model.us_multiplier_ppm, None);
        assert_eq!(model.long_prompt, None);
    }

    #[test]
    fn invalid_catalogs_are_rejected() {
        // Arrange: (replace, with) on the minimal catalog.
        let cases = [
            (r#"version = "test-1""#, r#"version = """#),
            (r#"provider = "anthropic""#, r#"provider = "Anthropic""#),
            (r#"input = "1""#, r#"input = "0""#),
            (r#"input = "1""#, r#"input = "-1""#),
            (r#"input = "1""#, r#"input = "1.0000001""#),
            // 5m cache writes must cost at least input.
            (r#"cache_write_5m = "1.25""#, r#"cache_write_5m = "0.5""#),
            // 1h cache writes must cost at least 5m ones.
            (r#"cache_write_1h = "2""#, r#"cache_write_1h = "1.2""#),
            // Cache reads must not cost more than input.
            (r#"cache_read = "0.10""#, r#"cache_read = "1.5""#),
            (r#"ids = ["test-model"]"#, r#"ids = []"#),
            (r#"ids = ["test-model"]"#, r#"ids = ["bad model"]"#),
            ("context_window = 1000", "context_window = 0"),
            ("max_output = 100", "max_output = 2000"),
            (r#"batch_multiplier = "0.5""#, r#"batch_multiplier = "1.5""#),
            (r#"batch_multiplier = "0.5""#, r#"batch_multiplier = "0""#),
            (
                "effective_from = 2026-11-05",
                "effective_from = 2026-11-05T10:00:00Z",
            ),
            (
                "effective_from = 2026-11-05",
                r#"effective_from = "2026-11-05""#,
            ),
            (
                r#"cache_read = "0.10""#,
                "cache_read = \"0.10\"\nsurprise = 1",
            ),
            (
                r#"cache_read = "0.10""#,
                "cache_read = \"0.10\"\nus_multiplier = \"0.9\"",
            ),
            (
                r#"cache_read = "0.10""#,
                "cache_read = \"0.10\"\nfast_multiplier = \"11\"",
            ),
        ];

        for (from, to) in cases {
            // Act
            let result = broken(from, to);

            // Assert
            assert!(result.is_err(), "accepted: {to}");
        }
    }

    #[test]
    fn unknown_fields_are_rejected_inside_flattened_rate_tables() {
        // `deny_unknown_fields` with `flatten` is unusual in serde; pin it.
        let in_model =
            MINIMAL.replace(r#"cache_read = "0.10""#, "cache_read = \"0.10\"\nbogus = 1");
        let in_long = format!(
            "{MINIMAL}\n[models.long_prompt]\nabove_tokens = 500\ninput = \"2\"\noutput = \"10\"\n\
             cache_write_5m = \"2.5\"\ncache_write_1h = \"4\"\ncache_read = \"0.2\"\nbogus = 1\n"
        );

        for text in [in_model, in_long] {
            assert!(matches!(
                Catalog::from_toml(&text),
                Err(CatalogError::Toml(_))
            ));
        }
    }

    #[test]
    fn implausibly_high_rates_are_rejected() {
        // A typo such as "1000" for "10" is caught at load.
        assert!(broken(r#"output = "5""#, r#"output = "1000.000001""#).is_err());
        assert!(broken(r#"output = "5""#, r#"output = "1000""#).is_ok());
    }

    #[test]
    fn each_built_in_id_belongs_to_one_model() {
        // Arrange
        let catalog = Catalog::built_in().unwrap();
        let mut owner = std::collections::HashMap::new();

        // Act + Assert: a price change is a new entry for the same model.
        for model in &catalog.models {
            for id in &model.ids {
                let first = owner.entry(id.as_str()).or_insert(model.name.as_str());
                assert_eq!(*first, model.name, "{id}");
            }
        }
    }

    #[test]
    fn duplicate_id_on_the_same_date_is_rejected() {
        // Arrange
        let entry = &MINIMAL[MINIMAL.find("[[models]]").unwrap()..];
        let text = format!("{MINIMAL}\n{entry}");

        // Act + Assert
        assert!(Catalog::from_toml(&text).is_err());
    }

    #[test]
    fn long_prompt_rates_must_not_be_cheaper_and_must_start_inside_the_window() {
        // Arrange
        let long = |above: u64, input: &str| {
            format!(
                "{MINIMAL}\n[models.long_prompt]\nabove_tokens = {above}\ninput = \"{input}\"\n\
                 output = \"10\"\ncache_write_5m = \"2.5\"\ncache_write_1h = \"4\"\ncache_read = \"0.2\"\n"
            )
        };

        // Act + Assert
        assert!(Catalog::from_toml(&long(500, "2")).is_ok());
        assert!(
            Catalog::from_toml(&long(500, "0.5")).is_err(),
            "cheaper input"
        );
        assert!(
            Catalog::from_toml(&long(1000, "2")).is_err(),
            "at the window"
        );
    }

    #[test]
    fn the_latest_entry_in_force_wins() {
        // Arrange: a price change on 2027-01-01.
        let entry = &MINIMAL[MINIMAL.find("[[models]]").unwrap()..];
        let later = entry
            .replace("2026-11-05", "2027-01-01")
            .replace(r#"output = "5""#, r#"output = "6""#);
        let catalog = Catalog::from_toml(&format!("{MINIMAL}\n{later}")).unwrap();

        // Act
        let before = catalog.model("test-model", date!(2026 - 12 - 31)).unwrap();
        let after = catalog.model("test-model", date!(2027 - 01 - 01)).unwrap();
        let too_early = catalog.model("test-model", date!(2026 - 11 - 04));

        // Assert
        assert_eq!(before.rates.output, Micros::new(5_000_000));
        assert_eq!(after.rates.output, Micros::new(6_000_000));
        assert_eq!(too_early, None);
        assert_eq!(catalog.models_on(date!(2027 - 01 - 01)).count(), 1);
    }

    #[test]
    fn unknown_ids_are_not_found() {
        let catalog = Catalog::built_in().unwrap();

        assert_eq!(catalog.model("claude-opus-9", DAY), None);
        assert_eq!(catalog.model("invalid", DAY), None);
    }
}
