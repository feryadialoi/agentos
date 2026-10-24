//! Durable execution state (SQLite): execution records, replayable events,
//! permission requests, decisions and audit records live in the same
//! database file as the session store.
//!
//! Durable vs ephemeral (brief §14): sessions/messages/execution records/
//! replayable events/permission decisions/audit rows are durable; Tokio
//! tasks, cancel tokens, live subscriber channels and connection state are
//! ephemeral and owned by the supervisor and hub modules.

use std::path::Path;

use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};
use std::str::FromStr as _;

use crate::api::RunStatus;

const DEFAULT: &str = r#"
CREATE TABLE IF NOT EXISTS executions (
    id TEXT PRIMARY KEY,
    session_id TEXT NOT NULL,
    status TEXT NOT NULL,
    model TEXT,
    input_text TEXT NOT NULL,
    error_class TEXT,
    error_message TEXT,
    cancel_reason TEXT,
    created_ms INTEGER NOT NULL,
    started_ms INTEGER,
    finished_ms INTEGER,
    turns INTEGER,
    tool_calls INTEGER,
    input_tokens INTEGER,
    output_tokens INTEGER,
    working_directory TEXT,
    principal TEXT,
    idempotency_key TEXT,
    request_hash TEXT
);
CREATE INDEX IF NOT EXISTS ix_exec_session ON executions(session_id);
CREATE UNIQUE INDEX IF NOT EXISTS ux_exec_idempotency
    ON executions(principal, idempotency_key)
    WHERE idempotency_key IS NOT NULL;
CREATE TABLE IF NOT EXISTS execution_events (
    execution_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    ts_ms INTEGER NOT NULL,
    event TEXT NOT NULL,
    PRIMARY KEY (execution_id, seq)
);
CREATE TABLE IF NOT EXISTS permission_requests (
    id TEXT PRIMARY KEY,
    execution_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    tool TEXT NOT NULL,
    input_json TEXT NOT NULL,
    side_effect TEXT NOT NULL,
    state TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    decided_ms INTEGER,
    decided_by TEXT
);
CREATE INDEX IF NOT EXISTS ix_perm_execution ON permission_requests(execution_id);
CREATE TABLE IF NOT EXISTS audit_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    category TEXT NOT NULL,
    actor TEXT NOT NULL,
    execution_id TEXT,
    session_id TEXT,
    action TEXT NOT NULL,
    detail_json TEXT
);
"#;

/// A durable execution record.
#[derive(Debug, Clone)]
pub struct ExecutionRow {
    pub id: String,
    pub session_id: String,
    pub status: RunStatus,
    pub model: Option<String>,
    pub input_text: String,
    pub error_class: Option<String>,
    pub error_message: Option<String>,
    pub cancel_reason: Option<String>,
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    pub finished_ms: Option<u64>,
    pub turns: Option<u32>,
    pub tool_calls: Option<u32>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub working_directory: Option<String>,
}

/// Terminal outcome fields for the transactional terminal stamp
/// ([`ExecutionStore::finish_and_emit`]); mirrors the registry's
/// terminal snapshot so the supervisor's finish paths wire one struct.
#[derive(Debug, Clone)]
pub struct TerminalOutcome {
    pub status: RunStatus,
    pub finished_ms: u64,
    pub turns: u32,
    pub tool_calls: u32,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub error_class: Option<String>,
    pub error_message: Option<String>,
    pub cancel_reason: Option<String>,
}

/// A stored replayable event.
#[derive(Debug, Clone)]
pub struct PersistedEvent {
    pub seq: u64,
    pub ts_ms: u64,
    /// Raw envelope JSON (schema-versioned).
    pub event: String,
}

/// A stored permission request.
#[derive(Debug, Clone)]
pub struct PermissionRow {
    pub id: String,
    pub execution_id: String,
    pub session_id: String,
    pub tool: String,
    pub input_json: String,
    pub side_effect: String,
    /// pending | allowed_once | allowed_session | denied | timeout | cancelled
    pub state: String,
    pub created_ms: u64,
    pub decided_ms: Option<u64>,
}

