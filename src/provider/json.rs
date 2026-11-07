//! Pieces shared by the streaming request-body readers of each wire format
//! ([`super::anthropic::facts`], [`super::openai::facts`]).

use std::{borrow::Cow, fmt};

use serde::{
    Deserialize, Deserializer,
    de::{self, Visitor},
};

/// A key, borrowed from the body unless it had escapes. Keys are compared
/// after JSON unescaping, so `"model"` is seen as `model`.
pub(crate) struct Name<'de>(pub(crate) Cow<'de, str>);

impl<'de> Deserialize<'de> for Name<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct NameVisitor;
        impl<'de> Visitor<'de> for NameVisitor {
            type Value = Name<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }
            fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Name<'de>, E> {
                Ok(Name(Cow::Borrowed(value)))
            }
            fn visit_str<E: de::Error>(self, value: &str) -> Result<Name<'de>, E> {
                Ok(Name(Cow::Owned(value.to_owned())))
            }
        }
        deserializer.deserialize_str(NameVisitor)
    }
}

/// Whether `key` differs from `name` but could be read as it by an upstream
/// that matches keys case-insensitively, as Go's `encoding/json` does
/// (Ollama, and others), where the last match wins.
///
/// The rule is deliberately wider than Unicode simple case folding: `key`
/// has as many characters as `name`, and each is either the same ASCII
/// letter in any case or any non-ASCII character (which might fold to it,
/// as the Kelvin sign `K` folds to `k` and `ſ` to `s`). `name` is ASCII.
pub(crate) fn is_lookalike(key: &str, name: &str) -> bool {
    /// UTF-8 needs at most 4 bytes a character.
    const MAX_UTF8_LEN: usize = 4;
    key != name
        && key.len() <= name.len() * MAX_UTF8_LEN
        && key.chars().count() == name.len()
        && key
            .chars()
            .zip(name.chars())
            .all(|(k, n)| !k.is_ascii() || k.eq_ignore_ascii_case(&n))
}

/// Whether serde_json stopped at its 128 levels of nesting. Its own
/// wording: it is the only error that reaches past that depth.
pub(crate) fn is_too_deep(error: &serde_json::Error) -> bool {
    error.to_string().starts_with("recursion limit exceeded")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_depth_check_matches_serde_json_wording() {
        // Arrange: serde_json stops at 128 levels.
        let deep = format!("{}0{}", "[".repeat(200), "]".repeat(200));

        // Act
        let too_deep = serde_json::from_str::<serde_json::Value>(&deep).unwrap_err();
        let broken = serde_json::from_str::<serde_json::Value>("[1,").unwrap_err();

        // Assert: pins the error text the check relies on.
        assert!(is_too_deep(&too_deep), "{too_deep}");
        assert!(!is_too_deep(&broken), "{broken}");
    }

    #[test]
    fn an_other_case_spelling_is_a_lookalike() {
        for key in ["MAX_TOKENS", "Max_Tokens", "max_tokenS"] {
            assert!(is_lookalike(key, "max_tokens"), "{key}");
        }
        assert!(is_lookalike("N", "n"));
        assert!(is_lookalike("Type", "type"));
    }

    #[test]
    fn a_non_ascii_character_that_might_fold_is_a_lookalike() {
        // Kelvin sign (folds to k), long s (folds to s), and one that doesn't.
        assert!(is_lookalike("max_to\u{212A}ens", "max_tokens"));
        assert!(is_lookalike("\u{17F}tream", "stream"));
        assert!(
            is_lookalike("\u{e9}", "n"),
            "wider than folding, on purpose"
        );
    }

    #[test]
    fn the_name_itself_and_other_keys_are_not_lookalikes() {
        assert!(!is_lookalike("max_tokens", "max_tokens"));
        assert!(!is_lookalike("max_token", "max_tokens"));
        assert!(
            !is_lookalike("mod\u{e8}le", "model"),
            "one character too many"
        );
        assert!(!is_lookalike("nn", "n"));
        assert!(!is_lookalike("tipe", "type"));
    }
}
