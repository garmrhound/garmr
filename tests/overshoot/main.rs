//! Budgets under concurrent load (2a Task 13): overshoot at a cap, a long
//! agent run, and an agent fleet's throughput and latency, through the real
//! router, Postgres gate and ledger writer against a fake Anthropic.
//!
//! Each `#[sqlx::test]` gets a fresh database with every migration applied.
//! Needs the compose Postgres (`docker compose up -d postgres`).

mod agent;
mod backlog;
mod cap;
mod capacity;
mod fleet;
mod harness;
mod latency_proxy;
mod tenants;