/// Persistent execution and event storage.
///
/// Write operations take the process-global sqlite write lock shared with
/// the session store (server mode opens both against one file, ADR 0017).
pub struct ExecutionStore {
    pool: SqlitePool,
}

impl ExecutionStore {
    /// Opens (creating or migrating as needed) the execution tables in `path`.
    ///
    /// The path is shared with the session store: one SQLite file per
    /// deployment is the default durable posture (brief §14).
    pub async fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        let url = format!("sqlite://{}", path.display());
        let options = SqliteConnectOptions::from_str(&url)
            .map_err(|e| e.to_string())?
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true)
            .foreign_keys(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::raw_sql(DEFAULT)
            .execute(&pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self { pool })
    }

    /// Opens the execution tables over an ALREADY-OPEN pool.
    ///
    /// The shared-pool pattern (ADR 0017): one SQLite pool serves both the
    /// session store and the execution state, so writers serialize at the
    /// driver level and no cross-pool writer races exist.
    pub async fn with_pool(pool: SqlitePool) -> Result<Self, String> {
        sqlx::raw_sql(DEFAULT)
            .execute(&pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self { pool })
    }

    /// Inserts a queued execution; returns `false` when the idempotency key
    /// is already used (the caller then replays or conflicts).
    pub async fn insert_execution(
        &self,
        row: &ExecutionRow,
        principal: &str,
        idempotency_key: Option<&str>,
        request_hash: Option<&str>,
    ) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO executions \
             (id, session_id, status, model, input_text, created_ms, working_directory, \
              principal, idempotency_key, request_hash) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&row.id)
        .bind(&row.session_id)
        .bind(status_text(row.status))
        .bind(&row.model)
        .bind(&row.input_text)
        .bind(row.created_ms as i64)
        .bind(&row.working_directory)
        .bind(principal)
        .bind(idempotency_key)
        .bind(request_hash)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(result.rows_affected() > 0)
    }

    /// Looks up an idempotency mapping: `(execution_id, request_hash)`.
    pub async fn find_idempotent(
        &self,
        principal: &str,
        key: &str,
    ) -> Result<Option<(String, String)>, String> {
        let row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT id, request_hash FROM executions \
             WHERE principal = ? AND idempotency_key = ?",
        )
        .bind(principal)
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(|(id, hash)| (id, hash.unwrap_or_default())))
    }

    pub async fn mark_started(&self, id: &str, started_ms: u64) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query("UPDATE executions SET status = 'running', started_ms = ? WHERE id = ?")
            .bind(started_ms as i64)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Marks `waiting_permission` (transient overlay over running).
    pub async fn mark_waiting_permission(&self, id: &str) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE executions SET status = 'waiting_permission' \
             WHERE id = ? AND status IN ('running')",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Returns from `waiting_permission` to `running`.
    pub async fn mark_running_again(&self, id: &str) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE executions SET status = 'running' \
             WHERE id = ? AND status = 'waiting_permission'",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Marks `cancelling` only for states that can still be cancelled.
    pub async fn mark_cancelling(&self, id: &str) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE executions SET status = 'cancelling' \
             WHERE id = ? AND status IN ('queued', 'running', 'waiting_permission')",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Stamps a terminal state; terminal rows are immutable afterwards.
    #[allow(clippy::too_many_arguments)]
    pub async fn finish_execution(
        &self,
        id: &str,
        status: RunStatus,
        finished_ms: u64,
        turns: Option<u32>,
        tool_calls: Option<u32>,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        error_class: Option<&str>,
        error_message: Option<&str>,
        cancel_reason: Option<&str>,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE executions SET \
                status = ?, finished_ms = ?, turns = ?, tool_calls = ?, \
                input_tokens = ?, output_tokens = ?, error_class = ?, \
                error_message = ?, cancel_reason = ? \
             WHERE id = ? AND status NOT IN ('completed', 'failed', 'cancelled')",
        )
        .bind(status_text(status))
        .bind(finished_ms as i64)
        .bind(turns.map(|t| t as i64))
        .bind(tool_calls.map(|t| t as i64))
        .bind(input_tokens.map(|t| t as i64))
        .bind(output_tokens.map(|t| t as i64))
        .bind(error_class)
        .bind(error_message)
        .bind(cancel_reason)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Stamps a terminal row state AND appends the terminal event in ONE
    /// transaction, so the two can never diverge (a terminal row without
    /// a terminal event would break the replay invariant "the durable log
    /// always ends terminally"). The row update keeps the existing
    /// terminal-immutability guard (`status NOT IN terminal`); the event
    /// is appended at MAX(seq)+1 read inside the transaction. The
    /// process-global write lock is held across the transaction.
    ///
    /// Like [`Self::finish_execution`], an already-terminal row is left
    /// as-is while the event append still proceeds — the no-duplicate-
    /// terminal guarantee lives in the supervisor's terminal stamp.
    ///
    /// Returns the sequence number used for the terminal event.
    pub async fn finish_and_emit(
        &self,
        id: &str,
        outcome: &TerminalOutcome,
        event: &crate::events::ExecutionEvent,
    ) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| format!("acquiring connection: {e}"))?;
        // BEGIN IMMEDIATE: take the write lock up front so the row update
        // and the event append cannot interleave with another writer's
        // event row between the two statements.
        sqlx::raw_sql("BEGIN IMMEDIATE")
            .execute(&mut *conn)
            .await
            .map_err(|e| format!("beginning terminal stamp: {e}"))?;
        let work = async {
            sqlx::query(
                "UPDATE executions SET \
                    status = ?, finished_ms = ?, turns = ?, tool_calls = ?, \
                    input_tokens = ?, output_tokens = ?, error_class = ?, \
                    error_message = ?, cancel_reason = ? \
                 WHERE id = ? AND status NOT IN ('completed', 'failed', 'cancelled')",
            )
            .bind(status_text(outcome.status))
            .bind(outcome.finished_ms as i64)
            .bind(Some(outcome.turns as i64))
            .bind(Some(outcome.tool_calls as i64))
            .bind(Some(outcome.input_tokens as i64))
            .bind(Some(outcome.output_tokens as i64))
            .bind(outcome.error_class.as_deref())
            .bind(outcome.error_message.as_deref())
            .bind(outcome.cancel_reason.as_deref())
            .bind(id)
            .execute(&mut *conn)
            .await
            .map_err(|e| format!("stamping terminal row: {e}"))?;
            let last_seq: Option<i64> =
                sqlx::query_scalar("SELECT MAX(seq) FROM execution_events WHERE execution_id = ?")
                    .bind(id)
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(|e| format!("reading terminal seq: {e}"))?;
            let seq = last_seq.unwrap_or(0).max(0) as u64 + 1;
            let json = format_execution_event(id, seq, outcome.finished_ms, event);
            sqlx::query(
                "INSERT OR IGNORE INTO execution_events (execution_id, seq, ts_ms, event) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(id)
            .bind(seq as i64)
            .bind(outcome.finished_ms as i64)
            .bind(&json)
            .execute(&mut *conn)
            .await
            .map_err(|e| format!("appending terminal event: {e}"))?;
            sqlx::raw_sql("COMMIT")
                .execute(&mut *conn)
                .await
                .map_err(|e| format!("committing terminal stamp: {e}"))?;
            Ok::<u64, String>(seq)
        };
        match work.await {
            Ok(seq) => Ok(seq),
            Err(message) => {
                let _ = sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await;
                Err(message)
            }
        }
    }

    /// The most recent execution row recorded for a session (code-only uses:
    /// introspecting a submission the HTTP layer answered without
    /// surfacing its id, e.g. a queue-saturation rejection).
    pub async fn latest_execution_for_session(
        &self,
        session_id: &str,
    ) -> Result<Option<ExecutionRow>, String> {
        let row: Option<ExecRowRaw> = sqlx::query_as(
            "SELECT id, session_id, status, model, input_text, error_class, error_message, \
                    cancel_reason, created_ms, started_ms, finished_ms, turns, tool_calls, \
                    input_tokens, output_tokens, working_directory \
             FROM executions WHERE session_id = ? \
             ORDER BY created_ms DESC, id DESC LIMIT 1",
        )
        .bind(session_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(ExecutionRow::from))
    }

    pub async fn get_execution(&self, id: &str) -> Result<Option<ExecutionRow>, String> {
        let row: Option<ExecRowRaw> = sqlx::query_as(
            "SELECT id, session_id, status, model, input_text, error_class, error_message, \
                    cancel_reason, created_ms, started_ms, finished_ms, turns, tool_calls, \
                    input_tokens, output_tokens, working_directory \
             FROM executions WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(ExecutionRow::from))
    }

    pub async fn append_event(
        &self,
        id: &str,
        seq: u64,
        ts_ms: u64,
        event: &str,
    ) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO execution_events (execution_id, seq, ts_ms, event) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(id)
        .bind(seq as i64)
        .bind(ts_ms as i64)
        .bind(event)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(result.rows_affected() > 0)
    }

    /// Events after `after_seq` in order (the replay bootstrap path).
    pub async fn load_events(
        &self,
        id: &str,
        after_seq: u64,
    ) -> Result<Vec<PersistedEvent>, String> {
        let rows: Vec<(i64, i64, String)> = sqlx::query_as(
            "SELECT seq, ts_ms, event FROM execution_events \
             WHERE execution_id = ? AND seq > ? ORDER BY seq ASC LIMIT 1000",
        )
        .bind(id)
        .bind(after_seq as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(seq, ts, event)| PersistedEvent {
                seq: seq.max(0) as u64,
                ts_ms: ts.max(0) as u64,
                event,
            })
            .collect())
    }

    /// Highest sequence persisted for an execution (`0` if unknown).
    #[allow(dead_code)]
    pub async fn max_event_seq(&self, id: &str) -> Result<u64, String> {
        let seq: Option<i64> =
            sqlx::query_scalar("SELECT MAX(seq) FROM execution_events WHERE execution_id = ?")
                .bind(id)
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        Ok(seq.unwrap_or(0).max(0) as u64)
    }

    pub async fn insert_permission_request(&self, row: &PermissionRow) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "INSERT INTO permission_requests \
             (id, execution_id, session_id, tool, input_json, side_effect, state, created_ms) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&row.id)
        .bind(&row.execution_id)
        .bind(&row.session_id)
        .bind(&row.tool)
        .bind(&row.input_json)
        .bind(&row.side_effect)
        .bind(&row.state)
        .bind(row.created_ms as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Records the decision/outcome for a permission request.
    pub async fn resolve_permission_request(
        &self,
        id: &str,
        state: &str,
        decided_ms: u64,
        decided_by: Option<&str>,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE permission_requests SET state = ?, decided_ms = ?, decided_by = ? \
             WHERE id = ? AND state = 'pending'",
        )
        .bind(state)
        .bind(decided_ms as i64)
        .bind(decided_by)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn get_permission(
        &self,
        execution_id: &str,
        id: &str,
    ) -> Result<Option<PermissionRow>, String> {
        let row: Option<PermissionRecorded> = sqlx::query_as(
            "SELECT id, execution_id, session_id, tool, input_json, side_effect, state, \
                        created_ms, decided_ms \
                 FROM permission_requests WHERE id = ? AND execution_id = ?",
        )
        .bind(id)
        .bind(execution_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(PermissionRow::from))
    }

    /// Permission requests for an execution (history + pending).
    pub async fn list_permissions(&self, execution_id: &str) -> Result<Vec<PermissionRow>, String> {
        let rows: Vec<PermissionRecorded> = sqlx::query_as(
            "SELECT id, execution_id, session_id, tool, input_json, side_effect, state, \
                        created_ms, decided_ms \
                 FROM permission_requests WHERE execution_id = ? ORDER BY created_ms ASC",
        )
        .bind(execution_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(PermissionRow::from).collect())
    }

    /// Appends a security-relevant audit record.
    pub async fn audit(
        &self,
        category: &str,
        actor: &str,
        execution_id: Option<&str>,
        session_id: Option<&str>,
        action: &str,
        detail: Option<&serde_json::Value>,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "INSERT INTO audit_log (ts_ms, category, actor, execution_id, session_id, action, detail_json) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(now_ms() as i64)
        .bind(category)
        .bind(actor)
        .bind(execution_id)
        .bind(session_id)
        .bind(action)
        .bind(detail.map(|d| d.to_string()))
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Startup recovery: in-flight executions are marked
    /// `failed`/`interrupted_by_restart` — no silent restart of side-effecting
    /// tools. Returns the number recovered, plus appends an
    /// `execution.failed` event per row.
    pub async fn recover_interrupted(&self) -> Result<Vec<String>, String> {
        let now = now_ms();
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT id, COALESCE((SELECT MAX(seq) FROM execution_events e \
               WHERE e.execution_id = executions.id), 0) \
             FROM executions \
             WHERE status IN ('queued', 'running', 'waiting_permission', 'cancelling')",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut recovered = Vec::with_capacity(rows.len());
        for (id, last_seq) in rows {
            sqlx::query(
                "UPDATE executions SET status = 'failed', error_class = 'interrupted_by_restart', \
                 error_message = 'the process restarted while this execution was \
                                  in flight; it was not resumed', finished_ms = ? \
                 WHERE id = ? AND status IN ('queued', 'running', 'waiting_permission', 'cancelling')",
            )
            .bind(now as i64)
            .bind(&id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            let event = format_execution_event(
                &id,
                (last_seq.max(0) as u64) + 1,
                now,
                &crate::events::ExecutionEvent::ExecutionFailed {
                    error_class: "interrupted_by_restart".into(),
                    error: "interrupted by process restart; not resumed (no durable \
                            checkpoints in this release)"
                        .into(),
                },
            );
            sqlx::query(
                "INSERT OR IGNORE INTO execution_events (execution_id, seq, ts_ms, event) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(&id)
            .bind(last_seq + 1)
            .bind(now as i64)
            .bind(&event)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
            recovered.push(id);
        }
        Ok(recovered)
    }

    /// Retention sweep for replayable events. Returns rows pruned.
    pub async fn prune_events(&self, older_than_ms: u64) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query("DELETE FROM execution_events WHERE ts_ms < ?")
            .bind(older_than_ms as i64)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(result.rows_affected())
    }

    /// Retention sweep for audit-log rows. Returns rows pruned.
    pub async fn prune_audit_log(&self, older_than_ms: u64) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query("DELETE FROM audit_log WHERE ts_ms < ?")
            .bind(older_than_ms as i64)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(result.rows_affected())
    }

    /// Retention sweep for permission-request rows. Returns rows pruned.
    pub async fn prune_permission_requests(&self, older_than_ms: u64) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query("DELETE FROM permission_requests WHERE created_ms < ?")
            .bind(older_than_ms as i64)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(result.rows_affected())
    }
}

