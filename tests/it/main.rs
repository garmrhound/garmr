//! The integration tests, as one test binary: one module per suite, so the
//! suite links once instead of once per file (test-speed step B). A new
//! suite is a module here, not a file beside `tests/it`: a file there
//! becomes a binary of its own.
//!
//! One binary is one process under `cargo test`, so a module can't count on
//! the process to itself. The tracing subscriber is set globally only by
//! `aliases` (its log); any other test that reads logs uses a subscriber of
//! its own. Throttled log lines (the gateway's "no such route", the
//! rejected keys) are shared by every module. `cargo nextest run` starts a
//! process per test, so neither applies there.
//!
//! The `overshoot` load scenarios stay a binary of their own
//! (`tests/overshoot`): they must run alone, which a separate binary gives
//! `cargo test`, and their pools share sqlx's per-process limit of 20
//! connections with every other database test in the same process.

mod admin;
mod admin_api;
pub(crate) mod aliases;
mod body_deadline;
mod budget_admission;
mod budget_headers;
mod budget_pg;
mod build_stamp;
mod callout_contract;
mod callouts;
mod chat_alias;
mod chat_completions;
mod chat_metrics;
mod chat_unlisted;
mod ci_images;
mod common;
mod control;
mod cost_header;
mod deployment_docs;
mod end_user_budgets;
mod ephemeral;
mod estimate;
mod example_config;
mod framing;
mod healthz;
mod init_check;
mod kernel;
mod key_budgets;
mod layout;
#[cfg(feature = "mcp")]
mod mcp;
mod mcp_boundary;
mod metering;
mod metrics;
mod models;
mod my_budget;
mod not_found;
mod outage_pg;
mod passthrough;
mod providers;
mod rate_limit;
mod readyz;
mod reason_codes;
mod release_build;
mod schema;
mod security;
mod security_headers;
mod settle_pg;
mod single_port;
mod store;
mod stub_upstream;
mod usage_record;
mod vocabulary;
