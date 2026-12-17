//! ClawMesh: a local control plane for coding agents, one Telegram topic per
//! job.
//!
//! One process owns everything: Telegram, the state of every job, the agent
//! processes, the approvals and everything done to Git or GitHub. Agents only
//! propose; what counts is decided here. See `docs/architecture.md`.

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

pub mod agents;
pub mod config;
pub mod doctor;
pub mod domain;
pub mod messaging;
pub mod orchestration;
pub mod policy;
pub mod redact;
pub mod service;
pub mod sessions;
pub mod skills;
pub mod storage;
pub mod telegram;
pub mod verification;
pub mod workspace;