struct ExecRowRaw {
    id: String,
    session_id: String,
    status: String,
    model: Option<String>,
    input_text: String,
    error_class: Option<String>,
    error_message: Option<String>,
    cancel_reason: Option<String>,
    created_ms: i64,
    started_ms: Option<i64>,
    finished_ms: Option<i64>,
    turns: Option<i64>,
    tool_calls: Option<i64>,
    input_tokens: Option<i64>,
    output_tokens: Option<i64>,
    working_directory: Option<String>,
}

impl sqlx::FromRow<'_, sqlx::sqlite::SqliteRow> for ExecRowRaw {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row;
        Ok(Self {
            id: row.try_get("id")?,
            session_id: row.try_get("session_id")?,
            status: row.try_get("status")?,
            model: row.try_get("model")?,
            input_text: row.try_get("input_text")?,
            error_class: row.try_get("error_class")?,
            error_message: row.try_get("error_message")?,
            cancel_reason: row.try_get("cancel_reason")?,
            created_ms: row.try_get("created_ms")?,
            started_ms: row.try_get("started_ms")?,
            finished_ms: row.try_get("finished_ms")?,
            turns: row.try_get("turns")?,
            tool_calls: row.try_get("tool_calls")?,
            input_tokens: row.try_get("input_tokens")?,
            output_tokens: row.try_get("output_tokens")?,
            working_directory: row.try_get("working_directory")?,
        })
    }
}

