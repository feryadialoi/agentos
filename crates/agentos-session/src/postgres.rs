//! PostgreSQL session store for production deployments.

use agentos_core::ids::{MessageId, RunId, SessionId};
use agentos_core::message::{ContentBlock, Message, Role};
use agentos_core::state::AgentState;
use async_trait::async_trait;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::{RunSummary, SessionError, SessionStore, SessionSummary, USAGE_SLICE_MS, UsageSlice};

const MIGRATION: &str = r#"
-- One program at a time, until the end of these statements: they are one
-- transaction. Two that start together would block each other for good.
SELECT pg_advisory_xact_lock(4707175936158023);
CREATE TABLE IF NOT EXISTS sessions (
    id UUID PRIMARY KEY,
    title TEXT NOT NULL,
    created_at_ms BIGINT NOT NULL,
    updated_at_ms BIGINT NOT NULL
);
CREATE TABLE IF NOT EXISTS messages (
    session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    seq BIGINT NOT NULL,
    message_id UUID NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
    content JSONB NOT NULL,
    PRIMARY KEY (session_id, seq),
    UNIQUE (session_id, message_id)
);
CREATE INDEX IF NOT EXISTS ix_messages_session_sequence
    ON messages (session_id, seq);
CREATE TABLE IF NOT EXISTS runs (
    run_id UUID PRIMARY KEY,
    session_id UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
    model TEXT NOT NULL,
    turns BIGINT NOT NULL,
    tool_calls BIGINT NOT NULL,
    input_tokens BIGINT NOT NULL,
    output_tokens BIGINT NOT NULL,
    state JSONB NOT NULL,
    started_at_ms BIGINT NOT NULL,
    finished_at_ms BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_runs_session_started
    ON runs (session_id, started_at_ms DESC);
CREATE INDEX IF NOT EXISTS ix_sessions_title_updated
    ON sessions (title, updated_at_ms DESC, created_at_ms DESC);
-- Asked first, because ALTER TABLE locks the table even with nothing to do.
DO $$ BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_attribute
                   WHERE attrelid = 'runs'::regclass AND attname = 'cached_input_tokens') THEN
        ALTER TABLE runs ADD COLUMN IF NOT EXISTS cached_input_tokens BIGINT;
    END IF;
END $$;
"#;

/// PostgreSQL-backed [`SessionStore`].
pub struct PostgresSessionStore {
    pool: PgPool,
}

impl PostgresSessionStore {
    /// Connects to PostgreSQL and applies idempotent schema migrations.
    pub async fn connect(database_url: &str) -> Result<Self, SessionError> {
        let pool = PgPool::connect(database_url).await.map_err(backend)?;
        Self::from_pool(pool).await
    }

