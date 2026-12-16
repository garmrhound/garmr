//! The admin HTTP API: login, input checks, every change audited, keys
//! issued once, and the OpenAPI spec in step with the router.
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

use crate::common;

mod admin_keys;
mod auth;
mod end_users;
pub(crate) mod fixtures;
mod flow;
mod input;
mod key_budgets;
mod limits;
mod logs;
#[cfg(feature = "mcp")]
mod mcp;
mod providers;
mod requests;
mod slugs;
mod spec;
