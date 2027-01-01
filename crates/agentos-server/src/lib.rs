//! HTTP control surface for AgentOS Server Mode.
//!
//! The server is a thin layer over the SDK: it builds one [`Agent`] at
//! startup (same builder as the CLI), supervises executions through a
//! bounded queue + concurrency slots, persists execution history and
//! replayable events, and exposes a versioned REST + SSE + WebSocket API.
//! It never holds business logic that belongs to the runtime.
//!
//! Primary surface (all under `/api/v1`, brief §8):
//!
//! ```text
//! GET    /health/live                              — liveness (no auth)
//! GET    /health/ready                             — readiness  (no auth)
//! POST   /api/v1/sessions                          — create a session
//! GET    /api/v1/sessions                          — list sessions
//! GET    /api/v1/sessions/{id}                     — session detail
//! DELETE /api/v1/sessions/{id}                     — delete a session
//! GET    /api/v1/sessions/{id}/messages            — message history
//! POST   /api/v1/sessions/{id}/executions          — start an execution (202)
//! GET    /api/v1/executions/{id}                   — execution status
//! POST   /api/v1/executions/{id}/cancel            — explicit cancellation
//! GET    /api/v1/executions/{id}/events            — SSE (replay + live)
//! GET    /api/v1/executions/{id}/permissions       — pending + decided
//! POST   /api/v1/executions/{id}/permissions/{pid}/decision
//! GET    /api/v1/models | /api/v1/providers        — metadata (no secrets)
//! GET    /api/v1/tools                             — tool metadata
//! GET    /api/v1/identity                          — active identity (read-only)
//! GET    /api/v1/identity/avatar                   — active avatar (read-only)
//! GET    /api/v1/mascot                            (color of the dragon, read-only)
//! GET    /api/v1/openapi.json                      — API contract
//! GET    /api/v1/ws                                — WebSocket (secondary)
//! ```
//!
//! The legacy Phase-3 surface (`/v1/...`) remains as a compatibility
//! layer over the same services; see `docs/guides/server.md`.
//!
//! Security posture: loopback binding by default; every non-health
//! endpoint authenticates when a bearer key is configured; non-loopback
//! binds refuse to start without a key **and** an explicit
//! `security_acknowledge_remote_bind` acknowledgment.
//!
//! Execution lifetime is independent of client connections (brief §2.4/5):
//! the supervisor owns run tasks; SSE/WebSocket are views over the same
//! durable event pipeline.

pub mod alerts;
pub mod api;
pub mod auto_log;
pub mod backup;
pub mod broker;
pub mod budgets;
pub mod coding;
pub mod config;
pub mod digest;
pub mod events;
pub mod gateway;
pub mod gateway_admin;
pub mod identity;
pub mod mascot;
pub mod mcp_status;
pub mod outbox;
pub mod persist;
pub mod providers;
pub mod questions;
pub mod quiet_hours;
pub mod registry;
pub mod reminders;
pub mod routes;
pub mod run_record;
pub mod runtime_control;
pub mod skills;
pub mod sse;
pub mod state;
pub mod supervisor;
pub mod websocket;
pub mod workflows;

pub use api::{ApiError, RunDto, RunStatus};
pub use config::{
    DiscordGatewaySettings, EventSettings, ExecutionLimits, GatewaySettings, PermissionSettings,
    ServerSettings, SettingsError,
};
pub use persist::ExecutionStore;
pub use state::{ProviderMeta, ServerConfig, ServerState};

/// The release version CI stamps in through `AGENTOS_VERSION`, else the
/// crate's. The health endpoints and `agentos --version` both report it.
pub const VERSION: &str = match option_env!("AGENTOS_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};
