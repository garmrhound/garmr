//! The admin HTTP API: login, input checks, every change audited, keys
//! issued once, and the OpenAPI spec in step with the router.
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

#[path = "../common/mod.rs"]
mod common;

mod admin_keys;
mod auth;
mod fixtures;
mod flow;
mod input;
mod limits;
mod logs;
mod providers;
mod slugs;
mod spec;
