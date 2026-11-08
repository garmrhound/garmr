//! The OpenAI Chat Completions edge ([`WireFormat::OpenAiChat`]): what
//! Garmr reads from a Chat Completions request before sending it, and the
//! one change it makes to the body ([`rewrite`]).
//!
//! Everything here is specific to OpenAI's wire format. Budgets size the
//! request from [`facts::ChatFacts`] through [`crate::budget::estimate`],
//! so they never depend on this module's parsing.
//!
//! [`WireFormat::OpenAiChat`]: crate::provider::WireFormat::OpenAiChat

pub mod facts;
#[cfg(test)]
mod facts_tests;
mod messages;
pub mod rewrite;
mod visit;

pub use facts::{
    ChatFacts, ChatFactsError, MAX_N, MAX_STREAM_OPTIONS_FIELDS, MAX_TOP_LEVEL_FIELDS,
    RequestedModel, StreamOptions,
};
pub use rewrite::{ChatRewrite, RewriteError};