impl From<ExecRowRaw> for ExecutionRow {
    fn from(r: ExecRowRaw) -> Self {
        Self {
            id: r.id,
            session_id: r.session_id,
            status: status_from_text(&r.status),
            model: r.model,
            input_text: r.input_text,
            error_class: r.error_class,
            error_message: r.error_message,
            cancel_reason: r.cancel_reason,
            created_ms: r.created_ms.max(0) as u64,
            started_ms: r.started_ms.map(|v| v.max(0) as u64),
            finished_ms: r.finished_ms.map(|v| v.max(0) as u64),
            turns: r.turns.map(|v| v.max(0) as u32),
            tool_calls: r.tool_calls.map(|v| v.max(0) as u32),
            input_tokens: r.input_tokens.map(|v| v.max(0) as u64),
            output_tokens: r.output_tokens.map(|v| v.max(0) as u64),
            working_directory: r.working_directory,
        }
    }
}

/// Permission row as recorded in SQL (`state` column authoritative).
pub struct PermissionRecorded {
    pub id: String,
    pub execution_id: String,
    pub session_id: String,
    pub tool: String,
    pub input_json: String,
    pub side_effect: String,
    pub state: String,
    pub created_ms: i64,
    pub decided_ms: Option<i64>,
}

impl sqlx::FromRow<'_, sqlx::sqlite::SqliteRow> for PermissionRecorded {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row;
        Ok(Self {
            id: row.try_get("id")?,
            execution_id: row.try_get("execution_id")?,
            session_id: row.try_get("session_id")?,
            tool: row.try_get("tool")?,
            input_json: row.try_get("input_json")?,
            side_effect: row.try_get("side_effect")?,
            state: row.try_get("state")?,
            created_ms: row.try_get("created_ms")?,
            decided_ms: row.try_get("decided_ms")?,
        })
    }
}

