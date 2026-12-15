//! Milestone 17: MCP gateway fixtures and ADR 0009 section 6 acceptance tests.
//!
//! Compiled only under `--features mcp` (off by default until milestone 17
//! lands whole).

mod endpoint_security;
pub(crate) mod fixtures;
mod scenarios;
mod startup;
mod upstream;
mod wire_uri_fixtures;
