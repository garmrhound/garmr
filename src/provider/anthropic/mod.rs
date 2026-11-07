//! The Anthropic Messages edge ([`WireFormat::AnthropicMessages`]): what
//! Garmr reads from a Messages request, the header allowlists both ways, and
//! the usage parsers for its JSON and SSE responses.
//!
//! Everything here is specific to Anthropic's wire format. The neutral
//! results ([`crate::usage::Usage`], [`crate::usage::MessageSummary`],
//! [`crate::usage::StreamSummary`]) live in [`crate::usage`], so pricing and
//! budgets never depend on this module.
//!
//! [`WireFormat::AnthropicMessages`]: crate::provider::WireFormat::AnthropicMessages

pub mod facts;
#[cfg(test)]
mod facts_tests;
pub(crate) mod headers;
mod parse;
mod sse;
mod wire;

pub use parse::message_summary;
pub use sse::SseUsageParser;
