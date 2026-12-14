//! The only change Garmr makes to a Chat Completions body before sending
//! it (the plan's decisions 2 and 4). At most three things change:
//!
//! - **Stream usage.** On a streamed request to a provider whose
//!   `stream_usage` is `inject`, `stream_options.include_usage` becomes
//!   `true`, overriding a client's `false` and keeping every other key in
//!   `stream_options`. A request that isn't streamed never gains
//!   `stream_options` (vLLM refuses that with a 400).
//! - **The cap, for a provider priced in its config** (self-hosted: vLLM,
//!   Ollama). Such a server may not enforce the configured maximum output
//!   (vLLM defaults to the rest of the context window; Ollama ignores
//!   `max_completion_tokens` and generates without limit), so Garmr does:
//!   `max_completion_tokens` is removed and `max_tokens` is set to what the
//!   reservation held per choice, the larger client cap
//!   ([`ChatFacts::reserved_cap`]) else the model's maximum output, and
//!   never more than that maximum. With no known maximum the rewrite is
//!   refused ([`RewriteError::UnknownMaximum`]) rather than guessed. A
//!   catalog-priced (hosted) provider enforces its own published limits, so
//!   its caps pass through.
//! - **The model, for an alias** (5a slice 5). A request naming an
//!   `[aliases]` entry is sent with `model` set, in place, to the target's
//!   model ([`ChatRewrite::with_model`]); the name the client sent is the
//!   alias, which no provider lists.
//!
//! Everything else passes through: the top level is read once into an
//! ordered list of keys and raw values (serde_json's `RawValue`, borrowed
//! from the body). Values are written back **verbatim** (number spellings,
//! escapes and whitespace inside them), and key order and repeated keys
//! Garmr doesn't read survive. Top-level keys are decoded and re-escaped
//! canonically (`"m\u006fdel"` goes out as `"model"`, the same key), and
//! the separators between them are rewritten. A body that needs no change
//! is returned as the same [`Bytes`], never re-serialised.
//!
//! The list is bounded: [`ChatFacts::parse`] refuses more than
//! [`super::MAX_TOP_LEVEL_FIELDS`] top-level fields and more than
//! [`super::MAX_STREAM_OPTIONS_FIELDS`] in `stream_options`, so a 32 MiB
//! body of tiny keys can't make the rewrite allocate per key.
//!
//! A [`ChatRewrite`] is only built from [`ChatFacts`], so it only runs on
//! a body [`ChatFacts::parse`] accepted. That parse refuses repeats and
//! odd-case spellings (`STREAM_OPTIONS`, `Include_Usage`, `MAX_TOKENS`)
//! that a case-insensitive upstream could read over the value set here.
//! The rewrite checks again for the fields it sets and refuses a body
//! that has them ([`RewriteError::NotParsedBody`]), so the guarantee holds
//! even if the two drift apart.

use std::{borrow::Cow, fmt};

use bytes::Bytes;
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{MapAccess, Visitor},
    ser::SerializeMap,
};
use serde_json::value::RawValue;

use super::{ChatFacts, RequestedModel, StreamOptions};
use crate::provider::{
    INLINE_PARSE_MAX_BYTES, Provider, StreamUsage,
    json::{Name, is_lookalike, is_reserved_raw_value_key},
};

const MODEL: &str = "model";
const STREAM_OPTIONS: &str = "stream_options";
const INCLUDE_USAGE: &str = "include_usage";
const MAX_TOKENS: &str = "max_tokens";
const MAX_COMPLETION_TOKENS: &str = "max_completion_tokens";

/// What one request's body needs, decided from its [`ChatFacts`] and its
/// provider. Only obtainable from facts, so a rewrite can't run on a body
/// that wasn't parsed first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatRewrite {
    /// Set `stream_options.include_usage` to `true`.
    inject_usage: bool,
    /// For a provider priced in its config: the `max_tokens` to send.
    max_tokens: Option<u64>,
    /// For an alias: the target's model, sent as `model`.
    model: Option<String>,
}

