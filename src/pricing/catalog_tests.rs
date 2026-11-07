//! Anthropic catalog tests.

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

fn prices(catalog: &Catalog) -> &AnthropicPrices {
    match &catalog.prices {
        CatalogPrices::Anthropic(prices) => prices,
        CatalogPrices::OpenAiChat(_) => panic!("not an Anthropic catalog"),
    }
}

fn broken(from: &str, to: &str) -> Result<Catalog, CatalogError> {
    assert!(MINIMAL.contains(from), "{from}");
    Catalog::from_toml(&MINIMAL.replace(from, to))
}

#[test]
fn built_in_catalog_is_valid() {
    // Act
    let catalog = Catalog::built_in().expect("built-in catalog");

    // Assert
    assert!(!prices(&catalog).models.is_empty());
    assert_eq!(catalog.version, "2026-11-05");
    assert_eq!(catalog.format(), WireFormat::AnthropicMessages);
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
    assert_eq!(
        prices(&catalog).web_search_per_thousand,
        Micros::new(10_000_000)
    );
    assert_eq!(prices(&catalog).batch_multiplier_ppm, 500_000);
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
    let in_model = MINIMAL.replace(r#"cache_read = "0.10""#, "cache_read = \"0.10\"\nbogus = 1");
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
    for model in &prices(&catalog).models {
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
fn built_in_catalogs_load_by_name_in_their_own_format() {
    // Act + Assert
    for (name, format) in BUILT_IN_CATALOGS {
        let catalog = Catalog::built_in_named(name).expect(name);
        assert_eq!(catalog.provider(), name);
        assert_eq!(catalog.format(), format, "{name}");
    }
    assert!(matches!(
        Catalog::built_in_named("bedrock"),
        Err(CatalogError::Invalid(_))
    ));
}

#[test]
fn a_catalog_renamed_for_a_provider_keeps_its_prices() {
    // Arrange
    let catalog = Catalog::built_in_named("openai").unwrap();

    // Act
    let renamed = catalog.clone().for_provider("openai-eu");

    // Assert
    assert_eq!(renamed.provider(), "openai-eu");
    assert_eq!(renamed.version(), catalog.version());
    assert_eq!(renamed.model_ids(), catalog.model_ids());
}

#[test]
fn an_anthropic_catalog_lists_its_ids_and_nothing_else() {
    // Arrange
    let catalog = Catalog::built_in().unwrap();

    // Act + Assert
    assert!(catalog.lists("claude-haiku-4-5-20251001", DAY));
    assert!(!catalog.lists("gpt-6-luna", DAY));
    assert!(catalog.model_ids().contains(&"claude-opus-5-5"));
}

#[test]
fn unknown_ids_are_not_found() {
    let catalog = Catalog::built_in().unwrap();

    assert_eq!(catalog.model("claude-opus-9", DAY), None);
    assert_eq!(catalog.model("invalid", DAY), None);
}
