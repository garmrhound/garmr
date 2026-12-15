//! Model providers: who serves a request and prices it.
//!
//! Providers are configuration (`[[providers]]`, the deprecated `[upstream]`
//! being the `anthropic` one): a slug, a wire format, an upstream and quirks.
//! Wire formats are a closed enum, not a trait: each format's edge is code,
//! each provider is data. Prices, price overrides and spend are keyed by
//! provider and model, because the same model has different IDs and prices
//! on each.

pub mod anthropic;
mod headers;
pub(crate) mod json;
pub mod openai;
mod registry;
pub(crate) mod sse;
mod upstream;

use serde::Deserialize;

pub use registry::{Candidate, Provider, Providers, ProvidersError, Routed};
pub(crate) use upstream::has_query_or_fragment;
pub use upstream::{Upstream, UpstreamInitError, is_cleartext_remote, is_loopback};

use crate::{config::Secret, model_name::NameMatch};

/// The provider Garmr has always served: an `anthropic` `[[providers]]` entry
/// (the deprecated `[upstream]` sets it too).
pub const ANTHROPIC: &str = "anthropic";
/// Request bodies bigger than this are parsed (and rewritten) on a
/// blocking thread, so a 32 MiB body doesn't stall other requests on the
/// same worker.
pub const INLINE_PARSE_MAX_BYTES: usize = 1024 * 1024;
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

/// The API a provider speaks: what its requests, responses, usage and
/// errors look like.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum WireFormat {
    /// Anthropic's Messages API, `POST /v1/messages`.
    #[serde(rename = "anthropic_messages")]
    AnthropicMessages,
    /// OpenAI's Chat Completions API, `POST /chat/completions` under the
    /// base URL (which usually ends in `/v1`).
    #[serde(rename = "openai_chat")]
    OpenAiChat,
}

impl WireFormat {
    /// As written in the config.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "anthropic_messages",
            Self::OpenAiChat => "openai_chat",
        }
    }

    /// The endpoint, relative to the provider's base URL.
    const fn endpoint_path(self) -> &'static str {
        match self {
            Self::AnthropicMessages => "v1/messages",
            Self::OpenAiChat => "chat/completions",
        }
    }

    /// Anthropic always reports usage in a stream; OpenAI-compatible
    /// servers mostly do only when asked.
    #[must_use]
    pub const fn default_stream_usage(self) -> StreamUsage {
        match self {
            Self::AnthropicMessages => StreamUsage::AlwaysSent,
            Self::OpenAiChat => StreamUsage::Inject,
        }
    }
}

/// How a provider's streams come to report usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamUsage {
    /// Garmr sets `stream_options.include_usage: true` on every streamed
    /// request.
    Inject,
    /// The provider reports usage in every stream unasked.
    AlwaysSent,
}

/// What a provider does differently from its wire format's reference API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quirks {
    pub stream_usage: StreamUsage,
    /// An Ollama server (`quirks = ["ollama"]`): Ollama resolves model
    /// names case-insensitively, with `registry.ollama.ai/`, `library/` and
    /// `:latest` implied, so a requested name matches its listed models as
    /// Ollama would ([`NameMatch::Ollama`]) in routing, pricing and the cap.
    /// (Ollama also ignores `max_completion_tokens`; the cap rewrite every
    /// config-priced provider gets covers that.) Refused alongside a
    /// catalog: only configured models are matched this way.
    pub ollama_names: bool,
}

impl Quirks {
    /// How a requested name matches this provider's listed models.
    #[must_use]
    pub const fn name_match(self) -> NameMatch {
        if self.ollama_names {
            NameMatch::Ollama
        } else {
            NameMatch::Exact
        }
    }

    /// None: the format's reference behaviour.
    #[must_use]
    pub const fn none(format: WireFormat) -> Self {
        Self {
            stream_usage: format.default_stream_usage(),
            ollama_names: false,
        }
    }
}

/// What an OpenAI Chat provider does with a model no provider lists
/// (`unlisted_models`). The operator's switch; an org's
/// `on_unpriced_model = "block"` still refuses what Garmr can't price
/// (`budget::AdmitRequest::cost`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnlistedModels {
    /// 404 `model_not_found`: only listed models are sent (the default).
    #[default]
    Refuse,
    /// Send it to this provider, the only one that may say so. With no
    /// price for it, it is admitted on token budgets alone and recorded at
    /// $0, flagged `unpriced`, until back-priced (milestone 13).
    Forward,
}

/// How Garmr authenticates to a provider, with the operator's key.
#[derive(Debug, Clone)]
pub enum UpstreamAuth {
    /// `x-api-key: <key>` (Anthropic).
    XApiKey(Secret),
    /// `Authorization: Bearer <key>` (OpenAI and most compatible servers).
    Bearer(Secret),
    /// Nothing: a self-hosted server that needs no key.
    None,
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

    #[test]
    fn wire_formats_are_written_as_in_the_config() {
        #[derive(Deserialize)]
        struct Entry {
            format: WireFormat,
        }

        for format in [WireFormat::AnthropicMessages, WireFormat::OpenAiChat] {
            // Arrange
            let text = format!("format = \"{}\"", format.as_str());

            // Act
            let parsed: Entry = toml::from_str(&text).unwrap();

            // Assert
            assert_eq!(parsed.format, format);
        }
    }

    #[test]
    fn only_openai_chat_injects_stream_usage_by_default() {
        assert_eq!(
            Quirks::none(WireFormat::AnthropicMessages),
            Quirks {
                stream_usage: StreamUsage::AlwaysSent,
                ollama_names: false
            }
        );
        assert_eq!(
            Quirks::none(WireFormat::OpenAiChat).stream_usage,
            StreamUsage::Inject
        );
    }
}
