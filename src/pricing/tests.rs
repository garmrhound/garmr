//! `PriceBook` tests. Expected costs are worked out by hand from the
//! published rates, with the arithmetic beside each.

use time::macros::utc_datetime;

use super::*;
use crate::usage::{AnthropicUsage, InferenceGeo, ServiceTier, Speed, UsageDetail};

const AT: UtcDateTime = utc_datetime!(2026-11-05 12:00);

fn book(overrides: Vec<PriceOverride>) -> PriceBook {
    PriceBook::new(Arc::new(Catalog::built_in().unwrap()), overrides)
}

/// `usage` as a current response reports it: tier, region and speed
/// default to standard and global where the test doesn't set them.
fn reported(usage: Usage) -> Usage {
    let detail = *usage.anthropic().expect("Anthropic usage");
    Usage {
        detail: UsageDetail::Anthropic(AnthropicUsage {
            service_tier: detail.service_tier.or(Some(ServiceTier::Standard)),
            inference_geo: detail.inference_geo.or(Some(InferenceGeo::Global)),
            speed: detail.speed.or(Some(Speed::Standard)),
            ..detail
        }),
        ..usage
    }
}

/// The Anthropic detail of `usage`, to change in place.
fn anthropic(usage: &mut Usage) -> &mut AnthropicUsage {
    let UsageDetail::Anthropic(detail) = &mut usage.detail else {
        panic!("not Anthropic usage");
    };
    detail
}

fn cost(model: &str, usage: Usage) -> Priced {
    book(vec![]).price(Some(model), &reported(usage), AT)
}

fn micros(amount: i64) -> Priced {
    Priced::Cost {
        amount: Micros::new(amount),
        override_version: None,
        notes: PriceNotes::NONE,
    }
}

fn usd(text: &str) -> Micros {
    Micros::parse_usd(text).unwrap()
}

fn rates(input: &str, output: &str) -> Rates {
    Rates {
        input: usd(input),
        output: usd(output),
        cache_write_5m: usd(input),
        cache_write_1h: usd(input),
        cache_read: usd(input),
    }
}

fn org_wide(version: i64, discount_ppm: i64) -> PriceOverride {
    PriceOverride::new(version, None, AT, None, discount_ppm).unwrap()
}

// --- price ---

#[test]
fn every_token_category_is_priced_at_its_own_rate() {
    // Arrange: Opus 5.5 is $4 in, $20 out, $5/$8 cache writes, $0.20 reads.
    let usage = Usage {
        input_tokens: 1_000,
        output_tokens: 2_000,
        cache_read_tokens: 10_000,
        cache_write_tokens: 3_500,
        detail: UsageDetail::Anthropic(AnthropicUsage {
            cache_creation_5m_input_tokens: 3_000,
            cache_creation_1h_input_tokens: 500,
            ..AnthropicUsage::ZERO
        }),
    };

    // Act
    let priced = cost("claude-opus-5-5", usage);

    // Assert: 1000×4 + 2000×20 + 10000×0.2 + 3000×5 + 500×8 = 65,000 µ$.
    assert_eq!(priced, micros(65_000));
}

#[test]
fn the_cost_is_rounded_up_once_for_the_whole_request() {
    // Arrange: Haiku 5.5, 1 token in ($0.10/M) and 1 out ($0.50/M).
    let usage = Usage {
        input_tokens: 1,
        output_tokens: 1,
        ..Usage::ANTHROPIC_ZERO
    };

    // Act
    let priced = cost("claude-haiku-5-5", usage);

    // Assert: 0.6 µ$ rounds up to 1, not 1 + 1.
    assert_eq!(priced, micros(1));
}

#[test]
fn web_searches_cost_a_cent_each_and_fetches_are_free() {
    // Arrange
    let usage = Usage {
        detail: UsageDetail::Anthropic(AnthropicUsage {
            web_search_requests: 3,
            web_fetch_requests: 5,
            ..AnthropicUsage::ZERO
        }),
        ..Usage::ANTHROPIC_ZERO
    };

    // Act + Assert
    assert_eq!(cost("claude-opus-5-5", usage), micros(30_000));
}

