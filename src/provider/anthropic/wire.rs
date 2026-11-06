//! Lean wire types for `usage`. They keep only what pricing needs and skip
//! everything else without building it in memory, so a large response
//! (up to the 8 MiB JSON cap) can't inflate into a large in-memory tree.

use std::{fmt, marker::PhantomData};

use serde::{
    Deserialize, Deserializer,
    de::{IgnoredAny, MapAccess, SeqAccess, Visitor},
};

/// A field value. `null` and absence are `None` around it (`Option<Scalar>`).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Scalar {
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

/// The two known count keys of a nested `usage` object.
pub(super) trait PairKeys {
    const FIRST: &'static str;
    const SECOND: &'static str;
}

/// `usage.cache_creation`.
pub(super) struct CacheCreationKeys;

impl PairKeys for CacheCreationKeys {
    const FIRST: &'static str = "ephemeral_5m_input_tokens";
    const SECOND: &'static str = "ephemeral_1h_input_tokens";
}

/// `usage.server_tool_use`.
pub(super) struct ServerToolKeys;

impl PairKeys for ServerToolKeys {
    const FIRST: &'static str = "web_search_requests";
    const SECOND: &'static str = "web_fetch_requests";
}

/// A nested object holding two known counts. Anything else in it is skipped,
/// but noted if it might be billable.
pub(super) struct PairCounts<K> {
    pub first: Option<Scalar>,
    pub second: Option<Scalar>,
    /// The value was not an object at all.
    pub not_object: bool,
    /// An unknown key held something other than `null` or `0` (possibly a
    /// billable count this version of Garmr doesn't know), or a known key
    /// appeared twice (a later value could hide an earlier count).
    pub unknown_nonzero: bool,
    keys: PhantomData<K>,
}

impl<K> PairCounts<K> {
    fn not_object() -> Self {
        Self {
            first: None,
            second: None,
            not_object: true,
            unknown_nonzero: false,
            keys: PhantomData,
        }
    }
}

impl<'de, K: PairKeys> Deserialize<'de> for PairCounts<K> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(PairVisitor(PhantomData))
    }
}

struct PairVisitor<K>(PhantomData<K>);

impl<'de, K: PairKeys> Visitor<'de> for PairVisitor<K> {
    type Value = PairCounts<K>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an object of counts")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<PairCounts<K>, A::Error> {
        let mut counts = PairCounts {
            not_object: false,
            ..PairCounts::not_object()
        };
        while let Some(key) = map.next_key::<String>()? {
            let value = map.next_value::<Option<Scalar>>()?;
            if key == K::FIRST {
                counts.unknown_nonzero |= counts.first.is_some();
                counts.first = value;
            } else if key == K::SECOND {
                counts.unknown_nonzero |= counts.second.is_some();
                counts.second = value;
            } else {
                counts.unknown_nonzero |= is_nonzero(value.as_ref());
            }
        }
        Ok(counts)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<PairCounts<K>, A::Error> {
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(PairCounts::not_object())
    }

    fn visit_str<E>(self, _: &str) -> Result<PairCounts<K>, E> {
        Ok(PairCounts::not_object())
    }

    fn visit_bool<E>(self, _: bool) -> Result<PairCounts<K>, E> {
        Ok(PairCounts::not_object())
    }

    fn visit_u64<E>(self, _: u64) -> Result<PairCounts<K>, E> {
        Ok(PairCounts::not_object())
    }

    fn visit_i64<E>(self, _: i64) -> Result<PairCounts<K>, E> {
        Ok(PairCounts::not_object())
    }

    fn visit_f64<E>(self, _: f64) -> Result<PairCounts<K>, E> {
        Ok(PairCounts::not_object())
    }
}

fn is_nonzero(value: Option<&Scalar>) -> bool {
    match value {
        None => false,
        Some(Scalar::Number(number)) => number.as_f64() != Some(0.0),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scalar(json: &str) -> Option<Scalar> {
        serde_json::from_str(json).unwrap()
    }

    fn pair(json: &str) -> PairCounts<ServerToolKeys> {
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
    fn pair_reads_its_two_keys() {
        // Act
        let counts = pair(r#"{"web_fetch_requests":2,"web_search_requests":1}"#);

        // Assert
        assert_eq!(counts.first, Some(Scalar::Number(1_u64.into())));
        assert_eq!(counts.second, Some(Scalar::Number(2_u64.into())));
        assert!(!counts.not_object && !counts.unknown_nonzero);
    }

    #[test]
    fn pair_notes_unknown_keys_holding_anything_but_null_or_zero() {
        // Arrange: (json, unknown_nonzero)
        let cases = [
            (r#"{"x":null,"y":0,"z":0.0}"#, false),
            (r#"{"x":1}"#, true),
            (r#"{"x":"1"}"#, true),
            (r#"{"x":{"nested":0}}"#, true),
            (r#"{"x":[0]}"#, true),
        ];

        for (json, expected) in cases {
            // Act + Assert
            assert_eq!(pair(json).unknown_nonzero, expected, "{json}");
        }
    }

    #[test]
    fn a_repeated_known_key_is_suspect() {
        // Act: a later 0 must not silently replace an earlier count.
        let counts = pair(r#"{"web_search_requests":5,"web_search_requests":0}"#);

        // Assert
        assert!(counts.unknown_nonzero);
    }

    #[test]
    fn pair_of_any_non_object_is_marked_not_object() {
        for json in ["\"5m\"", "[1,2]", "true", "3", "-3", "1.5"] {
            // Act
            let counts = pair(json);

            // Assert
            assert!(counts.not_object, "{json}");
            assert_eq!(counts.first, None);
        }
    }
}
