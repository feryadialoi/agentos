//! Model Context Protocol client for AgentOS.
//!
//! Transports: stdio (newline-delimited JSON-RPC 2.0 child process) and
//! Streamable HTTP (MCP spec 2025-03-26 style; see
//! [`client::Client::connect_http`]). Discovered MCP tools are wrapped as
//! ordinary `Tool`s that flow through the same registry validation,
//! permission engine, timeouts, and audit events as built-in tools.
//!
//! Third-party tool descriptions and responses are **untrusted data**:
//! they are shown to the model but never executed directly.

pub mod client;
pub mod oauth;
pub mod tool;

pub use client::{
    Client, ConnectionCapabilities, HttpConfig, HttpOptions, McpServerConfig, Transport,
    TransportKind, expand_env_vars,
};
pub use oauth::{OAuthParams, OAuthRuntime, TokenSet};
pub use tool::McpToolAdapter;

/// Protocol errors.
#[derive(Debug, Clone, thiserror::Error)]
pub enum McpError {
    #[error("spawning server process: {0}")]
    Spawn(String),
    #[error("protocol: {0}")]
    Protocol(String),
    #[error("http transport: {0}")]
    Http(String),
    /// The request provably never reached the server (connect refused,
    /// broken pipe before the write, session already gone), so retrying
    /// it cannot duplicate a side effect.
    #[error("server unreachable, request not delivered: {0}")]
    NotDelivered(String),
    #[error("request timed out")]
    Timeout,
    #[error("connection closed")]
    Closed,
    #[error("authentication required: sign in to this server before use")]
    NeedsAuth,
    #[error("server does not declare the {0} capability")]
    CapabilityMissing(String),
    #[error("json mapping: {0}")]
    Json(String),
}

impl McpError {
    /// Stable failure class surfaced to callers and generated code:
    /// `needs_auth`, `not_delivered` (safe to retry), `disconnected` and
    /// `timeout` (the server may have acted), `server_error` (JSON-RPC
    /// error reply), or `protocol`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::NeedsAuth => "needs_auth",
            Self::Protocol(detail) if detail.starts_with(client::HTTP_401_PREFIX) => "needs_auth",
            Self::Protocol(detail) if detail.starts_with(client::SERVER_ERROR_PREFIX) => {
                "server_error"
            }
            Self::Spawn(_) | Self::NotDelivered(_) => "not_delivered",
            Self::Http(_) | Self::Closed => "disconnected",
            Self::Timeout => "timeout",
            Self::Protocol(_) | Self::CapabilityMissing(_) | Self::Json(_) => "protocol",
        }
    }

    /// True when the request may have reached the server before the
    /// failure, so a tool with side effects must not be blindly re-run.
    pub fn outcome_unknown(&self) -> bool {
        matches!(self, Self::Http(_) | Self::Closed | Self::Timeout)
    }
}

impl From<std::io::Error> for McpError {
    fn from(error: std::io::Error) -> Self {
        McpError::Protocol(error.to_string())
    }
}

impl From<serde_json::Error> for McpError {
    fn from(error: serde_json::Error) -> Self {
        McpError::Json(error.to_string())
    }
}

/// Per-request timeout for control-plane exchanges (`initialize`, `tools/list`
/// and the like), so an unreachable server cannot stall startup.
pub const REQUEST_TIMEOUT_MS: u64 = 30_000;

/// Default deadline for a `tools/call`: real tools legitimately take minutes.
pub const TOOL_CALL_TIMEOUT_MS: u64 = 600_000;