#[test]
fn unexplained_cache_writes_are_priced_at_the_one_hour_rate() {
    // Arrange: no breakdown, as older API versions send.
    let usage = Usage {
        cache_write_tokens: 1_000_000,
        ..Usage::ANTHROPIC_ZERO
    };

    // Act + Assert: $8, not the 5-minute $5.
    assert_eq!(cost("claude-opus-5-5", usage), micros(8_000_000));
}

#[test]
fn fast_mode_and_us_region_multiply_every_rate() {
    // Arrange
    let usage = Usage {
        input_tokens: 1_000_000,
        detail: UsageDetail::Anthropic(AnthropicUsage {
            speed: Some(Speed::Fast),
            inference_geo: Some(InferenceGeo::Us),
            ..AnthropicUsage::ZERO
        }),
        ..Usage::ANTHROPIC_ZERO
    };

    // Act + Assert: $4 × 2 × 1.1.
    assert_eq!(cost("claude-opus-5-5", usage), micros(8_800_000));
}

#[test]
fn standard_and_global_settings_cost_the_base_price() {
    // Arrange
    let reported = Usage {
        input_tokens: 1_000_000,
        detail: UsageDetail::Anthropic(AnthropicUsage {
            service_tier: Some(ServiceTier::Standard),
            inference_geo: Some(InferenceGeo::Global),
            speed: Some(Speed::Standard),
            ..AnthropicUsage::ZERO
        }),
        ..Usage::ANTHROPIC_ZERO
    };

    // Act + Assert
    assert_eq!(cost("claude-opus-5-5", reported), micros(4_000_000));
}

#[test]
fn unreported_region_and_speed_cost_the_dearest_the_model_offers() {
    // Arrange: a response that omits them could have been `us` and `fast`.
    let opus = Usage {
        input_tokens: 1_000_000,
        ..Usage::ANTHROPIC_ZERO
    };
    let haiku = Usage {
        input_tokens: 100_000,
        ..Usage::ANTHROPIC_ZERO
    };

    // Act + Assert: Opus 5.5 offers both ($4 × 2 × 1.1); Haiku 4.5 neither.
    let book = book(vec![]);
    assert_eq!(
        book.price(Some("claude-opus-5-5"), &opus, AT),
        micros(8_800_000)
    );
    assert_eq!(
        book.price(Some("claude-haiku-4-5"), &haiku, AT),
        micros(100_000)
    );
}

#[test]
fn charge_or_falls_back_to_the_reservation_when_unpriced() {
    // Arrange
    let reservation = Micros::new(500);

    // Act + Assert
    assert_eq!(micros(42).charge_or(reservation), Micros::new(42));
    assert_eq!(
        Priced::Unpriced(Unpriced::UnknownModel).charge_or(reservation),
        reservation
    );
}

#[test]
fn batch_tier_halves_every_rate() {
    // Arrange: Sonnet 5.5, $2 in and $10 out.
    let usage = Usage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        detail: UsageDetail::Anthropic(AnthropicUsage {
            service_tier: Some(ServiceTier::Batch),
            ..AnthropicUsage::ZERO
        }),
        ..Usage::ANTHROPIC_ZERO
    };

    // Act + Assert
    assert_eq!(cost("claude-sonnet-5-5", usage), micros(6_000_000));
}

#[test]
fn long_prompts_pay_the_higher_rates() {
    // Arrange: Haiku 5.5. The prompt counts input and cache reads.
    let long = Usage {
        input_tokens: 90_000,
        cache_read_tokens: 20_000,
        output_tokens: 1_000,
        ..Usage::ANTHROPIC_ZERO
    };
    let at_threshold = Usage {
        input_tokens: 100_000,
        ..Usage::ANTHROPIC_ZERO
    };

    // Act + Assert: 90000×0.5 + 20000×0.05 + 1000×2.5 = 48,500 µ$.
    assert_eq!(cost("claude-haiku-5-5", long), micros(48_500));
    // Exactly 100,000 is not "over": 100000×0.1 = 10,000 µ$.
    assert_eq!(cost("claude-haiku-5-5", at_threshold), micros(10_000));
}

