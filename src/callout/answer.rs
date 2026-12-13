//! Reading a callout's answer: `docs/callouts.md`, "How Garmr reads an
//! answer", rules 1 to 4, in that order.
//!
//! 1. Not HTTP 200, or over [`MAX_ANSWER_BYTES`]: a failure, body unread.
//! 2. Exactly `{"decision": "allow"}` or `{"decision": "deny", "reason":
//!    <code>}`: followed.
//! 3. Any other JSON object in which any copy of `decision` is `"deny"`: a
//!    denial with [`INVALID_REASON`]. A malformed denial never admits.
//! 4. Anything else: a failure, which the entry's `on_failure` decides.
//!
//! The top-level object is read as a list of entries, not a map, so a
//! repeated key is seen rather than collapsed to its last value the way
//! `serde_json::Value` would (`{"decision": "deny", "decision": "allow"}`
//! must not read as an allow).

use std::{borrow::Cow, fmt};

use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::value::RawValue;

/// The most of an answer Garmr reads.
pub const MAX_ANSWER_BYTES: usize = 16 * 1024;

/// Garmr's `callout_reason` for a denial whose own reason it couldn't
/// read. Reserved: a callout that sends it is itself malformed.
pub const INVALID_REASON: &str = "invalid_reason";

/// What an answer means for the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reading {
    /// A valid allow.
    Allow,
    /// A denial. `reason` is the callout's own code when the answer was
    /// valid, else [`INVALID_REASON`] with `valid` false (rule 3: logged
    /// and counted by the caller).
    Deny { reason: String, valid: bool },
    /// No usable answer; `on_failure` decides.
    Failure(Failure),
}

/// Why an answer is a failure, for logs and metrics. Never callout text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// Rule 1: a status other than 200.
    Status,
    /// Rule 1: more than [`MAX_ANSWER_BYTES`].
    TooLarge,
    /// Rule 4: not a JSON object.
    NotAnObject,
    /// Rule 4: an object that is neither a valid answer nor a denial.
    Invalid,
    /// Rule 1: no answer within the entry's `timeout_ms`.
    TimedOut,
    /// Rule 1: no connection, or it failed before the answer was read.
    Unreachable,
    /// The call's signature could not be built, so it was not sent.
    Signing,
}

/// A callout's own reason code: `^[a-z0-9_]{1,64}$`, never the reserved one.
fn is_reason(code: &str) -> bool {
    (1..=64).contains(&code.len())
        && code
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        && code != INVALID_REASON
}

/// The top-level object's entries, in order, repeats kept.
struct Entries<'a>(Vec<(Cow<'a, str>, &'a RawValue)>);

impl<'de: 'a, 'a> Deserialize<'de> for Entries<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;

        impl<'de> Visitor<'de> for EntriesVisitor {
            type Value = Entries<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut entries = Vec::new();
                while let Some(entry) = map.next_entry::<Cow<'de, str>, &'de RawValue>()? {
                    entries.push(entry);
                }
                Ok(Entries(entries))
            }
        }

        deserializer.deserialize_map(EntriesVisitor)
    }
}

/// A raw value that is a JSON string, decoded.
fn string(value: &RawValue) -> Option<String> {
    serde_json::from_str(value.get()).ok()
}

/// Reads one answer: its HTTP status and the body read so far (the caller
/// stops reading one byte past [`MAX_ANSWER_BYTES`]).
#[must_use]
pub fn read(status: u16, body: &[u8]) -> Reading {
    // Rule 1.
    if status != 200 {
        return Reading::Failure(Failure::Status);
    }
    if body.len() > MAX_ANSWER_BYTES {
        return Reading::Failure(Failure::TooLarge);
    }
    let Ok(Entries(entries)) = serde_json::from_slice::<Entries<'_>>(body) else {
        return Reading::Failure(Failure::NotAnObject);
    };
    let decisions: Vec<Option<String>> = entries
        .iter()
        .filter(|(key, _)| key == "decision")
        .map(|(_, value)| string(value))
        .collect();
    let says_deny = decisions.iter().any(|d| d.as_deref() == Some("deny"));
    // Rule 2: exactly the schema's shapes, no key repeated or unknown.
    match entries.as_slice() {
        [(key, value)] if key == "decision" && string(value).as_deref() == Some("allow") => {
            return Reading::Allow;
        }
        [(first, a), (second, b)] => {
            let pair = match (first.as_ref(), second.as_ref()) {
                ("decision", "reason") => Some((a, b)),
                ("reason", "decision") => Some((b, a)),
                _ => None,
            };
            if let Some((decision, reason)) = pair
                && string(decision).as_deref() == Some("deny")
                && let Some(code) = string(reason).filter(|code| is_reason(code))
            {
                return Reading::Deny {
                    reason: code,
                    valid: true,
                };
            }
        }
        _ => {}
    }
    // Rule 3.
    if says_deny {
        return Reading::Deny {
            reason: INVALID_REASON.to_owned(),
            valid: false,
        };
    }
    // Rule 4.
    Reading::Failure(Failure::Invalid)
}

#[cfg(test)]
#[path = "answer_tests.rs"]
mod tests;
