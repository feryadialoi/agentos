//! SQLite session store backed by `sqlx`.
//!
//! The database file is the unit of durability: reopening the file restores
//! full session history (the acceptance property "sessions survive process
//! restarts"). WAL journaling is enabled for reader-friendliness.

use async_trait::async_trait;
use sqlx::Row;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use std::str::FromStr as _;
use uuid::Uuid;

use agentos_core::ids::{RunId, SessionId};
use agentos_core::message::{ContentBlock, Message, Role};
use agentos_core::state::AgentState;

use crate::{RunSummary, SessionError, SessionStore, SessionSummary};

const MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
    session_id TEXT NOT NULL REFERENCES sessions(id),
    seq INTEGER NOT NULL,
    message_id TEXT NOT NULL,
    role TEXT NOT NULL,
    content TEXT NOT NULL,
    PRIMARY KEY (session_id, seq)
);
CREATE TABLE IF NOT EXISTS runs (
    run_id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL REFERENCES sessions(id),
    model TEXT NOT NULL,
    turns INTEGER NOT NULL,
    tool_calls INTEGER NOT NULL,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    state TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER NOT NULL
);
"#;

/// SQLite-backed [`SessionStore`].
pub struct SqliteSessionStore {
    pool: SqlitePool,
}

impl SqliteSessionStore {
    /// Opens (creating or migrating as needed) a store at `path`.
    pub async fn open(path: &std::path::Path) -> Result<Self, SessionError> {
        // The store bootstraps its containing directory so callers do not
        // need to pre-create it.
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| {
                SessionError::Backend(format!("creating {}: {e}", parent.display()))
            })?;
        }
        let url = format!("sqlite://{}", path.display());
        let options = SqliteConnectOptions::from_str(&url)
            .map_err(|e| SessionError::Backend(e.to_string()))?
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(|e| SessionError::Backend(e.to_string()))?;
        sqlx::raw_sql(MIGRATION)
            .execute(&pool)
            .await
            .map_err(|e| SessionError::Backend(e.to_string()))?;
        Ok(Self { pool })
    }

    /// Placeholder pool handle (reserved for future direct queries).
    #[allow(dead_code)]
    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    fn store_error<E: std::fmt::Debug>(e: E) -> SessionError {
        SessionError::Backend(format!("{e:?}"))
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Fills text columns from [`SessionId`] (UUIDv7 string form).
fn uuid_string(id: &SessionId) -> String {
    id.to_string()
}

/// Parses persisted UUID text back into a typed id.
fn uuid_from_text(text: String) -> Result<Uuid, SessionError> {
    Uuid::from_str(&text).map_err(|e| SessionError::Backend(format!("bad uuid {text:?}: {e}")))
}

/// Rebuilds a message from persisted JSON content.
fn message_from_row(row: (String, String)) -> Result<Message, SessionError> {
    let (role, content) = row;
    let blocks: Vec<ContentBlock> =
        serde_json::from_str(&content).map_err(|e| SessionError::Backend(e.to_string()))?;
    let role = match role.as_str() {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        other => {
            return Err(SessionError::Backend(format!("unknown role {other:?}")));
        }
    };
    Ok(Message {
        id: agentos_core::ids::MessageId::new(),
        role,
        content: blocks,
    })
}

#[async_trait]
impl SessionStore for SqliteSessionStore {
    async fn create_session(&self, title: &str) -> Result<SessionId, SessionError> {
        let id = SessionId::new();
        let now = i64::try_from(now_ms()).unwrap_or(0);
        let id_text = uuid_string(&id);
        sqlx::query(
            "INSERT INTO sessions (id, title, created_at_ms, updated_at_ms) VALUES (?, ?, ?, ?)",
        )
        .bind(&id_text)
        .bind(title)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(Self::store_error)?;
        Ok(id)
    }

    async fn get_session(&self, id: SessionId) -> Result<SessionSummary, SessionError> {
        let id_text = uuid_string(&id);
        let row = sqlx::query(
            "SELECT s.title, s.created_at_ms, s.updated_at_ms, COUNT(m.seq) AS msg_count \
             FROM sessions s LEFT JOIN messages m ON m.session_id = s.id \
             WHERE s.id = ? GROUP BY s.id",
        )
        .bind(&id_text)
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::store_error)?
        .ok_or(SessionError::NotFound(id))?;

        Ok(SessionSummary {
            id,
            title: row.try_get(0).map_err(Self::store_error)?,
            created_at_ms: row.try_get::<i64, _>(1).map_err(Self::store_error)?.max(0) as u64,
            updated_at_ms: row.try_get::<i64, _>(2).map_err(Self::store_error)?.max(0) as u64,
            message_count: row.try_get::<i64, _>(3).map_err(Self::store_error)?.max(0) as u32,
        })
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, SessionError> {
        let rows = sqlx::query(
            "SELECT s.id, s.title, s.created_at_ms, s.updated_at_ms, \
                    (SELECT COUNT(*) FROM messages m WHERE m.session_id = s.id) AS msg_count \
             FROM sessions s ORDER BY s.updated_at_ms DESC, s.created_at_ms DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(Self::store_error)?;

        rows.iter()
            .map(|row| {
                Ok(SessionSummary {
                    id: SessionId::from_uuid(uuid_from_text(
                        row.try_get(0).map_err(Self::store_error)?,
                    )?),
                    title: row.try_get(1).map_err(Self::store_error)?,
                    created_at_ms: row.try_get::<i64, _>(2).map_err(Self::store_error)?.max(0)
                        as u64,
                    updated_at_ms: row.try_get::<i64, _>(3).map_err(Self::store_error)?.max(0)
                        as u64,
                    message_count: row.try_get::<i64, _>(4).map_err(Self::store_error)?.max(0)
                        as u32,
                })
            })
            .collect()
    }

    async fn append_message(
        &self,
        session: SessionId,
        message: &Message,
    ) -> Result<u32, SessionError> {
        let session_text = uuid_string(&session);
        let mut tx = self.pool.begin().await.map_err(Self::store_error)?;
        let next_seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq) + 1, 0) FROM messages WHERE session_id = ?",
        )
        .bind(&session_text)
        .fetch_one(&mut *tx)
        .await
        .map_err(Self::store_error)?;

        let content = serde_json::to_string(&message.content)
            .map_err(|e| SessionError::Backend(e.to_string()))?;
        sqlx::query(
            "INSERT INTO messages (session_id, seq, message_id, role, content) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(&session_text)
        .bind(next_seq)
        .bind(message.id.to_string())
        .bind(message.role.as_str())
        .bind(&content)
        .execute(&mut *tx)
        .await
        .map_err(Self::store_error)?;

        let now = i64::try_from(now_ms()).unwrap_or(0);
        sqlx::query("UPDATE sessions SET updated_at_ms = ? WHERE id = ?")
            .bind(now)
            .bind(&session_text)
            .execute(&mut *tx)
            .await
            .map_err(Self::store_error)?;
        tx.commit().await.map_err(Self::store_error)?;
        Ok(next_seq as u32)
    }

    async fn load_messages(&self, session: SessionId) -> Result<Vec<Message>, SessionError> {
        // Existence check gives a precise NotFound.
        let session_text = uuid_string(&session);
        let exists = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM sessions WHERE id = ?")
            .bind(&session_text)
            .fetch_one(&self.pool)
            .await
            .map_err(Self::store_error)?;
        if exists == 0 {
            return Err(SessionError::NotFound(session));
        }

        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT role, content FROM messages WHERE session_id = ? ORDER BY seq ASC",
        )
        .bind(&session_text)
        .fetch_all(&self.pool)
        .await
        .map_err(Self::store_error)?;

        rows.into_iter().map(message_from_row).collect()
    }

    async fn record_run(&self, run: &RunSummary) -> Result<(), SessionError> {
        sqlx::query(
            "INSERT OR REPLACE INTO runs \
             (run_id, session_id, model, turns, tool_calls, input_tokens, output_tokens, \
              state, started_at_ms, finished_at_ms) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(run.run_id.to_string())
        .bind(uuid_string(&run.session_id))
        .bind(&run.model)
        .bind(i64::from(run.turns))
        .bind(i64::from(run.tool_calls))
        .bind(i64::try_from(run.input_tokens).unwrap_or(i64::MAX))
        .bind(i64::try_from(run.output_tokens).unwrap_or(i64::MAX))
        .bind(serde_json::to_string(&run.state).unwrap_or_else(|_| "\"other\"".into()))
        .bind(i64::try_from(run.started_at_ms).unwrap_or(0))
        .bind(i64::try_from(run.finished_at_ms).unwrap_or(0))
        .execute(&self.pool)
        .await
        .map_err(Self::store_error)?;
        Ok(())
    }

    async fn list_runs(&self, session: SessionId) -> Result<Vec<RunSummary>, SessionError> {
        let session_text = uuid_string(&session);
        let rows = sqlx::query(
            "SELECT run_id, session_id, model, turns, tool_calls, input_tokens, output_tokens, \
                    state, started_at_ms, finished_at_ms \
             FROM runs WHERE session_id = ? ORDER BY started_at_ms DESC",
        )
        .bind(&session_text)
        .fetch_all(&self.pool)
        .await
        .map_err(Self::store_error)?;

        rows.iter()
            .map(|row| {
                let state_text: String = row.try_get(7).map_err(Self::store_error)?;
                Ok(RunSummary {
                    run_id: RunId::from_uuid(uuid_from_text(
                        row.try_get(0).map_err(Self::store_error)?,
                    )?),
                    session_id: SessionId::from_uuid(uuid_from_text(
                        row.try_get(1).map_err(Self::store_error)?,
                    )?),
                    model: row.try_get(2).map_err(Self::store_error)?,
                    turns: row.try_get::<i64, _>(3).map_err(Self::store_error)?.max(0) as u32,
                    tool_calls: row.try_get::<i64, _>(4).map_err(Self::store_error)?.max(0) as u32,
                    input_tokens: row.try_get::<i64, _>(5).map_err(Self::store_error)?.max(0)
                        as u64,
                    output_tokens: row.try_get::<i64, _>(6).map_err(Self::store_error)?.max(0)
                        as u64,
                    state: serde_json::from_str::<AgentState>(&state_text)
                        .map_err(|e| SessionError::Backend(e.to_string()))?,
                    started_at_ms: row.try_get::<i64, _>(8).map_err(Self::store_error)?.max(0)
                        as u64,
                    finished_at_ms: row.try_get::<i64, _>(9).map_err(Self::store_error)?.max(0)
                        as u64,
                })
            })
            .collect()
    }
}
