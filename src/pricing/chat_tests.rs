//! OpenAI Chat catalog and pricing tests. Expected costs are worked out by
//! hand from the rates in `catalog/openai.toml` (micro-USD per million
//! tokens), with the arithmetic beside each.

use std::sync::Arc;

use time::macros::{date, utc_datetime};

use super::*;
use crate::{
    pricing::{Catalog, PriceOverride, Rates},
    usage::{AnthropicUsage, UsageDetail},
};

const AT: UtcDateTime = utc_datetime!(2026-11-08 12:00);
const LUNA: &str = "gpt-6-luna";
const ASTRA: &str = "gpt-6-astra";

/// A small valid OpenAI Chat catalog; tests change one line to break it.
const MINIMAL: &str = r#"
provider = "openai"
version = "test-1"

[[models]]
name = "Test"
ids = ["test-model"]
effective_from = 2026-11-07
context_window = 1000
max_output = 100
long_context_above_tokens = 500

[models.tiers.default]
input = "1"
cached_input = "0.10"
cache_write = "1.25"
output = "5"
long_context = { input = "2", cached_input = "0.20", cache_write = "2.50", output = "7.50" }

[models.tiers.flex]
input = "0.50"
cached_input = "0.05"
cache_write = "0.625"
output = "2.50"
long_context = { input = "1", cached_input = "0.10", cache_write = "1.25", output = "3.75" }
"#;

fn broken(from: &str, to: &str) -> Result<Catalog, CatalogError> {
    assert!(MINIMAL.contains(from), "{from}");
    Catalog::from_openai_chat_toml(&MINIMAL.replace(from, to))
}

fn openai() -> Catalog {
    Catalog::built_in_named("openai").expect("openai catalog")
}

fn book_of(catalog: Catalog, overrides: Vec<PriceOverride>) -> PriceBook {
    PriceBook::new(Arc::new(catalog), overrides)
}

fn book() -> PriceBook {
    book_of(openai(), Vec::new())
}

fn usd(text: &str) -> Micros {
    Micros::parse_usd(text).unwrap()
}

/// OpenAI usage: uncached input, cached input, written input, output.
fn usage(input: u64, cached: u64, written: u64, output: u64, detail: OpenAiUsage) -> Usage {
    Usage {
        input_tokens: input,
        output_tokens: output,
        cache_write_tokens: written,
        cache_read_tokens: cached,
        detail: UsageDetail::OpenAi(detail),
    }
}

fn on_tier(tier: Option<OpenAiServiceTier>) -> OpenAiUsage {
    OpenAiUsage {
        service_tier: tier,
        ..OpenAiUsage::ZERO
    }
}

const DEFAULT: Option<OpenAiServiceTier> = Some(OpenAiServiceTier::Default);

fn cost(amount: i64) -> Priced {
    noted(amount, PriceNotes::NONE)
}

fn noted(amount: i64, notes: PriceNotes) -> Priced {
    Priced::Cost {
        amount: Micros::new(amount),
        override_version: None,
        notes,
    }
}

const ASSUMED: PriceNotes = PriceNotes {
    assumed_service_tier: true,
    ..PriceNotes::NONE
};

const FREE: PriceNotes = PriceNotes {
    configured_free: true,
    ..PriceNotes::NONE
};

const ASSUMED_MODEL: PriceNotes = PriceNotes {
    assumed_model: true,
    ..PriceNotes::NONE
};

fn estimate(input: u64, output: u64) -> Estimate {
    Estimate {
        input_tokens: input,
        output_tokens: output,
        web_searches: 0,
        web_fetches: 0,
    }
}

fn configured(model: &str, input: &str, output: &str) -> (String, ConfiguredPrice) {
    (
        model.to_owned(),
        ConfiguredPrice {
            input: usd(input),
            output: usd(output),
            context_window: 131_072,
            max_output: 8_192,
        },
    )
}

fn ollama() -> PriceBook {
    let catalog = Catalog::configured(
        "ollama",
        [
            configured("llama3.1:latest", "0", "0"),
            configured("qwen3", "0.50", "1.50"),
        ],
        None,
        crate::model_name::NameMatch::Exact,
    )
    .unwrap();
    book_of(catalog, Vec::new())
}

