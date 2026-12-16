//! Coordinator for a private Telegram group of coding agents.
//!
//! One process owns everything: Telegram I/O, routing, budgets, decisions and
//! the agent subprocesses. SQLite is the only durable state. See
//! `docs/adr-001-rust-architecture.md` and `docs/adr-002-rooms-and-shared-work.md`.

// Nothing an agent or Telegram sends may end the program.
#![cfg_attr(
    not(test),
    warn(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::dbg_macro
    )
)]

pub mod actions;
pub mod config;
pub mod coordinator;
pub mod council;
pub mod doctor;
pub mod flow;
pub mod model;
pub mod prompt;
pub mod redact;
pub mod runtime;
pub mod scheduler;
pub mod store;
pub mod telegram;
pub mod work;
pub mod workspace;
