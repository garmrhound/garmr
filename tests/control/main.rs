//! The gateway's key snapshot: what loads from Postgres, and how the
//! refresher keeps it current (change notices, reconnects, the timer).
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

#[path = "../common/relay.rs"]
mod relay;

mod fixtures;
mod refresh;
mod snapshot;
