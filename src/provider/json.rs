//! Pieces shared by the JSON readers of each wire format: the streaming
//! request-body readers ([`super::anthropic::facts`], [`super::openai::facts`])
//! and the lenient response-usage readers.

use std::{borrow::Cow, fmt};

use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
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

/// Whether serde_json refused a raw value holding an object whose first
/// key is its private raw-value key (`$serde_json::private::RawValue`,
/// [`RESERVED_RAW_VALUE_KEY`]). serde_json 1.0.157 refuses that key at any
/// depth (RUSTSEC-2026-0649); only a client puts it in a body. Its own
/// wording, pinned by a test.
pub(crate) fn is_reserved_raw_value_key(error: &serde_json::Error) -> bool {
    error
        .to_string()
        .starts_with("unsupported nesting of RawValue")
}

/// serde_json's private raw-value key, which no raw value may hold as an
/// object's first key.
#[cfg(test)]
pub(crate) const RESERVED_RAW_VALUE_KEY: &str = "$serde_json::private::RawValue";

/// A payload in the shape of RUSTSEC-2026-0650 as we understand it:
/// serde_json's reserved key chained through strings, `links` times, each
/// link 120 arrays deep, so a `serde_json::Value` built from it before
/// 1.0.157 restarted its 128-level limit at every link. Neither request
/// parser nor the rewrite builds a `Value`.
#[cfg(test)]
pub(crate) fn reserved_key_chain(links: usize) -> String {
    let mut inner = "0".to_owned();
    for _ in 0..links {
        let quoted = serde_json::to_string(&inner).expect("a string");
        inner = format!(
            "{}{{\"{RESERVED_RAW_VALUE_KEY}\":{quoted}}}{}",
            "[".repeat(120),
            "]".repeat(120)
        );
    }
    inner
}

/// A field value. `null` and absence are `None` around it (`Option<Scalar>`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Scalar {
    Number(serde_json::Number),
    Text(String),
    /// A boolean, object or array; its contents are skipped.
    Other,
}

impl<'de> Deserialize<'de> for Scalar {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(ScalarVisitor)
    }
}

struct ScalarVisitor;

impl<'de> Visitor<'de> for ScalarVisitor {
    type Value = Scalar;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("any JSON value")
    }

    fn visit_u64<E>(self, value: u64) -> Result<Scalar, E> {
        Ok(Scalar::Number(value.into()))
    }

    fn visit_i64<E>(self, value: i64) -> Result<Scalar, E> {
        Ok(Scalar::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> Result<Scalar, E> {
        Ok(serde_json::Number::from_f64(value).map_or(Scalar::Other, Scalar::Number))
    }

    fn visit_str<E>(self, value: &str) -> Result<Scalar, E> {
        Ok(Scalar::Text(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> Result<Scalar, E> {
        Ok(Scalar::Text(value))
    }

    fn visit_bool<E>(self, _: bool) -> Result<Scalar, E> {
        Ok(Scalar::Other)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Scalar, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(Scalar::Other)
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Scalar, A::Error> {
        while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
        Ok(Scalar::Other)
    }
}

/// A count read leniently from a response: the count, and whether it was
/// exact. A fraction is rounded up and inexact; `None` for anything that is
/// not a finite, non-negative number. A float `u64` can't hold saturates to
/// `u64::MAX` and is inexact.
pub(crate) fn read_count(value: &Scalar) -> Option<(u64, bool)> {
    let Scalar::Number(number) = value else {
        return None;
    };
    if let Some(count) = number.as_u64() {
        return Some((count, true));
    }
    /// 2^64: the first float `u64` can't hold.
    const BEYOND_U64: f64 = 18_446_744_073_709_551_616.0;
    let float = number.as_f64().filter(|f| f.is_finite() && *f >= 0.0)?;
    // `as` saturates, so huge floats cannot wrap; a saturated one is inexact.
    Some((
        float.ceil() as u64,
        float.fract() == 0.0 && float < BEYOND_U64,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::value::RawValue;

    fn scalar(json: &str) -> Option<Scalar> {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn scalar_reads_numbers_and_text_and_skips_everything_else() {
        // Arrange
        let cases = [
            ("null", None),
            ("7", Some(Scalar::Number(7_u64.into()))),
            ("-7", Some(Scalar::Number((-7_i64).into()))),
            ("2.5", serde_json::Number::from_f64(2.5).map(Scalar::Number)),
            (r#""fast""#, Some(Scalar::Text("fast".to_string()))),
            (
                r#""esc\"aped""#,
                Some(Scalar::Text("esc\"aped".to_string())),
            ),
            ("true", Some(Scalar::Other)),
            ("[1,[2],{\"a\":3}]", Some(Scalar::Other)),
            ("{\"a\":{\"b\":[1]}}", Some(Scalar::Other)),
        ];

        for (json, expected) in cases {
            // Act + Assert
            assert_eq!(scalar(json), expected, "{json}");
        }
    }

    #[test]
    fn counts_are_read_leniently_and_fractions_rounded_up() {
        // Arrange: (json, expected)
        let cases = [
            ("7", Some((7, true))),
            ("5.0", Some((5, true))),
            ("5.2", Some((6, false))),
            ("1e30", Some((u64::MAX, false))),
            ("18446744073709551615", Some((u64::MAX, true))),
            ("18446744073709551616", Some((u64::MAX, false))),
            ("-1", None),
            ("-0.5", None),
            (r#""7""#, None),
            ("[7]", None),
        ];

        for (json, expected) in cases {
            // Act
            let read = scalar(json).as_ref().and_then(read_count);

            // Assert
            assert_eq!(read, expected, "{json}");
        }
    }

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
    fn the_reserved_key_check_matches_serde_json_wording() {
        // Arrange: the key as an object's first key, nested, and escaped.
        let key = RESERVED_RAW_VALUE_KEY;
        let refused = [
            format!(r#"{{"{key}":1}}"#),
            format!(r#"[{{"a":{{"{key}":"x"}}}}]"#),
            r#"{"\u0024serde_json::private::RawValue":1}"#.to_owned(),
        ];
        // Not first, longer, or only a value: accepted.
        let accepted = [
            format!(r#"{{"a":1,"{key}":1}}"#),
            format!(r#"{{"{key}x":1}}"#),
            format!(r#"["{key}"]"#),
        ];

        // Act
        let errors = refused
            .iter()
            .map(|json| serde_json::from_str::<&RawValue>(json).unwrap_err());
        let broken = serde_json::from_str::<&RawValue>("[1,").unwrap_err();

        // Assert: pins the error text the check relies on.
        for error in errors {
            assert!(is_reserved_raw_value_key(&error), "{error}");
        }
        assert!(!is_reserved_raw_value_key(&broken), "{broken}");
        for json in &accepted {
            assert!(serde_json::from_str::<&RawValue>(json).is_ok(), "{json}");
        }
    }

    #[test]
    fn serde_json_refuses_the_deep_input_advisory_s_shape() {
        // Arrange: 12 links, 1,452 levels in all.
        let chain = reserved_key_chain(12);

        // Act
        let value = serde_json::from_str::<serde_json::Value>(&chain).unwrap_err();

        // Assert: 1.0.157 refuses it before following a link; an older
        // serde_json, which followed them, fails here.
        assert!(is_reserved_raw_value_key(&value), "{value}");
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
