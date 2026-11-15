//! The OpenAI Chat Completions edge ([`WireFormat::OpenAiChat`]): what
//! Garmr reads from a Chat Completions request before sending it, the one
//! change it makes to the body ([`rewrite`]), the header allowlists both
//! ways ([`headers`]), its error body ([`error`]), and the usage readers for its JSON ([`usage`]) and
//! SSE ([`sse`]) responses.
//!
//! Everything here is specific to OpenAI's wire format. Budgets size the
//! request from [`facts::ChatFacts`] through [`crate::budget::estimate`],
//! so they never depend on this module's parsing.
//!
//! [`WireFormat::OpenAiChat`]: crate::provider::WireFormat::OpenAiChat

pub mod error;
pub mod facts;
#[cfg(test)]
mod facts_tests;
pub mod headers;
mod messages;
pub mod rewrite;
pub mod sse;
#[cfg(test)]
mod sse_tests;
pub mod usage;
mod visit;

pub use facts::{
    ChatFacts, ChatFactsError, MAX_N, MAX_STREAM_OPTIONS_FIELDS, MAX_TOP_LEVEL_FIELDS,
    RequestedModel, StreamOptions,
};
pub use rewrite::{ChatRewrite, RewriteError};
pub use sse::ChatSseParser;
pub use usage::chat_summary;