    /// Builds a store over a shared PostgreSQL pool.
    pub async fn from_pool(pool: PgPool) -> Result<Self, SessionError> {
        sqlx::raw_sql(MIGRATION)
            .execute(&pool)
            .await
            .map_err(backend)?;
        Ok(Self { pool })
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

#[async_trait]
impl SessionStore for PostgresSessionStore {
    async fn check_available(&self) -> Result<(), SessionError> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map_err(backend)?;
        Ok(())
    }

    async fn create_session(&self, title: &str) -> Result<SessionId, SessionError> {
        let id = SessionId::new();
        let now = now_ms();
        sqlx::query(
            "INSERT INTO sessions (id, title, created_at_ms, updated_at_ms) VALUES ($1,$2,$3,$3)",
        )
        .bind(id.as_uuid())
        .bind(title)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        Ok(id)
    }

    async fn get_session(&self, id: SessionId) -> Result<SessionSummary, SessionError> {
        let row = sqlx::query(
            "SELECT s.title, s.created_at_ms, s.updated_at_ms, COUNT(m.seq) AS message_count
             FROM sessions s LEFT JOIN messages m ON m.session_id=s.id
             WHERE s.id=$1 GROUP BY s.id",
        )
        .bind(id.as_uuid())
        .fetch_optional(&self.pool)
        .await
        .map_err(backend)?
        .ok_or(SessionError::NotFound(id))?;
        Ok(SessionSummary {
            id,
            title: row.try_get("title").map_err(backend)?,
            created_at_ms: unsigned(row.try_get("created_at_ms").map_err(backend)?),
            updated_at_ms: unsigned(row.try_get("updated_at_ms").map_err(backend)?),
            message_count: unsigned(row.try_get("message_count").map_err(backend)?) as u32,
        })
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, SessionError> {
        let rows = sqlx::query(
            "SELECT s.id, s.title, s.created_at_ms, s.updated_at_ms,
                    COUNT(m.seq) AS message_count
             FROM sessions s LEFT JOIN messages m ON m.session_id=s.id
             GROUP BY s.id ORDER BY s.updated_at_ms DESC, s.created_at_ms DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        rows.into_iter()
            .map(|row| {
                Ok(SessionSummary {
                    id: SessionId::from_uuid(row.try_get("id").map_err(backend)?),
                    title: row.try_get("title").map_err(backend)?,
                    created_at_ms: unsigned(row.try_get("created_at_ms").map_err(backend)?),
                    updated_at_ms: unsigned(row.try_get("updated_at_ms").map_err(backend)?),
                    message_count: unsigned(row.try_get("message_count").map_err(backend)?) as u32,
                })
            })
            .collect()
    }

    async fn latest_session_with_title(
        &self,
        title: &str,
    ) -> Result<Option<SessionId>, SessionError> {
        let id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM sessions WHERE title=$1
             ORDER BY updated_at_ms DESC, created_at_ms DESC LIMIT 1",
        )
        .bind(title)
        .fetch_optional(&self.pool)
        .await
        .map_err(backend)?;
        Ok(id.map(SessionId::from_uuid))
    }

    async fn append_message(
        &self,
        session: SessionId,
        message: &Message,
    ) -> Result<u32, SessionError> {
        let mut tx = self.pool.begin().await.map_err(backend)?;
        let exists =
            sqlx::query_scalar::<_, Uuid>("SELECT id FROM sessions WHERE id=$1 FOR UPDATE")
                .bind(session.as_uuid())
                .fetch_optional(&mut *tx)
                .await
                .map_err(backend)?;
        if exists.is_none() {
            return Err(SessionError::NotFound(session));
        }
        let seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq) + 1, 0) FROM messages WHERE session_id=$1",
        )
        .bind(session.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .map_err(backend)?;
        sqlx::query(
            "INSERT INTO messages (session_id, seq, message_id, role, content)
             VALUES ($1,$2,$3,$4,$5)",
        )
        .bind(session.as_uuid())
        .bind(seq)
        .bind(message.id.as_uuid())
        .bind(message.role.as_str())
        .bind(sqlx::types::Json(&message.content))
        .execute(&mut *tx)
        .await
        .map_err(backend)?;
        sqlx::query("UPDATE sessions SET updated_at_ms=$2 WHERE id=$1")
            .bind(session.as_uuid())
            .bind(now_ms())
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        tx.commit().await.map_err(backend)?;
        Ok(unsigned(seq).try_into().unwrap_or(u32::MAX))
    }

    async fn load_messages(&self, session: SessionId) -> Result<Vec<Message>, SessionError> {
        let exists =
            sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=$1)")
                .bind(session.as_uuid())
                .fetch_one(&self.pool)
                .await
                .map_err(backend)?;
        if !exists {
            return Err(SessionError::NotFound(session));
        }
        let rows = sqlx::query(
            "SELECT message_id, role, content FROM messages WHERE session_id=$1 ORDER BY seq",
        )
        .bind(session.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        rows.into_iter().map(message_from_row).collect()
    }

