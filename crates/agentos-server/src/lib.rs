//! HTTP control surface for AgentOS.
//!
//! The server is a thin layer over the SDK: it builds an [`Agent`] at
//! startup, manages a run registry with cancellation and event fan-out
//! (in-memory replay buffer + broadcast), and exposes a versioned REST +
//! SSE API. It never holds business logic that belongs to the runtime.
//!
//! Endpoints (all under `/v1`):
//!
//! ```text
//! POST   /v1/sessions                — create a session
//! GET    /v1/sessions                — list sessions
//! GET    /v1/sessions/{id}           — session detail (with messages)
//! POST   /v1/sessions/{id}/runs      — start a run
//! GET    /v1/runs/{id}               — run status
//! POST   /v1/runs/{id}/cancel        — cancel a run
//! GET    /v1/runs/{id}/events        — SSE event stream (replay + live)
//! GET    /v1/models                  — configured models
//! GET    /v1/tools                   — registered tool definitions
//! GET    /v1/health                  — liveness
//! ```
//!
//! The server must not be exposed without authentication
//! (`ServerConfig::api_key` enables Bearer checks); loopback-only binding
//! is the default posture.

pub mod api;
pub mod routes;
pub mod sse;
pub mod state;

pub use state::{ServerConfig, ServerState};
