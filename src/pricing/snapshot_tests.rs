//! Dated snapshots in a hosted catalog: `<listed id>-YYYY-MM-DD` is priced
//! as the listed model, never as an unknown one.

use std::sync::Arc;

use time::macros::utc_datetime;

use super::*;
use crate::{
    pricing::{Catalog, ConfiguredPrice},
    usage::UsageDetail,
};

const AT: UtcDateTime = utc_datetime!(2026-11-08 12:00);
const ASTRA: &str = "gpt-6-astra";
const SNAPSHOT: &str = "gpt-6-astra-2026-11-01";

fn book() -> PriceBook {
    PriceBook::new(
        Arc::new(Catalog::built_in_named("openai").expect("catalog")),
        Vec::new(),
    )
}

fn usage() -> Usage {
    Usage {
        input_tokens: 1_000,
        output_tokens: 1_000,
        detail: UsageDetail::OpenAi(OpenAiUsage {
            service_tier: Some(OpenAiServiceTier::Default),
            ..OpenAiUsage::ZERO
        }),
        ..Usage::OPENAI_ZERO
    }
}

fn estimate() -> Estimate {
    Estimate {
        input_tokens: 1_000,
        output_tokens: 1_000,
        web_searches: 0,
        web_fetches: 0,
    }
}

#[test]
fn a_dated_snapshot_of_a_listed_model_is_listed_with_its_limits_and_reservation() {
    // Arrange
    let book = book();

    // Act + Assert
    assert!(book.catalog().lists(SNAPSHOT, AT.date()));
    assert_eq!(
        book.limits(Some(SNAPSHOT), AT),
        book.limits(Some(ASTRA), AT)
    );
    assert_eq!(
        book.reservation(Some(SNAPSHOT), &estimate(), AT),
        book.reservation(Some(ASTRA), &estimate(), AT)
    );
}

#[test]
fn a_dated_snapshot_in_the_response_is_priced_as_the_listed_model() {
    // Arrange
    let book = book();

    // Act
    let snapshot = book.price_for(Some(SNAPSHOT), Some(SNAPSHOT), &usage(), AT);
    let astra = book.price_for(Some(ASTRA), Some(ASTRA), &usage(), AT);

    // Assert
    assert!(matches!(snapshot, Priced::Cost { amount, .. } if amount > Micros::ZERO));
    assert_eq!(snapshot, astra);
}

#[test]
fn a_suffix_that_is_not_a_date_stays_unlisted() {
    // Arrange
    let book = book();

    // Act + Assert
    for name in [
        "gpt-6-astra-pro",
        "gpt-6-astra-2026-13-01",
        "gpt-6-astra-latest",
    ] {
        assert!(!book.catalog().lists(name, AT.date()), "{name}");
        assert_eq!(
            book.price(Some(name), &usage(), AT),
            Priced::Unpriced(Unpriced::UnknownModel),
            "{name}"
        );
    }
}

#[test]
fn configured_prices_take_no_snapshot_rule() {
    // Arrange: a self-hosted provider lists exact names only.
    let price = ConfiguredPrice {
        input: Micros::new(1_000_000),
        output: Micros::new(1_000_000),
        context_window: 8_192,
        max_output: 1_024,
    };
    let catalog = Catalog::configured(
        "vllm",
        [("qwen3".to_owned(), price)],
        None,
        crate::model_name::NameMatch::Exact,
    )
    .expect("prices");

    // Act + Assert
    assert!(!catalog.lists("qwen3-2026-11-01", AT.date()));
}
