//! Durable session persistence for AgentOS.
//!
//! A *session* is a durable conversation container; a *run* is one
//! execution of the agent loop within it. Sessions logically separate from
//! runs: one session may contain many turns and runs.
//!
//! The [`SessionStore`] trait is the storage abstraction. Backends:
//! - [`memory::MemoryStore`]: tests and ephemeral use.
//! - [`sqlite::SqliteSessionStore`]: the default durable backend.
//!
//! Persistence is **best-effort at the runtime level** (ADR 0007): a
//! storage failure is logged and the run continues in memory; it never
//! corrupts the conversation the model sees.

pub mod memory;
pub mod sqlite;

use agentos_core::ids::{RunId, SessionId};

/// Storage-layer errors.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("session {0} not found")]
    NotFound(SessionId),
    #[error("run {0} not found")]
    RunNotFound(RunId),
    #[error("storage backend error: {0}")]
    Backend(String),
}

/// Result of listing sessions.
#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub title: String,
    /// Unix epoch milliseconds.
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub message_count: u32,
}

/// Durable record of an agent run.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RunSummary {
    pub run_id: RunId,
    pub session_id: SessionId,
    pub model: String,
    pub turns: u32,
    pub tool_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// Terminal agent state at run end.
    pub state: agentos_core::state::AgentState,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
}

/// Storage abstraction for sessions, messages and runs.
///
/// Implementations must be safe for concurrent use and must not span
/// transactions across awaits of their own (SQLite backend uses per-call
/// connections from its pool).
#[async_trait::async_trait]
pub trait SessionStore: Send + Sync {
    /// Creates a session with an initial title.
    async fn create_session(&self, title: &str) -> Result<SessionId, SessionError>;

    /// Fetches session metadata.
    async fn get_session(&self, id: SessionId) -> Result<SessionSummary, SessionError>;

    /// Lists sessions, most recently updated first.
    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, SessionError>;

    /// Appends a message to the session, returning its sequence number.
    async fn append_message(
        &self,
        session: SessionId,
        message: &agentos_core::message::Message,
    ) -> Result<u32, SessionError>;

    /// Loads all messages of a session in order.
    async fn load_messages(
        &self,
        session: SessionId,
    ) -> Result<Vec<agentos_core::message::Message>, SessionError>;

    /// Records a completed (or failed/cancelled, terminal) run.
    async fn record_run(&self, run: &RunSummary) -> Result<(), SessionError>;

    /// Lists most recent runs for a session.
    async fn list_runs(&self, session: SessionId) -> Result<Vec<RunSummary>, SessionError>;
}