/// Who enforces a provider's maximum output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Limit {
    /// A catalog-priced (hosted) provider enforces its own.
    Hosted,
    /// Priced in its config: Garmr sends the cap, at most this maximum
    /// (`None` when the model has none configured).
    Configured(Option<u64>),
}

/// Why a body can't be rewritten. Static text: never body content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewriteError {
    /// The provider is priced in its config but the model's maximum output
    /// isn't there (a model neither listed nor covered by `default_model`).
    /// Routing only sends listed models, so this is a config problem.
    UnknownMaximum,
    /// The body isn't one the facts accepted: not one JSON object, or it
    /// repeats or misspells a field the rewrite sets.
    NotParsedBody,
    /// The body holds serde_json's private raw-value key as an object's
    /// first key, which serde_json refuses inside a raw value (since 1.0.157,
    /// RUSTSEC-2026-0649). Only a client sends that, so it is the client's
    /// error: a 400, never a 500.
    ReservedKey,
    /// The rewritten body couldn't be written (never expected), or the
    /// blocking task failed.
    Internal,
}

impl RewriteError {
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::UnknownMaximum => "the model's maximum output is not configured",
            Self::NotParsedBody => "the request body changed after it was read",
            Self::ReservedKey => "the request body holds a reserved JSON key",
            Self::Internal => "the request body could not be rewritten",
        }
    }
}

impl fmt::Display for RewriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for RewriteError {}

impl ChatRewrite {
    /// The rewrite for a request to `provider`. Its maximum output for the
    /// requested model is the listed model's `max_output_tokens`, else
    /// `default_model`'s: the same limit the estimate clamped to.
    ///
    /// # Errors
    /// [`RewriteError::UnknownMaximum`] for a provider priced in its config
    /// that knows no maximum for the model.
    pub fn for_provider(facts: &ChatFacts, provider: &Provider) -> Result<Self, RewriteError> {
        let limit = if provider.is_config_priced() {
            let model = facts.model().and_then(RequestedModel::exact);
            Limit::Configured(provider.max_output(model))
        } else {
            Limit::Hosted
        };
        Self::new(facts, provider.quirks().stream_usage, limit)
    }

    /// The rewrite for a provider's `stream_usage` and output limit.
    fn new(
        facts: &ChatFacts,
        stream_usage: StreamUsage,
        limit: Limit,
    ) -> Result<Self, RewriteError> {
        let already_on = facts.stream_options()
            == StreamOptions::Present {
                include_usage: Some(true),
            };
        let inject_usage = facts.stream() && stream_usage == StreamUsage::Inject && !already_on;
        let max_tokens = match limit {
            Limit::Hosted => None,
            Limit::Configured(max_output) => {
                let max = max_output.ok_or(RewriteError::UnknownMaximum)?;
                Some(facts.reserved_cap().map_or(max, |cap| cap.min(max)))
            }
        };
        Ok(Self {
            inject_usage,
            max_tokens,
            model: None,
        })
    }

    /// This rewrite, also sending `model` as the request's model: the
    /// target of the alias the client named. `model` is a name the
    /// operator's config lists, never client text.
    #[must_use]
    pub fn with_model(self, model: &str) -> Self {
        Self {
            model: Some(model.to_owned()),
            ..self
        }
    }

    /// Nothing to change: the body goes as sent.
    #[must_use]
    pub fn is_noop(&self) -> bool {
        !self.inject_usage && self.max_tokens.is_none() && self.model.is_none()
    }

    /// Rewrites `body`, on a blocking thread above
    /// [`INLINE_PARSE_MAX_BYTES`]. The body size limit has already been
    /// applied. Not bounded: the proxy runs [`Self::apply_now`] under its
    /// own bound on large bodies (`proxy::LargeBodies`) instead.
    ///
    /// # Errors
    /// As [`Self::apply_now`]; [`RewriteError::Internal`] if the blocking
    /// task fails.
    pub async fn apply(self, body: &Bytes) -> Result<Bytes, RewriteError> {
        if self.is_noop() || body.len() <= INLINE_PARSE_MAX_BYTES {
            return self.apply_now(body);
        }
        let body = body.clone();
        match tokio::task::spawn_blocking(move || self.apply_now(&body)).await {
            Ok(rewritten) => rewritten,
            Err(error) => {
                tracing::error!(%error, "request body rewrite task failed");
                Err(RewriteError::Internal)
            }
        }
    }

