//! Configured prices under the `ollama` quirk ([`NameMatch::Ollama`]): a
//! name Ollama resolves to a listed model is priced as that model, never
//! at a cheaper `default_model`.

use std::sync::Arc;

use time::macros::utc_datetime;

use super::*;
use crate::{
    model_name::NameMatch,
    pricing::{Catalog, ConfiguredPrice},
    usage::UsageDetail,
};

const AT: UtcDateTime = utc_datetime!(2026-11-15 12:00);
const LISTED: &str = "llama3.1:latest";

/// Every spelling Ollama 0.40.16 served as `llama3.1:latest`.
const ALIASES: [&str; 8] = [
    "llama3.1",
    "LLAMA3.1:latest",
    "Llama3.1",
    "library/llama3.1:latest",
    "registry.ollama.ai/library/llama3.1:latest",
    "llama3.1:latest",
    "https://registry.ollama.ai/library/llama3.1",
    "HTTP://registry.ollama.ai/library/llama3.1:latest",
];

fn price(input: &str, output: &str, max_output: u64) -> ConfiguredPrice {
    ConfiguredPrice {
        input: Micros::parse_usd(input).unwrap(),
        output: Micros::parse_usd(output).unwrap(),
        context_window: 131_072,
        max_output,
    }
}

/// `llama3.1:latest` at $5 / $15 (8,192 out), and a free default (64 out).
fn book(names: NameMatch) -> PriceBook {
    let catalog = Catalog::configured(
        "ollama",
        [(LISTED.to_owned(), price("5", "15", 8_192))],
        Some(price("0", "0", 64)),
        names,
    )
    .expect("prices");
    PriceBook::new(Arc::new(catalog), Vec::new())
}

fn usage() -> Usage {
    Usage {
        input_tokens: 1_000,
        output_tokens: 1_000,
        detail: UsageDetail::OpenAi(OpenAiUsage::ZERO),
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

/// $5 × 1,000 + $15 × 1,000 per million tokens.
const LISTED_COST: Priced = Priced::Cost {
    amount: Micros::new(20_000),
    override_version: None,
    notes: PriceNotes::NONE,
};

#[test]
fn every_ollama_alias_of_a_listed_model_is_priced_as_that_model() {
    // Arrange
    let book = book(NameMatch::Ollama);
    let listed_reservation = book.reservation(Some(LISTED), &estimate(), AT);

    for alias in ALIASES {
        // Act
        let settled = book.price_for(Some(alias), Some(alias), &usage(), AT);
        let echoed_listed = book.price_for(Some(alias), Some(LISTED), &usage(), AT);
        let reservation = book.reservation(Some(alias), &estimate(), AT);
        let limits = book.limits(Some(alias), AT);

        // Assert
        assert_eq!(settled, LISTED_COST, "{alias}");
        assert_eq!(echoed_listed, LISTED_COST, "{alias}");
        assert_eq!(reservation, listed_reservation, "{alias}");
        assert_eq!(limits.max_output, 8_192, "{alias}: never the default's cap");
        assert!(book.catalog().lists(alias, AT.date()), "{alias}");
    }
}

#[test]
fn a_different_ollama_model_still_takes_the_default() {
    // Arrange
    let book = book(NameMatch::Ollama);

    for other in ["llama3.1:8b", "acme/llama3.1", "llama3.2", "mistral"] {
        // Act
        let settled = book.price_for(Some(other), Some(other), &usage(), AT);

        // Assert: the free default.
        assert!(
            matches!(settled, Priced::Cost { amount, notes, .. }
                if amount == Micros::ZERO && notes.configured_free),
            "{other}: {settled:?}"
        );
        assert_eq!(book.limits(Some(other), AT).max_output, 64, "{other}");
    }
}

#[test]
fn exact_matching_leaves_aliases_to_the_default() {
    // Arrange: a vLLM-style provider (no quirk) matches names exactly.
    let book = book(NameMatch::Exact);

    // Act
    let alias = book.price_for(Some("Llama3.1"), Some("Llama3.1"), &usage(), AT);

    // Assert
    assert!(matches!(alias, Priced::Cost { amount, .. } if amount == Micros::ZERO));
    assert_eq!(
        book.price_for(Some(LISTED), Some(LISTED), &usage(), AT),
        LISTED_COST
    );
}

#[test]
fn two_listed_names_for_one_ollama_model_are_refused() {
    // Act
    let refused = Catalog::configured(
        "ollama",
        [
            (LISTED.to_owned(), price("5", "15", 8_192)),
            ("Llama3.1".to_owned(), price("0", "0", 64)),
        ],
        None,
        NameMatch::Ollama,
    );
    let exact = Catalog::configured(
        "vllm",
        [
            (LISTED.to_owned(), price("5", "15", 8_192)),
            ("Llama3.1".to_owned(), price("0", "0", 64)),
        ],
        None,
        NameMatch::Exact,
    );

    // Assert
    assert!(
        matches!(refused, Err(CatalogError::InvalidModel { problem, .. })
            if problem == "two listed names are the same model"),
        "{refused:?}"
    );
    assert!(exact.is_ok());
}