impl From<PermissionRecorded> for PermissionRow {
    fn from(r: PermissionRecorded) -> Self {
        Self {
            id: r.id,
            execution_id: r.execution_id,
            session_id: r.session_id,
            tool: r.tool,
            input_json: r.input_json,
            side_effect: r.side_effect,
            state: r.state,
            created_ms: r.created_ms.max(0) as u64,
            decided_ms: r.decided_ms.map(|v| v.max(0) as u64),
        }
    }
}

pub fn status_text(status: RunStatus) -> &'static str {
    match status {
        RunStatus::Queued => "queued",
        RunStatus::Running => "running",
        RunStatus::WaitingPermission => "waiting_permission",
        RunStatus::Cancelling => "cancelling",
        RunStatus::Completed => "completed",
        RunStatus::Failed => "failed",
        RunStatus::Cancelled => "cancelled",
    }
}

pub fn status_from_text(text: &str) -> RunStatus {
    match text {
        "running" => RunStatus::Running,
        "waiting_permission" => RunStatus::WaitingPermission,
        "cancelling" => RunStatus::Cancelling,
        "completed" => RunStatus::Completed,
        "failed" => RunStatus::Failed,
        "cancelled" => RunStatus::Cancelled,
        _ => RunStatus::Queued,
    }
}

