//! Durable session persistence for AgentOS.
//!
//! A *session* is a durable conversation container; a *run* is one
//! execution of the agent loop within it. Sessions logically separate from
//! runs: one session may contain many turns and runs.
//!
//! The [`SessionStore`] trait is the storage abstraction. Backends:
//! - [`memory::MemoryStore`]: tests and ephemeral use.
//! - [`sqlite::SqliteSessionStore`]: the default durable backend.
//! - [`postgres::PostgresSessionStore`]: the production durable backend.
//!
//! Persistence is **best-effort at the runtime level** (ADR 0007): a
//! storage failure is logged and the run continues in memory; it never
//! corrupts the conversation the model sees.

pub mod memory;
pub mod postgres;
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
    /// The part of `input_tokens` that came from the provider's cache.
    /// `None` for a run from before this was recorded.
    #[serde(default)]
    pub cached_input_tokens: Option<u64>,
    /// Terminal agent state at run end.
    pub state: agentos_core::state::AgentState,
    pub started_at_ms: u64,
    pub finished_at_ms: u64,
}

/// Length of a [`UsageSlice`]. Every time zone begins its days on one.
pub const USAGE_SLICE_MS: u64 = 15 * 60 * 1000;

/// What the runs with one model used in a quarter of an hour, by when they
/// ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct UsageSlice {
    /// Its begin, in Unix epoch milliseconds.
    pub at_ms: u64,
    pub model: String,
    pub runs: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: u64,
    /// The input of the runs that recorded what came from the cache:
    /// `cached_input_tokens` is a part of this.
    pub cache_known_input_tokens: u64,
}

/// Storage abstraction for sessions, messages and runs.
///
/// Implementations must be safe for concurrent use and must not span
/// transactions across awaits of their own (SQLite backend uses per-call
/// connections from its pool).
#[async_trait::async_trait]
pub trait SessionStore: Send + Sync {
    /// Confirms the backend can answer a query right now.
    async fn check_available(&self) -> Result<(), SessionError> {
        Ok(())
    }

    /// Creates a session with an initial title.
    async fn create_session(&self, title: &str) -> Result<SessionId, SessionError>;

    /// Fetches session metadata.
    async fn get_session(&self, id: SessionId) -> Result<SessionSummary, SessionError>;

    /// Lists sessions, most recently updated first.
    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, SessionError>;

    /// The most recently updated session whose title is exactly `title`.
    ///
    /// The default scans [`SessionStore::list_sessions`]; the bundled
    /// stores answer from an index without counting messages.
    async fn latest_session_with_title(
        &self,
        title: &str,
    ) -> Result<Option<SessionId>, SessionError> {
        Ok(self
            .list_sessions()
            .await?
            .into_iter()
            .find(|session| session.title == title)
            .map(|session| session.id))
    }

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

    /// What all runs that ended at `since_ms` or later used, oldest first.
    ///
    /// The default reads the runs of every session; the bundled databases
    /// add them up themselves.
    async fn usage_since(&self, since_ms: u64) -> Result<Vec<UsageSlice>, SessionError> {
        let mut slices = std::collections::BTreeMap::<(u64, String), UsageSlice>::new();
        for session in self.list_sessions().await? {
            for run in self.list_runs(session.id).await? {
                if run.finished_at_ms < since_ms {
                    continue;
                }
                let at_ms = run.finished_at_ms / USAGE_SLICE_MS * USAGE_SLICE_MS;
                let slice = slices.entry((at_ms, run.model.clone())).or_default();
                (slice.at_ms, slice.model) = (at_ms, run.model);
                slice.runs += 1;
                slice.input_tokens += run.input_tokens;
                slice.output_tokens += run.output_tokens;
                if let Some(cached) = run.cached_input_tokens {
                    slice.cached_input_tokens += cached;
                    slice.cache_known_input_tokens += run.input_tokens;
                }
            }
        }
        Ok(slices.into_values().collect())
    }

    /// Deletes a session, its messages and run records.
    ///
    /// Default implementation reports an unsupported backend; stores that
    /// can honor the request override it. The server exposes `DELETE` only
    /// when the configured backend supports it.
    async fn delete_session(&self, session: SessionId) -> Result<(), SessionError> {
        let _ = session;
        Err(SessionError::Backend(
            "delete_session not implemented for this store".into(),
        ))
    }

    /// Returns the backend's SQLite pool when the store is SQLite-backed.
    ///
    /// The server uses this to share ONE connection pool across the session
    /// store and the execution/event tables (server mode writes overlap on
    /// the same database file; a single pool serializes them at the driver
    /// level, which removes cross-pool writer races). `None` for backends
    /// without a SQLite pool (memory store) — the server then opens its
    /// own pool for the execution tables.
    fn sqlite_pool_handle(&self) -> Option<sqlx::SqlitePool> {
        None
    }

    /// Returns the backend's PostgreSQL pool when PostgreSQL-backed.
    fn postgres_pool_handle(&self) -> Option<sqlx::PgPool> {
        None
    }
}