#[test]
fn requests_the_catalog_cannot_price_are_unpriced_never_free() {
    // Arrange
    let tokens = Usage {
        input_tokens: 10,
        output_tokens: 10,
        ..Usage::ANTHROPIC_ZERO
    };
    let with = |change: fn(&mut Usage)| {
        let mut usage = tokens;
        change(&mut usage);
        usage
    };
    let cases = [
        (Some("claude-opus-9"), tokens, Unpriced::UnknownModel),
        (Some("invalid"), tokens, Unpriced::UnknownModel),
        (None, tokens, Unpriced::UnknownModel),
        (
            Some("claude-opus-5-5"),
            with(|u| anthropic(u).service_tier = Some(ServiceTier::Priority)),
            Unpriced::PriorityTier,
        ),
        (
            Some("claude-opus-5-5"),
            with(|u| anthropic(u).service_tier = Some(ServiceTier::Unknown)),
            Unpriced::UnknownDimension,
        ),
        (
            Some("claude-opus-5-5"),
            with(|u| anthropic(u).inference_geo = Some(InferenceGeo::Unknown)),
            Unpriced::UnknownDimension,
        ),
        (
            Some("claude-opus-5-5"),
            with(|u| anthropic(u).speed = Some(Speed::Unknown)),
            Unpriced::UnknownDimension,
        ),
        (
            Some("claude-haiku-4-5"),
            with(|u| anthropic(u).inference_geo = Some(InferenceGeo::Us)),
            Unpriced::UnsupportedFeature,
        ),
        (
            Some("claude-sonnet-5-5"),
            with(|u| anthropic(u).speed = Some(Speed::Fast)),
            Unpriced::UnsupportedFeature,
        ),
        (
            Some("claude-haiku-4-5"),
            with(|u| u.cache_read_tokens = 200_000),
            Unpriced::PromptBeyondContextWindow,
        ),
    ];

    for (model, usage, expected) in cases {
        // Act
        let priced = book(vec![]).price(model, &usage, AT);

        // Assert
        assert_eq!(priced, Priced::Unpriced(expected), "{model:?} {usage:?}");
    }
}

#[test]
fn absurd_counts_are_unpriced_rather_than_wrapping() {
    // Arrange
    let usage = Usage {
        output_tokens: u64::MAX,
        ..Usage::ANTHROPIC_ZERO
    };

    // Act + Assert
    assert_eq!(
        cost("claude-opus-5-5", usage),
        Priced::Unpriced(Unpriced::Overflow)
    );
}

#[test]
fn a_model_not_yet_in_force_is_unpriced() {
    // Arrange: the built-in entries start on 2026-11-05.
    let usage = Usage {
        input_tokens: 1,
        ..Usage::ANTHROPIC_ZERO
    };
    let before = utc_datetime!(2026-11-04 23:59:59);

    // Act + Assert
    assert_eq!(
        book(vec![]).price(Some("claude-opus-5-5"), &usage, before),
        Priced::Unpriced(Unpriced::UnknownModel)
    );
}

// --- overrides ---

fn one_million_input() -> Usage {
    reported(Usage {
        input_tokens: 1_000_000,
        ..Usage::ANTHROPIC_ZERO
    })
}

#[test]
fn a_model_override_replaces_the_rates() {
    // Arrange
    let negotiated = PriceOverride::new(
        7,
        Some("claude-opus-5-5".to_string()),
        AT,
        Some(rates("2", "10")),
        0,
    )
    .unwrap();

    // Act
    let priced = book(vec![negotiated]).price(Some("claude-opus-5-5"), &one_million_input(), AT);

    // Assert
    assert_eq!(
        priced,
        Priced::Cost {
            amount: Micros::new(2_000_000),
            override_version: Some(7),
            notes: PriceNotes::NONE,
        }
    );
}

#[test]
fn an_override_matches_any_id_of_the_model() {
    // Arrange: set on the alias, reported as the dated snapshot.
    let negotiated = PriceOverride::new(
        1,
        Some("claude-haiku-4-5".to_string()),
        AT,
        Some(rates("0.5", "2")),
        0,
    )
    .unwrap();

    // Act
    let priced = book(vec![negotiated]).price(
        Some("claude-haiku-4-5-20251001"),
        &reported(Usage {
            input_tokens: 100_000,
            ..Usage::ANTHROPIC_ZERO
        }),
        AT,
    );

    // Assert
    assert!(matches!(priced, Priced::Cost { amount, .. } if amount == Micros::new(50_000)));
}