    async fn record_run(&self, run: &RunSummary) -> Result<(), SessionError> {
        sqlx::query(
            "INSERT INTO runs
             (run_id, session_id, model, turns, tool_calls, input_tokens, output_tokens,
              state, started_at_ms, finished_at_ms, cached_input_tokens)
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)
             ON CONFLICT (run_id) DO UPDATE SET
               session_id=EXCLUDED.session_id, model=EXCLUDED.model, turns=EXCLUDED.turns,
               tool_calls=EXCLUDED.tool_calls, input_tokens=EXCLUDED.input_tokens,
               output_tokens=EXCLUDED.output_tokens, state=EXCLUDED.state,
               started_at_ms=EXCLUDED.started_at_ms, finished_at_ms=EXCLUDED.finished_at_ms,
               cached_input_tokens=EXCLUDED.cached_input_tokens",
        )
        .bind(run.run_id.as_uuid())
        .bind(run.session_id.as_uuid())
        .bind(&run.model)
        .bind(i64::from(run.turns))
        .bind(i64::from(run.tool_calls))
        .bind(signed(run.input_tokens))
        .bind(signed(run.output_tokens))
        .bind(sqlx::types::Json(&run.state))
        .bind(signed(run.started_at_ms))
        .bind(signed(run.finished_at_ms))
        .bind(run.cached_input_tokens.map(signed))
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        Ok(())
    }

    async fn list_runs(&self, session: SessionId) -> Result<Vec<RunSummary>, SessionError> {
        let rows = sqlx::query(
            "SELECT run_id, session_id, model, turns, tool_calls, input_tokens, output_tokens,
                    state, started_at_ms, finished_at_ms, cached_input_tokens
             FROM runs WHERE session_id=$1 ORDER BY started_at_ms DESC",
        )
        .bind(session.as_uuid())
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        rows.into_iter().map(run_from_row).collect()
    }

    async fn usage_since(&self, since_ms: u64) -> Result<Vec<UsageSlice>, SessionError> {
        type Row = (i64, String, i64, i64, i64, i64, i64);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT finished_at_ms / $1 * $1, model, count(*),
                    coalesce(sum(input_tokens), 0)::BIGINT,
                    coalesce(sum(output_tokens), 0)::BIGINT,
                    coalesce(sum(cached_input_tokens), 0)::BIGINT,
                    coalesce(sum(input_tokens) FILTER
                             (WHERE cached_input_tokens IS NOT NULL), 0)::BIGINT
             FROM runs WHERE finished_at_ms >= $2 GROUP BY 1, 2 ORDER BY 1, 2",
        )
        .bind(signed(USAGE_SLICE_MS))
        .bind(signed(since_ms))
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?;
        let slices = rows.into_iter().map(|row| UsageSlice {
            at_ms: unsigned(row.0),
            model: row.1,
            runs: unsigned(row.2),
            input_tokens: unsigned(row.3),
            output_tokens: unsigned(row.4),
            cached_input_tokens: unsigned(row.5),
            cache_known_input_tokens: unsigned(row.6),
        });
        Ok(slices.collect())
    }

    async fn delete_session(&self, session: SessionId) -> Result<(), SessionError> {
        let result = sqlx::query("DELETE FROM sessions WHERE id=$1")
            .bind(session.as_uuid())
            .execute(&self.pool)
            .await
            .map_err(backend)?;
        if result.rows_affected() == 0 {
            return Err(SessionError::NotFound(session));
        }
        Ok(())
    }

    fn postgres_pool_handle(&self) -> Option<PgPool> {
        Some(self.pool.clone())
    }
}

fn message_from_row(row: sqlx::postgres::PgRow) -> Result<Message, SessionError> {
    let role: String = row.try_get("role").map_err(backend)?;
    let role = match role.as_str() {
        "user" => Role::User,
        "assistant" => Role::Assistant,
        other => return Err(SessionError::Backend(format!("unknown role {other:?}"))),
    };
    let content: sqlx::types::Json<Vec<ContentBlock>> = row.try_get("content").map_err(backend)?;
    Ok(Message {
        id: MessageId::from_uuid(row.try_get("message_id").map_err(backend)?),
        role,
        content: content.0,
    })
}

fn run_from_row(row: sqlx::postgres::PgRow) -> Result<RunSummary, SessionError> {
    let state: sqlx::types::Json<AgentState> = row.try_get("state").map_err(backend)?;
    Ok(RunSummary {
        run_id: RunId::from_uuid(row.try_get("run_id").map_err(backend)?),
        session_id: SessionId::from_uuid(row.try_get("session_id").map_err(backend)?),
        model: row.try_get("model").map_err(backend)?,
        turns: unsigned(row.try_get("turns").map_err(backend)?) as u32,
        tool_calls: unsigned(row.try_get("tool_calls").map_err(backend)?) as u32,
        input_tokens: unsigned(row.try_get("input_tokens").map_err(backend)?),
        output_tokens: unsigned(row.try_get("output_tokens").map_err(backend)?),
        cached_input_tokens: row
            .try_get::<Option<i64>, _>("cached_input_tokens")
            .map_err(backend)?
            .map(unsigned),
        state: state.0,
        started_at_ms: unsigned(row.try_get("started_at_ms").map_err(backend)?),
        finished_at_ms: unsigned(row.try_get("finished_at_ms").map_err(backend)?),
    })
}

fn now_ms() -> i64 {
    signed(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
    )
}

fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn unsigned(value: i64) -> u64 {
    value.max(0) as u64
}

fn backend(error: impl std::fmt::Display) -> SessionError {
    SessionError::Backend(error.to_string())
}
