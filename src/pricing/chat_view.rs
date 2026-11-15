//! Read-only views of OpenAI Chat prices, for the admin catalog view: what
//! a model is listed as, beyond what pricing itself needs.

use time::Date;

use super::{ChatModel, ChatPrices, ChatTier};
use crate::usage::OpenAiServiceTier;

impl ChatPrices {
    /// Every listed entry in force on `day`, one per model (by name): the
    /// latest that has started.
    pub fn models_on(&self, day: Date) -> impl Iterator<Item = &ChatModel> {
        self.models.iter().filter(move |candidate| {
            !self.models.iter().any(|other| {
                other.name == candidate.name
                    && other.effective_from <= day
                    && other.effective_from > candidate.effective_from
            }) && candidate.effective_from <= day
        })
    }

    /// The self-hosted default for models it doesn't list, if any.
    #[must_use]
    pub fn default_model(&self) -> Option<&ChatModel> {
        self.default_model.as_ref()
    }
}

impl ChatModel {
    /// Every ID a response may report for this model.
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

    /// Each tier it lists, in the order of [`OpenAiServiceTier`].
    pub fn tiers(&self) -> impl Iterator<Item = (OpenAiServiceTier, &ChatTier)> {
        self.tiers.iter().map(|(name, tier)| (*name, tier))
    }
}

#[cfg(test)]
mod tests {
    use crate::pricing::Catalog;
    use time::macros::date;

    #[test]
    fn the_openai_catalog_lists_each_model_once_with_its_tiers() {
        // Arrange
        let catalog = Catalog::built_in_named("openai").expect("catalog");
        let prices = catalog.chat().expect("chat prices");

        // Act
        let models: Vec<_> = prices.models_on(date!(2026 - 11 - 15)).collect();

        // Assert
        let mut names: Vec<&str> = models.iter().map(|model| model.name()).collect();
        names.dedup();
        assert_eq!(names.len(), models.len(), "one entry per model");
        let astra = models
            .iter()
            .find(|model| model.ids().iter().any(|id| id == "gpt-6-astra"))
            .expect("astra");
        assert!(astra.tiers().any(|(tier, _)| tier.as_str() == "default"));
        assert!(astra.context_window() >= astra.max_output());
        assert_eq!(prices.default_model(), None);
    }

    #[test]
    fn nothing_is_in_force_before_its_date() {
        // Arrange
        let catalog = Catalog::built_in_named("openai").expect("catalog");

        // Act
        let early = catalog
            .chat()
            .expect("chat")
            .models_on(date!(2000 - 01 - 01))
            .count();

        // Assert
        assert_eq!(early, 0);
    }
}
