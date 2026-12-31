//! AgentOS core domain contracts.
//!
//! This crate defines the shared vocabulary of the AgentOS runtime:
//! normalized model types ([`Message`], [`ModelRequest`], [`ModelResponse`]),
//! the [`Provider`], [`Tool`], [`PermissionPolicy`] and [`ApprovalHandler`]
//! traits, the agent state machine, and typed runtime events.
//!
//! It intentionally contains no I/O: implementations live in
//! `agentos-provider`, `agentos-tools` and `agentos-runtime`.

pub mod events;
pub mod hooks;
pub mod ids;
pub mod message;
pub mod metrics;
pub mod model;
pub mod permission;
pub mod plan_limits;
pub mod prelude;
pub mod provider;
pub mod run_journal;
pub mod secrets;
pub mod state;
pub mod tool;

pub use prelude::*;