// --- the built-in catalog ---

#[test]
fn built_in_openai_catalog_has_the_published_prices() {
    // Arrange: spot checks against the pricing page (2026-11-07).
    let catalog = openai();
    let prices = catalog.chat().unwrap();
    let day = date!(2026 - 11 - 07);
    let astra = prices.model(ASTRA, day).unwrap();
    let luna = prices.model(LUNA, day).unwrap();
    let terra = prices.model("gpt-6.1-terra", day).unwrap();
    let sol = prices.model("gpt-6.1-sol", day).unwrap();

    // Assert
    assert_eq!(catalog.version(), "2026-11-07");
    assert_eq!(catalog.format(), crate::provider::WireFormat::OpenAiChat);
    assert_eq!(prices.source(), PriceSource::Hosted);
    let astra_default = astra.tier(OpenAiServiceTier::Default).unwrap();
    assert_eq!(astra_default.rates.input, usd("10"));
    assert_eq!(astra_default.rates.cache_write, Some(usd("12.50")));
    assert_eq!(astra_default.long_context.unwrap().output, usd("75"));
    assert_eq!(astra.long_context_above(), Some(272_000));
    let luna_flex = luna.tier(OpenAiServiceTier::Flex).unwrap();
    assert_eq!(luna_flex.rates.cached_input, usd("0.005"));
    let sol_ultrafast = sol.tier(OpenAiServiceTier::Ultrafast).unwrap();
    assert_eq!(sol_ultrafast.rates.output, usd("60"));
    assert!(terra.tier(OpenAiServiceTier::Ultrafast).is_none());
    assert_eq!(
        catalog.model_ids(),
        [
            "gpt-6-astra",
            "gpt-6-luna",
            "gpt-6-sol",
            "gpt-6.1-sol",
            "gpt-6.1-terra"
        ]
    );
    // Ultrafast is listed, but Chat Completions can't reach it.
    assert!(!sol_ultrafast.chat_completions);
    assert!(astra_default.chat_completions);
}

#[test]
fn built_in_gpt_6_sol_has_the_published_prices() {
    // Arrange: the pricing page and models/gpt-6-sol.md, 2026-11-07.
    let catalog = openai();
    let sol = catalog
        .chat()
        .unwrap()
        .model("gpt-6-sol", date!(2026 - 11 - 07))
        .unwrap();
    let rates = |tier| *sol.tier(tier).unwrap();
    let all = |rates: ChatRates| {
        [
            rates.input,
            rates.output,
            rates.cached_input,
            rates.cache_write.unwrap(),
        ]
    };

    // Assert: input, output, cached input, 30-minute write; short then long.
    let default = rates(OpenAiServiceTier::Default);
    assert_eq!(all(default.rates), ["2", "10", "0.20", "2.50"].map(usd));
    assert_eq!(
        all(default.long_context.unwrap()),
        ["4", "15", "0.40", "5"].map(usd)
    );
    let flex = rates(OpenAiServiceTier::Flex);
    assert_eq!(all(flex.rates), ["1", "5", "0.10", "1.25"].map(usd));
    assert_eq!(
        all(flex.long_context.unwrap()),
        ["2", "7.50", "0.20", "2.50"].map(usd)
    );
    let fast = rates(OpenAiServiceTier::Priority);
    assert_eq!(all(fast.rates), ["4", "20", "0.40", "5"].map(usd));
    assert_eq!(
        all(fast.long_context.unwrap()),
        ["8", "30", "0.80", "10"].map(usd)
    );
    assert!(sol.tier(OpenAiServiceTier::Ultrafast).is_none());
    assert_eq!(sol.long_context_above(), Some(272_000));
    assert_eq!(
        book().limits(Some("gpt-6-sol"), AT),
        Limits {
            context_window: 1_050_000,
            max_output: 128_000
        }
    );
}

#[test]
fn minimal_openai_catalog_parses() {
    // Act
    let catalog = Catalog::from_openai_chat_toml(MINIMAL).unwrap();

    // Assert
    let model = catalog
        .chat()
        .unwrap()
        .model("test-model", date!(2026 - 11 - 07))
        .unwrap();
    assert_eq!(model.name(), "Test");
    assert_eq!(
        model
            .tier(OpenAiServiceTier::Flex)
            .unwrap()
            .rates
            .cache_write,
        Some(usd("0.625"))
    );
}