    /// Rewrites `body` on this thread. Returns `body` itself (the same
    /// bytes) when nothing changes.
    ///
    /// # Errors
    /// [`RewriteError::NotParsedBody`] if `body` isn't one JSON object
    /// without repeats or odd-case spellings of the fields set here;
    /// [`RewriteError::ReservedKey`] if it holds serde_json's reserved key.
    pub fn apply_now(&self, body: &Bytes) -> Result<Bytes, RewriteError> {
        if self.is_noop() {
            return Ok(body.clone());
        }
        let entries = parse_object(body)?;
        self.check(&entries)?;
        let (fields, changed) = self.rewrite_fields(entries)?;
        if !changed {
            return Ok(body.clone());
        }
        serde_json::to_vec(&Out::Object(fields))
            .map(Bytes::from)
            .map_err(|error| {
                tracing::error!(%error, "request body rewrite could not be written");
                RewriteError::Internal
            })
    }

    /// The fields this rewrite sets or removes.
    fn fields_set(&self) -> impl Iterator<Item = &'static str> {
        let model = self.model.as_ref().map(|_| MODEL);
        let usage = self.inject_usage.then_some(STREAM_OPTIONS);
        let caps = self
            .max_tokens
            .map(|_| [MAX_TOKENS, MAX_COMPLETION_TOKENS])
            .into_iter()
            .flatten();
        model.into_iter().chain(usage).chain(caps)
    }

    /// Refuses a repeat or odd-case spelling of a field set here.
    fn check(&self, entries: &[(Name<'_>, &RawValue)]) -> Result<(), RewriteError> {
        self.fields_set()
            .try_for_each(|name| check_unique(entries, name))
    }

    /// The new top level, and whether it differs from the old.
    fn rewrite_fields<'a>(
        &'a self,
        entries: Vec<(Name<'a>, &'a RawValue)>,
    ) -> Result<(Fields<'a>, bool), RewriteError> {
        let mut fields = Vec::with_capacity(entries.len() + 2);
        let mut changed = false;
        let (mut usage_seen, mut cap_seen, mut model_seen) = (false, false, false);
        for (Name(key), raw) in entries {
            let value = match (key.as_ref(), self.max_tokens) {
                (MODEL, _) if let Some(model) = &self.model => {
                    model_seen = true;
                    changed = true;
                    Out::Text(model)
                }
                (STREAM_OPTIONS, _) if self.inject_usage => {
                    usage_seen = true;
                    changed = true;
                    with_usage(raw)?
                }
                (MAX_COMPLETION_TOKENS, Some(_)) => {
                    changed = true;
                    continue;
                }
                (MAX_TOKENS, Some(cap)) => {
                    cap_seen = true;
                    changed |= raw.get().parse::<u64>() != Ok(cap);
                    Out::Tokens(cap)
                }
                _ => Out::Raw(raw),
            };
            fields.push((key, value));
        }
        // An alias's request always names a model (it was routed by it):
        // a body without one isn't the one the facts read.
        if self.model.is_some() && !model_seen {
            return Err(RewriteError::NotParsedBody);
        }
        if self.inject_usage && !usage_seen {
            fields.push((Cow::Borrowed(STREAM_OPTIONS), with_usage_only()));
            changed = true;
        }
        if let (Some(cap), false) = (self.max_tokens, cap_seen) {
            fields.push((Cow::Borrowed(MAX_TOKENS), Out::Tokens(cap)));
            changed = true;
        }
        Ok((fields, changed))
    }
}

