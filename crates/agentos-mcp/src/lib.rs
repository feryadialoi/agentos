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

/// Per-request timeout for RPC exchanges.
pub const REQUEST_TIMEOUT_MS: u64 = 30_000;