#[test]
fn an_organisation_discount_applies_to_the_whole_cost() {
    // Arrange: 10% off; input plus one web search.
    let base = one_million_input();
    let usage = Usage {
        detail: UsageDetail::Anthropic(AnthropicUsage {
            web_search_requests: 1,
            ..*base.anthropic().unwrap()
        }),
        ..base
    };

    // Act
    let priced = book(vec![org_wide(3, 100_000)]).price(Some("claude-opus-5-5"), &usage, AT);

    // Assert: ($4 + $0.01) × 0.9.
    assert_eq!(
        priced,
        Priced::Cost {
            amount: Micros::new(3_609_000),
            override_version: Some(3),
            notes: PriceNotes::NONE,
        }
    );
}

#[test]
fn a_model_override_wins_over_an_organisation_one_without_stacking() {
    // Arrange
    let specific = PriceOverride::new(
        9,
        Some("claude-opus-5-5".to_string()),
        AT,
        Some(rates("3", "15")),
        0,
    )
    .unwrap();

    // Act
    let priced = book(vec![org_wide(8, 500_000), specific]).price(
        Some("claude-opus-5-5"),
        &one_million_input(),
        AT,
    );

    // Assert
    assert_eq!(
        priced,
        Priced::Cost {
            amount: Micros::new(3_000_000),
            override_version: Some(9),
            notes: PriceNotes::NONE,
        }
    );
}

#[test]
fn the_latest_override_in_force_is_used() {
    // Arrange
    let later = utc_datetime!(2026-12-01 00:00);
    let old = org_wide(1, 100_000);
    let new = PriceOverride::new(2, None, later, None, 200_000).unwrap();
    let book = book(vec![new, old]);

    // Act
    let before = book.price(Some("claude-opus-5-5"), &one_million_input(), AT);
    let after = book.price(Some("claude-opus-5-5"), &one_million_input(), later);

    // Assert
    assert_eq!(
        before,
        Priced::Cost {
            amount: Micros::new(3_600_000),
            override_version: Some(1),
            notes: PriceNotes::NONE,
        }
    );
    assert_eq!(
        after,
        Priced::Cost {
            amount: Micros::new(3_200_000),
            override_version: Some(2),
            notes: PriceNotes::NONE,
        }
    );
}

#[test]
fn invalid_overrides_are_rejected() {
    assert_eq!(
        PriceOverride::new(1, None, AT, None, 1_000_000),
        Err(OverrideError::Discount)
    );
    assert_eq!(
        PriceOverride::new(1, None, AT, None, -1),
        Err(OverrideError::Discount)
    );
    assert_eq!(
        PriceOverride::new(1, None, AT, Some(rates("0", "1")), 0),
        Err(OverrideError::Rate)
    );
    assert_eq!(
        PriceOverride::new(1, None, AT, Some(rates("1", "1000.000001")), 0),
        Err(OverrideError::Rate)
    );
    assert!(PriceOverride::new(1, None, AT, Some(rates("1", "1000")), 0).is_ok());
}

// --- reservation and limits ---

fn estimate(input_tokens: u64, output_tokens: u64, web_searches: u64) -> Estimate {
    Estimate {
        input_tokens,
        output_tokens,
        web_searches,
        web_fetches: 0,
    }
}

#[test]
fn reservation_prices_every_dimension_at_its_dearest() {
    // Arrange: Opus 5.5. Input at the 1h cache-write rate ($8), and
    // both multipliers (×2 fast, ×1.1 us): $17.60 in, $44 out per M.
    let estimate = estimate(1_000, 2_000, 2);

    // Act
    let reserved = book(vec![]).reservation(Some("claude-opus-5-5"), &estimate, AT);

    // Assert: 17,600 + 88,000 + 2 searches × 10,000 µ$.
    assert_eq!(reserved, Ok(Micros::new(125_600)));
}

#[test]
fn reservation_for_an_unknown_model_uses_the_dearest_catalog_rates() {
    // Arrange: Fable's $20 1h cache write and $50 output, ×2 ×1.1.
    let estimate = estimate(1_000, 1_000, 0);

    // Act
    let reserved = book(vec![]).reservation(Some("gpt-9"), &estimate, AT);

    // Assert: 1000×44 + 1000×110.
    assert_eq!(reserved, Ok(Micros::new(154_000)));
    assert_eq!(
        book(vec![]).reservation(None, &estimate, AT),
        Ok(Micros::new(154_000))
    );
}