/// Serializes a terminal event to its stored form.
pub fn format_execution_event(
    id: &str,
    seq: u64,
    ts_ms: u64,
    event: &crate::events::ExecutionEvent,
) -> String {
    let envelope = crate::events::EventEnvelope::new(seq, ts_ms, id, event.clone());
    serde_json::to_string(&envelope).unwrap_or_else(|_| String::from("{}"))
}

/// Unix epoch milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::{ExecutionRow, ExecutionStore, RunStatus, TerminalOutcome, now_ms};
    use crate::events::ExecutionEvent;

    fn row(id: &str, status: RunStatus) -> ExecutionRow {
        ExecutionRow {
            id: id.into(),
            session_id: "00000000-0000-0000-0000-000000009999".into(),
            status,
            model: Some("mock/test".into()),
            input_text: "test input".into(),
            error_class: None,
            error_message: None,
            cancel_reason: None,
            created_ms: now_ms(),
            started_ms: None,
            finished_ms: None,
            turns: None,
            tool_calls: None,
            input_tokens: None,
            output_tokens: None,
            working_directory: None,
        }
    }

    /// The transactional terminal stamp writes the row and the terminal
    /// event together: log max seq is terminal and matches row.status.
    #[tokio::test]
    async fn finish_and_emit_stamps_row_and_terminal_event_together() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("db.sqlite3"))
            .await
            .expect("store");

        let queued = row("00000000-0000-0000-0000-000000000001", RunStatus::Queued);
        assert!(
            store
                .insert_execution(&queued, "local", None, None)
                .await
                .expect("insert")
        );

        let seq = store
            .finish_and_emit(
                &queued.id,
                &TerminalOutcome {
                    status: RunStatus::Failed,
                    finished_ms: 1234,
                    turns: 0,
                    tool_calls: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    error_class: Some("queue_full".into()),
                    error_message: Some("rejected".into()),
                    cancel_reason: None,
                },
                &ExecutionEvent::ExecutionFailed {
                    error_class: "queue_full".into(),
                    error: "rejected".into(),
                },
            )
            .await
            .expect("finish_and_emit");
        assert_eq!(seq, 1, "first terminal event lands at MAX(seq)+1");

        let stored = store
            .get_execution(&queued.id)
            .await
            .expect("store row")
            .expect("row present");
        assert_eq!(stored.status, RunStatus::Failed);
        assert_eq!(stored.finished_ms, Some(1234));
        assert_eq!(stored.error_class.as_deref(), Some("queue_full"));

        let events = store.load_events(&queued.id, 0).await.expect("events");
        let last = events.last().expect("terminal event present");
        let envelope: crate::events::EventEnvelope =
            serde_json::from_str(&last.event).expect("envelope parses");
        assert!(matches!(
            envelope.data.event,
            ExecutionEvent::ExecutionFailed { .. }
        ));
        assert_eq!(envelope.seq, last.seq, "log max seq == event seq");

        // A second stamp counts as attempted duplicate-terminal: the row
        // immutability guard keeps the FAILED status, while the event
        // append still proceeds (supervisor-side transition checks are
        // what prevent duplicate terminal *emissions*).
        store
            .finish_and_emit(
                &queued.id,
                &TerminalOutcome {
                    status: RunStatus::Cancelled,
                    finished_ms: 5678,
                    turns: 0,
                    tool_calls: 0,
                    input_tokens: 0,
                    output_tokens: 0,
                    error_class: None,
                    error_message: None,
                    cancel_reason: Some("shutdown".into()),
                },
                &ExecutionEvent::ExecutionCancelled {
                    reason: "shutdown".into(),
                },
            )
            .await
            .expect("second stamp");
        let unchanged = store
            .get_execution(&queued.id)
            .await
            .expect("store row")
            .expect("row present");
        assert_eq!(
            unchanged.status,
            RunStatus::Failed,
            "terminal rows are immutable"
        );
    }
}
