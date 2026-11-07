//! The `messages` scan: whether any input comes from outside the body.
//!
//! Only a message's `content` and `audio` are read. A content part is
//! sized by its bytes only when its `type` is `text` or `refusal`, or when
//! it has no `type` and no field but `text`; every other part (an image,
//! audio, a file, a video, embeddings, a type Garmr doesn't know) is input
//! from outside the body. A key an upstream might read as `type`,
//! `content` or `audio` under case-insensitive matching (`provider::json::is_lookalike`)
//! counts as such input too: refusing it inside a message would turn away
//! clients for their own content's spelling.

use serde::de::{IgnoredAny, MapAccess, SeqAccess};

use super::{
    facts::{AUDIO_FIELD, Probe, TYPE_FIELD},
    visit::{drain_map, drain_seq, scalar_visits, visited},
};
use crate::provider::json::{Name, is_lookalike};

/// Content part types sized by the body's bytes.
const TEXT_PART_TYPES: [&str; 2] = ["text", "refusal"];
const TEXT_FIELD: &str = "text";
const CONTENT_FIELD: &str = "content";

/// The `messages` array.
pub(super) struct Messages(pub(super) bool);

visited!(Messages, "messages", {
    scalar_visits!(Messages, scalar => Messages(false), null => Messages(false));
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Messages, A::Error> {
        let mut external = false;
        while let Some(Message(inner)) = seq.next_element()? {
            external |= inner;
        }
        Ok(Messages(external))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Messages, A::Error> {
        drain_map(map, Messages(false))
    }
});

/// One message: its `content`, and a non-null `audio` (an earlier audio
/// response by ID). Tool calls and other fields are the client's own JSON.
struct Message(bool);

visited!(Message, "a message", {
    scalar_visits!(Message, scalar => Message(false), null => Message(false));
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Message, A::Error> {
        drain_seq(seq, Message(false))
    }
    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Message, A::Error> {
        let mut external = false;
        while let Some(Name(key)) = map.next_key()? {
            external |= match key.as_ref() {
                CONTENT_FIELD => map.next_value::<Content>()?.0,
                AUDIO_FIELD => !matches!(map.next_value::<Probe>()?, Probe::Null),
                // An upstream might read an odd-case spelling instead:
                // assume the worst.
                key if is_lookalike(key, CONTENT_FIELD) || is_lookalike(key, AUDIO_FIELD) => {
                    map.next_value::<IgnoredAny>()?;
                    true
                }
                _ => {
                    map.next_value::<IgnoredAny>()?;
                    false
                }
            };
        }
        Ok(Message(external))
    }
});

/// A message's `content`: text, an array of parts, or one part.
struct Content(bool);

visited!(Content, "message content", {
    scalar_visits!(Content, scalar => Content(false), null => Content(false));
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Content, A::Error> {
        let mut external = false;
        while let Some(Part(inner)) = seq.next_element()? {
            external |= inner;
        }
        Ok(Content(external))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Content, A::Error> {
        part_is_external(map).map(Content)
    }
});

/// One content part.
struct Part(bool);

visited!(Part, "a content part", {
    scalar_visits!(Part, scalar => Part(false), null => Part(false));
    // A shape Garmr doesn't know: assume the worst.
    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Part, A::Error> {
        drain_seq(seq, Part(true))
    }
    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Part, A::Error> {
        part_is_external(map).map(Part)
    }
});

/// Whether a part brings input the bytes don't size: any `type` but `text`
/// or `refusal` (every copy, if repeated), an odd-case `type`, or, with no
/// `type`, any field but `text`.
fn part_is_external<'de, A: MapAccess<'de>>(mut map: A) -> Result<bool, A::Error> {
    let mut text_type: Option<bool> = None;
    let mut odd_type = false;
    let mut other_field = false;
    while let Some(Name(key)) = map.next_key()? {
        if key == TYPE_FIELD {
            let kind = map.next_value::<Probe>()?;
            let is_text = kind
                .exact()
                .is_some_and(|kind| TEXT_PART_TYPES.contains(&kind));
            text_type = Some(text_type.unwrap_or(true) && is_text);
            continue;
        }
        odd_type |= is_lookalike(&key, TYPE_FIELD);
        other_field |= key != TEXT_FIELD;
        map.next_value::<IgnoredAny>()?;
    }
    Ok(odd_type || text_type.map_or(other_field, |is_text| !is_text))
}