#[test]
fn reservation_uses_long_prompt_rates_past_the_threshold() {
    // Arrange: Haiku 5.5 long rates, $1 1h writes and $2.50 out, ×1.1.
    let estimate = estimate(150_000, 1_000, 0);

    // Act
    let reserved = book(vec![]).reservation(Some("claude-haiku-5-5"), &estimate, AT);

    // Assert: 150000×1.1 + 1000×2.75.
    assert_eq!(reserved, Ok(Micros::new(167_750)));
}

#[test]
fn reservation_applies_the_organisation_discount() {
    // Act
    let reserved = book(vec![org_wide(1, 500_000)]).reservation(
        Some("claude-opus-5-5"),
        &estimate(1_000, 2_000, 2),
        AT,
    );

    // Assert
    assert_eq!(reserved, Ok(Micros::new(62_800)));
}

#[test]
fn reservation_for_an_unknown_model_ignores_overrides() {
    // Arrange: settlement may pick a different, model-specific override.
    let cheap =
        PriceOverride::new(1, None, AT, Some(rates("0.000001", "0.000001")), 900_000).unwrap();

    // Act
    let reserved = book(vec![cheap]).reservation(Some("gpt-9"), &estimate(1_000, 1_000, 0), AT);

    // Assert: the full dearest-catalog price, as without overrides.
    assert_eq!(reserved, Ok(Micros::new(154_000)));
}

#[test]
fn reservation_uses_long_prompt_rates_near_the_threshold() {
    // Arrange: Haiku 5.5's threshold is 100,000. An estimate is only an
    // estimate, so within 25% of it the dearer rates apply.
    let near = estimate(80_000, 1_000, 0);
    let far = estimate(70_000, 1_000, 0);

    // Act
    let book = book(vec![]);
    let near = book.reservation(Some("claude-haiku-5-5"), &near, AT);
    let far = book.reservation(Some("claude-haiku-5-5"), &far, AT);

    // Assert: 80000×1.1 + 1000×2.75; and 70000×0.22 + 1000×0.55.
    assert_eq!(near, Ok(Micros::new(90_750)));
    assert_eq!(far, Ok(Micros::new(15_950)));
}

#[test]
fn reservation_reports_overflow() {
    // Act
    let reserved = book(vec![]).reservation(
        Some("claude-opus-5-5"),
        &estimate(u64::MAX, u64::MAX, 0),
        AT,
    );

    // Assert
    assert_eq!(reserved, Err(Unpriced::Overflow));
}

#[test]
fn reservation_includes_priced_web_fetches() {
    // Arrange: a catalog where fetches cost $1 per 1,000.
    let text = include_str!("../../catalog/anthropic.toml").replace(
        r#"web_fetch_per_thousand = "0""#,
        r#"web_fetch_per_thousand = "1""#,
    );
    let book = PriceBook::new(Arc::new(Catalog::from_toml(&text).unwrap()), vec![]);
    let estimate = Estimate {
        web_fetches: 10,
        ..estimate(0, 0, 0)
    };

    // Act + Assert: 10 × $0.001.
    assert_eq!(
        book.reservation(Some("claude-opus-5-5"), &estimate, AT),
        Ok(Micros::new(10_000))
    );
}

#[test]
fn limits_come_from_the_model_or_the_largest_in_the_catalog() {
    // Act
    let haiku = book(vec![]).limits(Some("claude-haiku-4-5"), AT);
    let unknown = book(vec![]).limits(Some("gpt-9"), AT);

    // Assert
    assert_eq!(
        haiku,
        Limits {
            context_window: 200_000,
            max_output: 64_000
        }
    );
    assert_eq!(
        unknown,
        Limits {
            context_window: 1_000_000,
            max_output: 128_000
        }
    );
}

#[test]
fn unpriced_reasons_have_stable_names() {
    assert_eq!(Unpriced::UnknownModel.as_str(), "unknown_model");
    assert_eq!(Unpriced::Overflow.as_str(), "overflow");
}
