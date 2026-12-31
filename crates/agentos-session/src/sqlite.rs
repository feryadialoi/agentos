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

use crate::{RunSummary, SessionError, SessionStore, SessionSummary, USAGE_SLICE_MS, UsageSlice};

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
CREATE INDEX IF NOT EXISTS ix_sessions_title_updated
    ON sessions (title, updated_at_ms DESC, created_at_ms DESC);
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
        // Server mode opens additional pools (executions/events tables)
        // against the same file (ADR 0017); a busy timeout keeps the two
        // writers cooperating under WAL instead of failing fast with
        // SQLITE_BUSY.
        let options = SqliteConnectOptions::from_str(&url)
            .map_err(|e| SessionError::Backend(e.to_string()))?
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(|e| SessionError::Backend(e.to_string()))?;
        Self::from_pool(pool).await
    }

    /// Builds a store over an already-open pool (the shared-pool pattern:
    /// server mode reuses one pool for sessions and execution state).
    pub async fn from_pool(pool: SqlitePool) -> Result<Self, SessionError> {
        sqlx::raw_sql(MIGRATION)
            .execute(&pool)
            .await
            .map_err(|e| SessionError::Backend(e.to_string()))?;
        let store = Self { pool };
        store.add_cached_input_tokens().await?;
        Ok(store)
    }

    /// Adds the column to a database from before it. SQLite has no
    /// `ADD COLUMN IF NOT EXISTS`.
    async fn add_cached_input_tokens(&self) -> Result<(), SessionError> {
        let is_there = async || {
            sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info('runs') \
                 WHERE name = 'cached_input_tokens')",
            )
            .fetch_one(&self.pool)
            .await
            .map_err(Self::store_error)
        };
        if is_there().await? {
            return Ok(());
        }
        let added = sqlx::query("ALTER TABLE runs ADD COLUMN cached_input_tokens INTEGER")
            .execute(&self.pool)
            .await;
        match added {
            // Another program may have added it in between.
            Err(error) if !is_there().await? => Err(Self::store_error(error)),
            _ => Ok(()),
        }
    }

    /// The store's pool; callers may share it with sibling stores.
    pub fn pool(&self) -> &SqlitePool {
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

/// Process-global SQLite write lock.
///
/// Server mode overlaps writers (the agent's session store, the server's
/// own store handle and the execution/event store all target one file,
/// ADR 0017). Serializing writes at process scale keeps the
/// BEGIN IMMEDIATE transactions short and removes the CDC classes of
/// SQLITE_BUSY races that CUDA-style reader-writer overlaps otherwise
/// produce.
#[allow(clippy::await_holding_lock)]
pub fn global_write_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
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
    async fn check_available(&self) -> Result<(), SessionError> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(|e| SessionError::Backend(e.to_string()))?;
        Ok(())
    }

    async fn create_session(&self, title: &str) -> Result<SessionId, SessionError> {
        let id = SessionId::new();
        let now = i64::try_from(now_ms()).unwrap_or(0);
        let id_text = uuid_string(&id);
        let _guard = global_write_lock().lock().await;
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

    async fn latest_session_with_title(
        &self,
        title: &str,
    ) -> Result<Option<SessionId>, SessionError> {
        let id: Option<String> = sqlx::query_scalar(
            "SELECT id FROM sessions WHERE title = ? \
             ORDER BY updated_at_ms DESC, created_at_ms DESC LIMIT 1",
        )
        .bind(title)
        .fetch_optional(&self.pool)
        .await
        .map_err(Self::store_error)?;
        id.map(|id| uuid_from_text(id).map(SessionId::from_uuid))
            .transpose()
    }

    async fn append_message(
        &self,
        session: SessionId,
        message: &Message,
    ) -> Result<u32, SessionError> {
        let session_text = uuid_string(&session);
        // Single-statement atomic append inside the process-global write
        // lock (consistent ordering: global lock → pool lease; the pump's
        // event writer takes the same order, so no cross-writer deadlock).
        let _guard = global_write_lock().lock().await;
        let result = sqlx::query(
            "INSERT INTO messages (session_id, seq, message_id, role, content) \
             SELECT ?, COALESCE(MAX(seq) + 1, 0), ?, ?, ? FROM messages WHERE session_id = ?",
        )
        .bind(&session_text)
        .bind(message.id.to_string())
        .bind(message.role.as_str())
        .bind(
            serde_json::to_string(&message.content)
                .map_err(|e| SessionError::Backend(e.to_string()))?,
        )
        .bind(&session_text)
        .execute(&self.pool)
        .await
        .map_err(Self::store_error)?;
        let _ = result.rows_affected();

        // The stored sequence grounds ordering; a follow-up read through
        // the same pool keeps the summary consistent.
        let stored: i64 =
            sqlx::query_scalar("SELECT COALESCE(MAX(seq), 0) FROM messages WHERE session_id = ?")
                .bind(&session_text)
                .fetch_one(&self.pool)
                .await
                .map_err(Self::store_error)?;
        let now = i64::try_from(now_ms()).unwrap_or(0);
        sqlx::query("UPDATE sessions SET updated_at_ms = ? WHERE id = ?")
            .bind(now)
            .bind(&session_text)
            .execute(&self.pool)
            .await
            .map_err(Self::store_error)?;
        Ok(stored.try_into().unwrap_or(0))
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

    async fn delete_session(&self, session: SessionId) -> Result<(), SessionError> {
        let session_text = uuid_string(&session);
        let _guard = global_write_lock().lock().await;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(Self::store_error)?;
        sqlx::query("DELETE FROM messages WHERE session_id = ?")
            .bind(&session_text)
            .execute(&mut *tx)
            .await
            .map_err(Self::store_error)?;
        sqlx::query("DELETE FROM runs WHERE session_id = ?")
            .bind(&session_text)
            .execute(&mut *tx)
            .await
            .map_err(Self::store_error)?;
        // The session row's presence is the deleted-vs-not-found signal.
        let result = sqlx::query("DELETE FROM sessions WHERE id = ?")
            .bind(&session_text)
            .execute(&mut *tx)
            .await
            .map_err(Self::store_error)?;
        if result.rows_affected() == 0 {
            return Err(SessionError::NotFound(session));
        }
        tx.commit().await.map_err(Self::store_error)?;
        Ok(())
    }

    async fn record_run(&self, run: &RunSummary) -> Result<(), SessionError> {
        sqlx::query(
            "INSERT OR REPLACE INTO runs \
             (run_id, session_id, model, turns, tool_calls, input_tokens, output_tokens, \
              state, started_at_ms, finished_at_ms, cached_input_tokens) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
        .bind(
            run.cached_input_tokens
                .map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX)),
        )
        .execute(&self.pool)
        .await
        .map_err(Self::store_error)?;
        Ok(())
    }

    async fn usage_since(&self, since_ms: u64) -> Result<Vec<UsageSlice>, SessionError> {
        type Row = (i64, String, i64, i64, i64, i64, i64);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT finished_at_ms / ?1 * ?1, model, count(*), \
                    coalesce(sum(input_tokens), 0), coalesce(sum(output_tokens), 0), \
                    coalesce(sum(cached_input_tokens), 0), \
                    coalesce(sum(input_tokens) FILTER \
                             (WHERE cached_input_tokens IS NOT NULL), 0) \
             FROM runs WHERE finished_at_ms >= ?2 GROUP BY 1, 2 ORDER BY 1, 2",
        )
        .bind(USAGE_SLICE_MS as i64)
        .bind(i64::try_from(since_ms).unwrap_or(i64::MAX))
        .fetch_all(&self.pool)
        .await
        .map_err(Self::store_error)?;
        let count = |value: i64| value.max(0) as u64;
        let slices = rows.into_iter().map(|row| UsageSlice {
            at_ms: count(row.0),
            model: row.1,
            runs: count(row.2),
            input_tokens: count(row.3),
            output_tokens: count(row.4),
            cached_input_tokens: count(row.5),
            cache_known_input_tokens: count(row.6),
        });
        Ok(slices.collect())
    }

    fn sqlite_pool_handle(&self) -> Option<sqlx::SqlitePool> {
        Some(self.pool.clone())
    }

    async fn list_runs(&self, session: SessionId) -> Result<Vec<RunSummary>, SessionError> {
        let session_text = uuid_string(&session);
        let rows = sqlx::query(
            "SELECT run_id, session_id, model, turns, tool_calls, input_tokens, output_tokens, \
                    state, started_at_ms, finished_at_ms, cached_input_tokens \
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
                    cached_input_tokens: row
                        .try_get::<Option<i64>, _>(10)
                        .map_err(Self::store_error)?
                        .map(|tokens| tokens.max(0) as u64),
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
