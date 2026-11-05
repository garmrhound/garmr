//! Model providers: who serves a request and prices it.
//!
//! Only Anthropic exists today; Bedrock, Vertex AI and open models come
//! later. Prices, price overrides and spend are keyed by provider and
//! model, because the same model has different IDs and prices on each.

/// The provider Garmr serves today.
pub const ANTHROPIC: &str = "anthropic";
/// Longest provider slug (the `*_provider_format` CHECKs in `migrations/`).
const MAX_LEN: usize = 32;

/// Whether `slug` is a valid provider name: a lowercase letter, then
/// lowercase letters, digits, `_` or `-`, up to 32 characters. The same
/// rule as the database's `*_provider_format` CHECKs.
#[must_use]
pub fn is_valid(slug: &str) -> bool {
    let mut bytes = slug.bytes();
    slug.len() <= MAX_LEN
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_' || byte == b'-'
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_slugs_match_the_database_rule() {
        for (slug, valid) in [
            ("anthropic", true),
            ("bedrock", true),
            ("vertex-ai", true),
            ("open_models", true),
            ("a", true),
            ("Anthropic", false),
            ("", false),
            ("9lives", false),
            ("a b", false),
            ("é", false),
        ] {
            assert_eq!(is_valid(slug), valid, "{slug}");
        }
        assert!(is_valid(&"a".repeat(32)));
        assert!(!is_valid(&"a".repeat(33)));
    }
}
