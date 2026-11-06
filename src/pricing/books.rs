//! Price books by provider: each provider's base catalog, and one org's
//! book for each provider that has one.
//!
//! A provider with no catalog has no book, and a missing book is never $0:
//! admission refuses a request it can't price (see `store::gate`).

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use super::{Catalog, PriceBook, PriceOverride};

/// The base catalog of every provider that has one, by provider slug (the
/// catalog's own [`Catalog::provider`]). Only `anthropic` has one today.
#[derive(Debug, Clone, Default)]
pub struct Catalogs(BTreeMap<String, Arc<Catalog>>);

impl Catalogs {
    /// Keyed by each catalog's provider; a later catalog for the same
    /// provider replaces an earlier one.
    #[must_use]
    pub fn new(catalogs: impl IntoIterator<Item = Arc<Catalog>>) -> Self {
        Self(
            catalogs
                .into_iter()
                .map(|catalog| (catalog.provider().to_owned(), catalog))
                .collect(),
        )
    }

    /// `provider`'s base catalog, if it has one.
    #[must_use]
    pub fn get(&self, provider: &str) -> Option<&Arc<Catalog>> {
        self.0.get(provider)
    }

    /// Every catalog, in provider order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = &Arc<Catalog>> {
        self.0.values()
    }
}

/// One catalog alone, so `load_snapshot(&catalog)` keeps working.
impl From<&Arc<Catalog>> for Catalogs {
    fn from(catalog: &Arc<Catalog>) -> Self {
        Self::new([Arc::clone(catalog)])
    }
}

impl From<Arc<Catalog>> for Catalogs {
    fn from(catalog: Arc<Catalog>) -> Self {
        Self::new([catalog])
    }
}

impl From<&Catalogs> for Catalogs {
    fn from(catalogs: &Catalogs) -> Self {
        catalogs.clone()
    }
}

/// One org's price books, by provider slug: each provider's catalog with
/// that org's overrides for that provider, and nothing else.
#[derive(Debug, Clone, Default)]
pub struct PriceBooks(BTreeMap<String, Arc<PriceBook>>);

impl PriceBooks {
    /// Keyed by each book's catalog's provider.
    #[must_use]
    pub fn new(books: impl IntoIterator<Item = Arc<PriceBook>>) -> Self {
        Self(
            books
                .into_iter()
                .map(|book| (book.catalog().provider().to_owned(), book))
                .collect(),
        )
    }

    /// A book for every provider in `catalogs`, each with that provider's
    /// `overrides`. Overrides for a provider with no catalog have nowhere to
    /// apply and are left out: that provider has no book.
    #[must_use]
    pub fn build(catalogs: &Catalogs, mut overrides: HashMap<String, Vec<PriceOverride>>) -> Self {
        Self::new(catalogs.iter().map(|catalog| {
            let own = overrides.remove(catalog.provider()).unwrap_or_default();
            Arc::new(PriceBook::new(Arc::clone(catalog), own))
        }))
    }

    /// `provider`'s book, or `None` if it has none (it can't be priced).
    #[must_use]
    pub fn get(&self, provider: &str) -> Option<&Arc<PriceBook>> {
        self.0.get(provider)
    }

    /// The providers with a book, in order.
    pub fn providers(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use time::macros::utc_datetime;

    use super::*;

    fn anthropic() -> Arc<Catalog> {
        Arc::new(Catalog::built_in().expect("catalog"))
    }

    /// The built-in catalog's prices, under another provider's name.
    fn renamed(provider: &str) -> Arc<Catalog> {
        let text = include_str!("../../catalog/anthropic.toml").replacen(
            "provider = \"anthropic\"",
            &format!("provider = \"{provider}\""),
            1,
        );
        Arc::new(Catalog::from_toml(&text).expect("catalog"))
    }

    fn discount(version: i64) -> PriceOverride {
        PriceOverride::new(version, None, utc_datetime!(2026-01-01 0:00), None, 100_000)
            .expect("override")
    }

    #[test]
    fn each_provider_gets_its_own_catalog_and_only_its_own_overrides() {
        // Arrange
        let catalogs = Catalogs::new([anthropic(), renamed("bedrock")]);
        let overrides = HashMap::from([
            ("anthropic".to_owned(), vec![discount(1)]),
            ("bedrock".to_owned(), vec![discount(2), discount(3)]),
        ]);

        // Act
        let books = PriceBooks::build(&catalogs, overrides);

        // Assert
        let anthropic = books.get("anthropic").expect("anthropic book");
        let bedrock = books.get("bedrock").expect("bedrock book");
        assert_eq!(anthropic.catalog().provider(), "anthropic");
        assert_eq!(bedrock.catalog().provider(), "bedrock");
        assert_eq!(anthropic.overrides(), [discount(1)]);
        assert_eq!(bedrock.overrides(), [discount(2), discount(3)]);
    }

    #[test]
    fn a_provider_without_a_catalog_has_no_book_even_with_overrides() {
        // Arrange
        let overrides = HashMap::from([("ollama".to_owned(), vec![discount(1)])]);

        // Act
        let books = PriceBooks::build(&Catalogs::from(anthropic()), overrides);

        // Assert
        assert!(books.get("ollama").is_none());
        assert_eq!(books.providers().collect::<Vec<_>>(), ["anthropic"]);
        assert!(books.get("anthropic").expect("book").overrides().is_empty());
    }

    #[test]
    fn no_catalogs_means_no_books() {
        // Act
        let books = PriceBooks::build(&Catalogs::default(), HashMap::new());

        // Assert
        assert!(books.get("anthropic").is_none());
    }

    #[test]
    fn one_catalog_converts_to_catalogs_keyed_by_its_provider() {
        // Arrange
        let catalog = anthropic();

        // Act
        let catalogs = Catalogs::from(&catalog);

        // Assert
        assert!(Arc::ptr_eq(
            catalogs.get("anthropic").expect("catalog"),
            &catalog
        ));
        assert!(catalogs.get("openai").is_none());
    }
}
