//! The control-plane and ledger schema: rules Postgres enforces on its own,
//! whoever writes (the gateway, the admin API, a seed, or someone in psql).
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

mod admin_keys;
mod append_only;
mod budgets;
mod claims;
mod control;
mod decisions;
mod end_user_budgets;
mod fixtures;
mod grants;
mod heartbeats;
mod key_budgets;
mod ledger;
mod notify;
mod rate_limits;
mod strategy;
mod tool_calls;
