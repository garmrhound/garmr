//! The admin service: every control-plane change runs in a transaction and
//! writes exactly one audit row. The seed applies through the same service.
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

mod admin_keys;
mod directory;
mod fixtures;
mod keys;
mod limits;
mod seed;