#[test]
fn invalid_openai_catalogs_are_rejected() {
    // Arrange: (replace, with) on the minimal catalog.
    let cases = [
        (r#"version = "test-1""#, r#"version = " ""#),
        (r#"provider = "openai""#, r#"provider = "OpenAI""#),
        // $0 is refused in a hosted catalog.
        (r#"input = "1""#, r#"input = "0""#),
        (r#"output = "5""#, r#"output = "0""#),
        (r#"cached_input = "0.10""#, r#"cached_input = "0""#),
        (r#"input = "1""#, r#"input = "-1""#),
        (r#"output = "5""#, r#"output = "1000.000001""#),
        // Rate order: cached_input <= input <= cache_write.
        (r#"cached_input = "0.10""#, r#"cached_input = "1.5""#),
        (r#"cache_write = "1.25""#, r#"cache_write = "0.9""#),
        // Tier names are the reported ones, exactly.
        ("[models.tiers.flex]", "[models.tiers.fast]"),
        ("[models.tiers.flex]", "[models.tiers.scale]"),
        ("[models.tiers.flex]", "[models.tiers.Flex]"),
        ("[models.tiers.flex]", "[models.tiers.unknown]"),
        // Every model needs a default tier, reachable from Chat Completions.
        ("[models.tiers.default]", "[models.tiers.priority]"),
        (
            "[models.tiers.default]",
            "[models.tiers.default]\nchat_completions = false",
        ),
        (
            "[models.tiers.default]",
            "[models.tiers.default]\nchat_completions = \"no\"",
        ),
        // Long context: inside the window, on every tier, never cheaper.
        (
            "long_context_above_tokens = 500",
            "long_context_above_tokens = 1000",
        ),
        (
            "long_context_above_tokens = 500",
            "long_context_above_tokens = 0",
        ),
        ("long_context_above_tokens = 500", ""),
        (
            r#"long_context = { input = "1", cached_input = "0.10", cache_write = "1.25", output = "3.75" }"#,
            "",
        ),
        (
            r#"long_context = { input = "2", cached_input = "0.20", cache_write = "2.50", output = "7.50" }"#,
            r#"long_context = { input = "2", cached_input = "0.20", cache_write = "2.50", output = "4" }"#,
        ),
        (r#"ids = ["test-model"]"#, "ids = []"),
        (r#"ids = ["test-model"]"#, r#"ids = ["bad model"]"#),
        (r#"ids = ["test-model"]"#, r#"ids = ["invalid"]"#),
        ("max_output = 100", "max_output = 2000"),
        ("context_window = 1000", "context_window = 0"),
        (
            "effective_from = 2026-11-07",
            "effective_from = 2026-11-07T10:00:00Z",
        ),
        (r#"output = "5""#, "output = \"5\"\nsurprise = 1"),
    ];

    for (from, to) in cases {
        // Act
        let result = broken(from, to);

        // Assert
        assert!(result.is_err(), "accepted: {from} -> {to}");
    }
}

#[test]
fn a_catalog_without_models_or_with_a_repeated_id_is_rejected() {
    // Arrange
    let entry = &MINIMAL[MINIMAL.find("[[models]]").unwrap()..];
    let header = &MINIMAL[..MINIMAL.find("[[models]]").unwrap()];
    let twice = format!("{MINIMAL}\n{entry}");
    let none = format!("{header}models = []\n");

    // Act + Assert
    assert!(Catalog::from_openai_chat_toml(&twice).is_err());
    assert!(matches!(
        Catalog::from_openai_chat_toml(&none),
        Err(CatalogError::Invalid("no models"))
    ));
}

#[test]
fn a_missing_cache_write_rate_charges_writes_at_the_input_rate() {
    // Arrange: no cache_write on the default tier; written input 1,000.
    let text = MINIMAL
        .replacen("cache_write = \"1.25\"\n", "", 1)
        .replace(
            r#"long_context = { input = "2", cached_input = "0.20", cache_write = "2.50", output = "7.50" }"#,
            r#"long_context = { input = "2", cached_input = "0.20", output = "7.50" }"#,
        );
    let catalog = Catalog::from_openai_chat_toml(&text).unwrap();

    // Act
    let priced = book_of(catalog, Vec::new()).price(
        Some("test-model"),
        &usage(0, 0, 100, 0, on_tier(DEFAULT)),
        AT,
    );

    // Assert: 100 × $1/M = 100 µ$.
    assert_eq!(priced, cost(100));
}

// --- price ---

#[test]
fn each_reported_tier_is_priced_at_its_own_rates() {
    // Arrange: Luna, 100,000 uncached input and 100,000 output (short
    // context).
    let cases = [
        // $0.10 in + $0.50 out per million.
        (OpenAiServiceTier::Default, 60_000),
        // $0.05 + $0.25.
        (OpenAiServiceTier::Flex, 30_000),
        // Fast mode: $0.20 + $1.
        (OpenAiServiceTier::Priority, 120_000),
    ];

    for (tier, expected) in cases {
        // Act
        let priced = book().price(
            Some(LUNA),
            &usage(100_000, 0, 0, 100_000, on_tier(Some(tier))),
            AT,
        );

        // Assert
        assert_eq!(priced, cost(expected), "{tier:?}");
    }
}

#[test]
fn ultrafast_is_priced_where_the_model_has_it() {
    // Act: Astra, 1,000 in and 1,000 out at $60 and $300.
    let priced = book().price(
        Some(ASTRA),
        &usage(
            1_000,
            0,
            0,
            1_000,
            on_tier(Some(OpenAiServiceTier::Ultrafast)),
        ),
        AT,
    );

    // Assert: 60,000 + 300,000.
    assert_eq!(priced, cost(360_000));
}

#[test]
fn cached_and_written_input_are_priced_at_their_own_rates() {
    // Arrange: Luna default: 1,000 uncached ($0.10), 10,000 cached
    // ($0.01), 2,000 written ($0.125), 500 out ($0.50).
    let used = usage(1_000, 10_000, 2_000, 500, on_tier(DEFAULT));

    // Act
    let priced = book().price(Some(LUNA), &used, AT);

    // Assert: 100 + 100 + 250 + 250.
    assert_eq!(priced, cost(700));
}

#[test]
fn reasoning_tokens_inside_the_output_are_not_counted_twice() {
    // Arrange: 1,000 completion tokens, 800 of them reasoning.
    let detail = OpenAiUsage {
        reasoning_tokens: 800,
        ..on_tier(DEFAULT)
    };

    // Act
    let priced = book().price(Some(LUNA), &usage(0, 0, 0, 1_000, detail), AT);

    // Assert: 1,000 × $0.50/M = 500 µ$, not 1,800 tokens' worth.
    assert_eq!(priced, cost(500));
}

#[test]
fn long_context_rates_apply_above_the_threshold_to_the_whole_request() {
    // Arrange: Luna default; 272,000 is the last short-context size.
    let at_threshold = usage(272_000, 0, 0, 1_000, on_tier(DEFAULT));
    let above = usage(272_001, 0, 0, 1_000, on_tier(DEFAULT));
    let above_by_cache = usage(1, 272_000, 0, 0, on_tier(DEFAULT));

    // Act
    let short = book().price(Some(LUNA), &at_threshold, AT);
    let long = book().price(Some(LUNA), &above, AT);
    let long_cached = book().price(Some(LUNA), &above_by_cache, AT);

    // Assert
    // 272,000 × $0.10 + 1,000 × $0.50 = 27,200 + 500.
    assert_eq!(short, cost(27_700));
    // 272,001 × $0.20 + 1,000 × $0.75 = 54,400.2 + 750, rounded up.
    assert_eq!(long, cost(55_151));
    // Cached input counts toward the threshold: 1 × $0.20 + 272,000 × $0.02.
    assert_eq!(long_cached, cost(5_441));
}

#[test]
fn a_missing_or_unknown_tier_is_priced_at_the_dearest_rates_and_flagged() {
    // Arrange: Luna's dearest tier is Fast ($0.20 in, $1 out); it has no
    // Ultrafast price, so a reported ultrafast is unknown too.
    let tiers = [
        None,
        Some(OpenAiServiceTier::Unknown),
        Some(OpenAiServiceTier::Ultrafast),
    ];

    for tier in tiers {
        // Act
        let priced = book().price(Some(LUNA), &usage(1_000, 0, 0, 1_000, on_tier(tier)), AT);

        // Assert: 200 + 1,000, never the default's 600 or $0.
        assert_eq!(priced, noted(1_200, ASSUMED), "{tier:?}");
    }
}

#[test]
fn a_missing_or_unknown_tier_is_priced_at_the_dearest_reachable_tier() {
    // Arrange: Astra's Ultrafast can't come from Chat Completions, so the
    // dearest tier it can reach is Fast: $20 in, $100 out.
    for tier in [None, Some(OpenAiServiceTier::Unknown)] {
        // Act
        let priced = book().price(Some(ASTRA), &usage(1_000, 0, 0, 1_000, on_tier(tier)), AT);

        // Assert: 20,000 + 100,000, not Ultrafast's 360,000.
        assert_eq!(priced, noted(120_000, ASSUMED), "{tier:?}");
    }
}

/// [`MINIMAL`] plus an Ultrafast tier Chat Completions can't reach, and no
/// Fast tier.
fn with_unreachable_ultrafast() -> PriceBook {
    let text = format!(
        "{MINIMAL}\n[models.tiers.ultrafast]\nchat_completions = false\ninput = \"6\"\n\
         cached_input = \"0.60\"\ncache_write = \"7.50\"\noutput = \"30\"\n\
         long_context = {{ input = \"12\", cached_input = \"1.20\", cache_write = \"15\", \
         output = \"45\" }}\n"
    );
    book_of(Catalog::from_openai_chat_toml(&text).unwrap(), Vec::new())
}

#[test]
fn a_named_tier_the_model_lacks_is_priced_at_its_dearest_listed_tier() {
    // Arrange: the model lists default, flex and (unreachable) ultrafast.
    let book = with_unreachable_ultrafast();
    let fast = on_tier(Some(OpenAiServiceTier::Priority));
    let missing = on_tier(None);

    // Act
    let named = book.price(Some("test-model"), &usage(100, 0, 0, 10, fast), AT);
    let unnamed = book.price(Some("test-model"), &usage(100, 0, 0, 10, missing), AT);

    // Assert
    // A reported but unlisted tier: Ultrafast, 100 × $6 + 10 × $30.
    assert_eq!(named, noted(900, ASSUMED));
    // No tier: the dearest reachable, default, 100 × $1 + 10 × $5.
    assert_eq!(unnamed, noted(150, ASSUMED));
}

#[test]
fn a_reported_unreachable_tier_is_still_priced_exactly() {
    // Act
    let priced = with_unreachable_ultrafast().price(
        Some("test-model"),
        &usage(100, 0, 0, 10, on_tier(Some(OpenAiServiceTier::Ultrafast))),
        AT,
    );

    // Assert: 600 + 300, not flagged.
    assert_eq!(priced, cost(900));
}

#[test]
fn any_audio_token_is_unpriced() {
    // Arrange
    let input = OpenAiUsage {
        audio_input_tokens: 1,
        ..on_tier(DEFAULT)
    };
    let output = OpenAiUsage {
        audio_output_tokens: 1,
        ..on_tier(DEFAULT)
    };

    for detail in [input, output] {
        // Act
        let priced = book().price(Some(LUNA), &usage(10, 0, 0, 10, detail), AT);

        // Assert
        assert_eq!(priced, Priced::Unpriced(Unpriced::AudioTokens));
    }
}

#[test]
fn an_unlisted_or_missing_model_is_unknown() {
    // Arrange
    let used = usage(10, 0, 0, 10, on_tier(DEFAULT));

    // Act + Assert
    for model in [Some("gpt-5.6-luna"), Some("claude-opus-5-5"), None] {
        assert_eq!(
            book().price(model, &used, AT),
            Priced::Unpriced(Unpriced::UnknownModel),
            "{model:?}"
        );
    }
    // Before the entry's date, the model isn't priced either.
    assert_eq!(
        book().price(Some(LUNA), &used, utc_datetime!(2026-11-06 12:00)),
        Priced::Unpriced(Unpriced::UnknownModel)
    );
}

#[test]
fn a_prompt_beyond_the_context_window_is_unpriced() {
    // Act
    let priced = book().price(Some(LUNA), &usage(1_050_001, 0, 0, 0, on_tier(DEFAULT)), AT);

    // Assert
    assert_eq!(
        priced,
        Priced::Unpriced(Unpriced::PromptBeyondContextWindow)
    );
}

#[test]
fn another_formats_usage_is_never_priced_by_this_catalog() {
    // Arrange
    let anthropic_usage = Usage {
        input_tokens: 10,
        detail: UsageDetail::Anthropic(AnthropicUsage::ZERO),
        ..Usage::ANTHROPIC_ZERO
    };
    let anthropic_book = PriceBook::new(Arc::new(Catalog::built_in().unwrap()), Vec::new());

    // Act + Assert
    assert_eq!(
        book().price(Some(LUNA), &anthropic_usage, AT),
        Priced::Unpriced(Unpriced::UnknownModel)
    );
    assert_eq!(
        anthropic_book.price(
            Some("claude-opus-5-5"),
            &usage(10, 0, 0, 10, on_tier(DEFAULT)),
            AT
        ),
        Priced::Unpriced(Unpriced::UnknownModel)
    );
}

#[test]
fn a_discount_applies_and_override_rates_never_do() {
    // Arrange: 50% off Luna, and an org-wide rate override (ignored).
    let rates = Rates {
        input: usd("0.01"),
        output: usd("0.01"),
        cache_write_5m: usd("0.01"),
        cache_write_1h: usd("0.01"),
        cache_read: usd("0.01"),
    };
    let discount = PriceOverride::new(7, Some(LUNA.to_owned()), AT, None, 500_000).unwrap();
    let with_rates = PriceOverride::new(8, None, AT, Some(rates), 0).unwrap();
    let book = book_of(openai(), vec![discount, with_rates]);

    // Act
    let luna = book.price(
        Some(LUNA),
        &usage(100_000, 0, 0, 100_000, on_tier(DEFAULT)),
        AT,
    );
    let astra = book.price(Some(ASTRA), &usage(1_000, 0, 0, 0, on_tier(DEFAULT)), AT);

    // Assert: 60,000 µ$ halved; Astra at the catalog's $10/M.
    assert_eq!(
        luna,
        Priced::Cost {
            amount: Micros::new(30_000),
            override_version: Some(7),
            notes: PriceNotes::NONE,
        }
    );
    assert_eq!(astra, cost(10_000));
    assert_eq!(book.overrides().len(), 1);
}

// --- self-hosted prices ---

#[test]
fn a_configured_zero_price_is_free_and_marked_as_configured() {
    // Act
    let priced = ollama().price(
        Some("llama3.1:latest"),
        &usage(5_000, 100, 0, 2_000, on_tier(None)),
        AT,
    );

    // Assert
    assert_eq!(priced, noted(0, FREE));
    assert_eq!(FREE.flags().count(), 0, "configured_free is not a flag");
}

#[test]
fn a_configured_price_charges_cached_input_at_the_input_rate_whatever_the_tier() {
    // Arrange: qwen3 at $0.50 in and $1.50 out; the tier is ignored.
    let used = usage(
        1_000,
        1_000,
        0,
        1_000,
        on_tier(Some(OpenAiServiceTier::Flex)),
    );

    // Act
    let priced = ollama().price(Some("qwen3"), &used, AT);

    // Assert: 2,000 × $0.50 + 1,000 × $1.50 = 1,000 + 1,500, not flagged.
    assert_eq!(priced, cost(2_500));
}

#[test]
fn a_default_model_prices_every_unlisted_model() {
    // Arrange
    let default = ConfiguredPrice {
        input: usd("0.10"),
        output: usd("0.20"),
        context_window: 32_768,
        max_output: 4_096,
    };
    let catalog = Catalog::configured(
        "vllm",
        [],
        Some(default),
        crate::model_name::NameMatch::Exact,
    )
    .unwrap();
    let book = book_of(catalog.clone(), Vec::new());

    // Act
    let priced = book.price(
        Some("any-model"),
        &usage(1_000, 0, 0, 1_000, on_tier(None)),
        AT,
    );

    // Assert: 100 + 200; listed as priceable, but no route-table ID.
    assert_eq!(priced, cost(300));
    assert!(catalog.lists("any-model", AT.date()));
    assert!(catalog.model_ids().is_empty());
    assert_eq!(catalog.version(), "config");
    assert_eq!(
        book.limits(Some("any-model"), AT),
        Limits {
            context_window: 32_768,
            max_output: 4_096
        }
    );
}

#[test]
fn a_model_in_no_catalog_and_without_a_default_is_unknown() {
    // Act
    let priced = ollama().price(Some("mistral"), &usage(10, 0, 0, 10, on_tier(None)), AT);

    // Assert
    assert_eq!(priced, Priced::Unpriced(Unpriced::UnknownModel));
    assert!(!ollama().catalog().lists("mistral", AT.date()));
}

#[test]
fn invalid_configured_prices_are_rejected() {
    // Arrange
    let negative = (
        "m".to_owned(),
        ConfiguredPrice {
            input: Micros::new(-1),
            ..configured("m", "0", "0").1
        },
    );
    let too_dear = configured("m", "0", "1000.000001");
    let bad_name = configured("bad model", "0", "0");
    let invalid_name = configured("invalid", "0", "0");
    let bad_limits = (
        "m".to_owned(),
        ConfiguredPrice {
            max_output: 200_000,
            ..configured("m", "0", "0").1
        },
    );

    // Act + Assert
    for model in [negative, too_dear, bad_name, invalid_name, bad_limits] {
        let name = model.0.clone();
        assert!(
            Catalog::configured("p", [model], None, crate::model_name::NameMatch::Exact).is_err(),
            "{name}"
        );
    }
    assert!(Catalog::configured("p", [], None, crate::model_name::NameMatch::Exact).is_err());
    assert!(
        Catalog::configured(
            "Bad",
            [configured("m", "0", "0")],
            None,
            crate::model_name::NameMatch::Exact
        )
        .is_err()
    );
}

// --- reservation and limits ---

#[test]
fn the_reservation_uses_the_dearest_tier_and_input_side_rate() {
    // Arrange: 1,000 in and 1,000 out.
    let small = estimate(1_000, 1_000);

    // Act
    let luna = book().reservation(Some(LUNA), &small, AT).unwrap();
    let astra = book().reservation(Some(ASTRA), &small, AT).unwrap();

    // Assert
    // Luna Fast: input at its write rate $0.25, output $1: 250 + 1,000.
    assert_eq!(luna, Micros::new(1_250));
    // Astra Fast, the dearest Chat Completions tier: input at its $25
    // write rate, output $100 (not Ultrafast's $75 and $300).
    assert_eq!(astra, Micros::new(125_000));
    // Never below what any tier could settle at.
    let settled = book().price(Some(LUNA), &usage(1_000, 0, 0, 1_000, on_tier(None)), AT);
    assert!(
        Priced::Cost {
            amount: luna,
            override_version: None,
            notes: ASSUMED
        }
        .charge_or(Micros::ZERO)
            >= settled.charge_or(Micros::ZERO)
    );
}

#[test]
fn the_reservation_uses_long_context_rates_near_the_threshold() {
    // Arrange: 75% of 272,000 is 204,000.
    let near = estimate(204_000, 1_000);
    let below = estimate(203_999, 0);

    // Act
    let long = book().reservation(Some(ASTRA), &near, AT).unwrap();
    let short = book().reservation(Some(ASTRA), &below, AT).unwrap();

    // Assert
    // Fast long: 204,000 × $50 + 1,000 × $150 = 10,200,000 + 150,000.
    assert_eq!(long, Micros::new(10_350_000));
    // Fast short: 203,999 × $25 = 5,099,975.
    assert_eq!(short, Micros::new(5_099_975));
}

#[test]
fn an_unknown_models_reservation_is_at_the_dearest_of_every_model() {
    // Act
    let reserved = book()
        .reservation(Some("gpt-9"), &estimate(1_000, 1_000), AT)
        .unwrap();

    // Assert: Astra Fast long context, the dearest reachable: $50 in, $150
    // out.
    assert_eq!(reserved, Micros::new(200_000));
}

#[test]
fn a_discount_lowers_the_reservation() {
    // Arrange
    let discount = PriceOverride::new(1, None, AT, None, 500_000).unwrap();

    // Act
    let reserved = book_of(openai(), vec![discount])
        .reservation(Some(LUNA), &estimate(1_000, 1_000), AT)
        .unwrap();

    // Assert: half of 1,250.
    assert_eq!(reserved, Micros::new(625));
}

#[test]
fn a_free_configured_model_reserves_nothing() {
    // Act
    let reserved = ollama()
        .reservation(Some("llama3.1:latest"), &estimate(10_000, 8_192), AT)
        .unwrap();

    // Assert
    assert_eq!(reserved, Micros::ZERO);
}

#[test]
fn limits_come_from_the_model_or_the_largest_in_the_book() {
    // Act
    let luna = book().limits(Some(LUNA), AT);
    let unknown = ollama().limits(Some("mistral"), AT);

    // Assert
    assert_eq!(
        luna,
        Limits {
            context_window: 1_050_000,
            max_output: 128_000
        }
    );
    assert_eq!(
        unknown,
        Limits {
            context_window: 131_072,
            max_output: 8_192
        }
    );
}

#[test]
fn zero_tokens_on_a_paid_configured_model_cost_nothing_but_are_not_free() {
    // Act: qwen3 is $0.50 in and $1.50 out.
    let priced = ollama().price(Some("qwen3"), &usage(0, 0, 0, 0, on_tier(None)), AT);

    // Assert
    assert_eq!(priced, cost(0));
}

/// Ollama's [`ollama`] models plus a free default for everything else.
fn ollama_with_free_default() -> PriceBook {
    let catalog = Catalog::configured(
        "ollama",
        [configured("big", "5", "15")],
        Some(configured("", "0", "0").1),
        crate::model_name::NameMatch::Exact,
    )
    .unwrap();
    book_of(catalog, Vec::new())
}

#[test]
fn an_unlisted_response_model_for_a_listed_request_is_priced_at_the_dearer_and_flagged() {
    // Arrange: `big` is $5 in, $15 out; the server reports `big:latest`.
    let used = usage(1_000, 0, 0, 1_000, on_tier(None));

    // Act
    let priced = ollama_with_free_default().price_for(Some("big"), Some("big:latest"), &used, AT);

    // Assert: big's rates, never the free default: 5,000 + 15,000.
    assert_eq!(priced, noted(20_000, ASSUMED_MODEL));
}

#[test]
fn an_unlisted_model_takes_the_default_when_the_request_named_no_listed_model() {
    // Arrange
    let used = usage(1_000, 0, 0, 1_000, on_tier(None));
    let book = ollama_with_free_default();

    // Act
    let same = book.price_for(Some("small"), Some("small"), &used, AT);
    let other = book.price_for(Some("small"), Some("small:latest"), &used, AT);
    let listed = book.price_for(Some("big:latest"), Some("big"), &used, AT);

    // Assert
    assert_eq!(same, noted(0, FREE));
    assert_eq!(other, noted(0, FREE));
    // A listed response model is priced as itself.
    assert_eq!(listed, cost(20_000));
}

#[test]
fn an_unlisted_response_model_with_no_request_to_check_is_unknown() {
    // Act: `price` doesn't know the requested model.
    let priced = ollama_with_free_default().price(
        Some("big:latest"),
        &usage(1_000, 0, 0, 1_000, on_tier(None)),
        AT,
    );

    // Assert: charged its reservation, never the default.
    assert_eq!(priced, Priced::Unpriced(Unpriced::UnknownModel));
}

#[test]
fn a_default_only_book_prices_any_response_model() {
    // Arrange: no listed models, so nothing to fall back from.
    let catalog = Catalog::configured(
        "vllm",
        [],
        Some(configured("", "0.10", "0.20").1),
        crate::model_name::NameMatch::Exact,
    )
    .unwrap();

    // Act
    let priced = book_of(catalog, Vec::new()).price(
        Some("anything"),
        &usage(1_000, 0, 0, 1_000, on_tier(None)),
        AT,
    );

    // Assert: 100 + 200.
    assert_eq!(priced, cost(300));
}
