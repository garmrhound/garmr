//! Helpers for the hand-written serde visitors of [`super::facts`] and
//! [`super::messages`].

use serde::de::{IgnoredAny, MapAccess, SeqAccess};

/// Defines a visitor's scalar methods: `$scalar` for a string, boolean or
/// number, `$null` for `null`. `no_str` leaves `visit_str` to the visitor.
macro_rules! scalar_visits {
    ($value:ty, scalar => $scalar:expr, null => $null:expr) => {
        fn visit_str<E: ::serde::de::Error>(self, _: &str) -> Result<$value, E> {
            Ok($scalar)
        }
        scalar_visits!($value, scalar => $scalar, null => $null, no_str);
    };
    ($value:ty, scalar => $scalar:expr, null => $null:expr, no_str) => {
        fn visit_bool<E: ::serde::de::Error>(self, _: bool) -> Result<$value, E> {
            Ok($scalar)
        }
        fn visit_u64<E: ::serde::de::Error>(self, _: u64) -> Result<$value, E> {
            Ok($scalar)
        }
        fn visit_i64<E: ::serde::de::Error>(self, _: i64) -> Result<$value, E> {
            Ok($scalar)
        }
        fn visit_f64<E: ::serde::de::Error>(self, _: f64) -> Result<$value, E> {
            Ok($scalar)
        }
        fn visit_unit<E: ::serde::de::Error>(self) -> Result<$value, E> {
            Ok($null)
        }
    };
}

pub(super) use scalar_visits;

/// Defines a `Deserialize` for a newtype through a visitor whose methods
/// (all but `expecting`) come from the call, usually with
/// [`scalar_visits!`] for the scalars.
macro_rules! visited {
    ($name:ident, $expecting:literal, { $($methods:tt)* }) => {
        impl<'de> ::serde::Deserialize<'de> for $name {
            fn deserialize<D: ::serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct V;
                impl<'de> ::serde::de::Visitor<'de> for V {
                    type Value = $name;
                    fn expecting(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                        f.write_str($expecting)
                    }
                    $($methods)*
                }
                deserializer.deserialize_any(V)
            }
        }
    };
}

pub(super) use visited;

/// Drains an array, giving `value`.
pub(super) fn drain_seq<'de, A: SeqAccess<'de>, T>(mut seq: A, value: T) -> Result<T, A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(value)
}

/// Drains an object, giving `value`.
pub(super) fn drain_map<'de, A: MapAccess<'de>, T>(mut map: A, value: T) -> Result<T, A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(value)
}