/// `stream_options` as sent (an object or `null`), with `include_usage`
/// set to `true` in place, or added last.
fn with_usage(raw: &RawValue) -> Result<Out<'_>, RewriteError> {
    let mut deserializer = serde_json::Deserializer::from_str(raw.get());
    let Some(Object(entries)) =
        Option::<Object<'_>>::deserialize(&mut deserializer).map_err(not_parsed)?
    else {
        return Ok(with_usage_only());
    };
    check_unique(&entries, INCLUDE_USAGE)?;
    let mut fields: Fields<'_> = entries
        .into_iter()
        .map(|(Name(key), value)| match key.as_ref() {
            INCLUDE_USAGE => (key, Out::True),
            _ => (key, Out::Raw(value)),
        })
        .collect();
    if !fields.iter().any(|(key, _)| key == INCLUDE_USAGE) {
        fields.push((Cow::Borrowed(INCLUDE_USAGE), Out::True));
    }
    Ok(Out::Object(fields))
}

fn with_usage_only() -> Out<'static> {
    Out::Object(vec![(Cow::Borrowed(INCLUDE_USAGE), Out::True)])
}

/// Whether `body` can be read the way [`ChatRewrite::apply_now`] reads it:
/// one JSON object whose values serde_json will hold raw. The proxy asks
/// before admission whenever a rewrite will change the body, so a body only
/// the rewrite can refuse (serde_json's reserved key, which the facts never
/// look for) is refused before it holds or writes anything.
///
/// # Errors
/// [`RewriteError::ReservedKey`] for serde_json's reserved key;
/// [`RewriteError::NotParsedBody`] for anything else it can't read.
pub fn check_body(body: &[u8]) -> Result<(), RewriteError> {
    parse_object(body).map(|_| ())
}

/// At most one `name`, and no other spelling of it.
fn check_unique(entries: &[(Name<'_>, &RawValue)], name: &str) -> Result<(), RewriteError> {
    let exact = entries.iter().filter(|(Name(key), _)| key == name).count();
    let lookalike = entries.iter().any(|(Name(key), _)| is_lookalike(key, name));
    if exact > 1 || lookalike {
        return Err(RewriteError::NotParsedBody);
    }
    Ok(())
}

/// The body's top level, in order, values borrowed raw.
fn parse_object(body: &[u8]) -> Result<Vec<(Name<'_>, &RawValue)>, RewriteError> {
    let mut deserializer = serde_json::Deserializer::from_slice(body);
    let Object(entries) = Object::deserialize(&mut deserializer).map_err(not_parsed)?;
    deserializer.end().map_err(not_parsed)?;
    Ok(entries)
}

/// Why serde_json couldn't read a body the facts accepted: the reserved
/// key, which the facts never look for (they skip values unread), else a
/// drift between the two.
fn not_parsed(error: serde_json::Error) -> RewriteError {
    if is_reserved_raw_value_key(&error) {
        RewriteError::ReservedKey
    } else {
        RewriteError::NotParsedBody
    }
}

/// A JSON object as an ordered list, repeats kept.
struct Object<'de>(Vec<(Name<'de>, &'de RawValue)>);

impl<'de> Deserialize<'de> for Object<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor;
        impl<'de> Visitor<'de> for ObjectVisitor {
            type Value = Object<'de>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Object<'de>, A::Error> {
                let mut entries = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some(entry) = map.next_entry()? {
                    entries.push(entry);
                }
                Ok(Object(entries))
            }
        }
        deserializer.deserialize_map(ObjectVisitor)
    }
}

type Fields<'a> = Vec<(Cow<'a, str>, Out<'a>)>;

/// A value to write: as sent, or set by the rewrite.
enum Out<'a> {
    Raw(&'a RawValue),
    True,
    Tokens(u64),
    Text(&'a str),
    Object(Fields<'a>),
}

impl Serialize for Out<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Raw(raw) => raw.serialize(serializer),
            Self::True => serializer.serialize_bool(true),
            Self::Tokens(tokens) => serializer.serialize_u64(*tokens),
            Self::Text(text) => serializer.serialize_str(text),
            Self::Object(fields) => {
                let mut map = serializer.serialize_map(Some(fields.len()))?;
                for (key, value) in fields {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

#[cfg(test)]
#[path = "rewrite_tests.rs"]
mod tests;
