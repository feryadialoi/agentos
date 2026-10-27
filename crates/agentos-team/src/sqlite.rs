//! SQLite backend for [`WorkflowStore`] (ADR 0033) — the same
//! conventions as `agentos-session`'s SQLite backend: per-call
//! connections from a bounded pool, WAL journaling, a process-global
//! write lock serializing BEGIN IMMEDIATE writes, and commit-atomic
//! transitions (the task row and its audit transition row commit in the
//! same transaction: **persist-before-ack**).

use async_trait::async_trait;
use sqlx::sqlite::SqlitePoolOptions;
use sqlx::{Row, SqlitePool};

use crate::WorkflowId;
use crate::approvals::{ApprovalDecision, ApprovalRequest};
use crate::comm::AgentMessage;
use crate::error::WorkflowError;
use crate::events::WorkflowEvent;
use crate::plan::WorkflowPlan;
use crate::state::{TaskState, WorkflowPhase};
use crate::store::{GateResult, TaskRecord, TransitionRecord, WorkflowRecord, WorkflowStore};

const MIGRATION: &str = r#"
CREATE TABLE IF NOT EXISTS team_workflows (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    goal TEXT NOT NULL,
    phase TEXT NOT NULL,
    plan_json TEXT NOT NULL,
    team_json TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    terminal_detail TEXT
);
CREATE TABLE IF NOT EXISTS team_tasks (
    workflow_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    state TEXT NOT NULL,
    record_json TEXT NOT NULL,
    PRIMARY KEY (workflow_id, task_id)
);
CREATE TABLE IF NOT EXISTS team_transitions (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    workflow_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    from_state TEXT NOT NULL,
    to_state TEXT NOT NULL,
    reason TEXT NOT NULL,
    evidence TEXT,
    at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS team_messages (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    workflow_id TEXT NOT NULL,
    message_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS team_gate_results (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    workflow_id TEXT NOT NULL,
    gate TEXT NOT NULL,
    verdict TEXT NOT NULL,
    round INTEGER NOT NULL,
    evidence_json TEXT NOT NULL,
    at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS team_approvals (
    workflow_id TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    request_json TEXT NOT NULL,
    PRIMARY KEY (workflow_id, fingerprint)
);
CREATE TABLE IF NOT EXISTS team_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    workflow_id TEXT NOT NULL,
    event_json TEXT NOT NULL
);
"#;

fn store_error(e: impl std::fmt::Debug) -> WorkflowError {
    WorkflowError::Store(format!("{e:?}"))
}

fn to_ms(value: i64) -> u64 {
    u64::try_from(value).unwrap_or_default()
}

fn from_ms(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

async fn task_state_from_row(row: &sqlx::sqlite::SqliteRow) -> TaskState {
    let text: String = row.try_get("state").unwrap_or_default();
    serde_json::from_str(&format!("\"{text}\"")).unwrap_or(TaskState::Pending)
}

/// Serializes a tiny serde enum to its bare variant text (for TEXT
/// columns); single-word variants only, which every stored enum is.
fn enum_text<T: serde::Serialize>(value: &T) -> String {
    serde_json::to_string(value)
        .unwrap_or_else(|_| "\"pending\"".into())
        .trim_matches('"')
        .to_owned()
}

#[allow(clippy::await_holding_lock)]
async fn global_write_lock() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

/// Durable workflow state in SQLite.
#[derive(Debug)]
pub struct SqliteWorkflowStore {
    pool: SqlitePool,
}

impl SqliteWorkflowStore {
    /// Opens (creating when absent) a workflow store at `path`.
    pub async fn open(path: &str) -> Result<Self, WorkflowError> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    WorkflowError::Store(format!("db dir {}: {e}", parent.display()))
                })?;
            }
        }
        let options = sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(sqlx::sqlite::SqliteJournalMode::Wal)
            .synchronous(sqlx::sqlite::SqliteSynchronous::Full)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .map_err(store_error)?;
        sqlx::raw_sql(MIGRATION)
            .execute(&pool)
            .await
            .map_err(store_error)?;
        Ok(Self { pool })
    }

    /// Store over an already-open pool (shared-pool server mode).
    pub async fn from_pool(pool: SqlitePool) -> Result<Self, WorkflowError> {
        sqlx::raw_sql(MIGRATION)
            .execute(&pool)
            .await
            .map_err(store_error)?;
        Ok(Self { pool })
    }

    /// The pool; callers may share it with sibling stores.
    pub fn pool(&self) -> &SqlitePool {
        &self.pool
    }

    fn record_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<WorkflowRecord, WorkflowError> {
        let id_text: String = row.try_get("id").map_err(store_error)?;
        let plan_json: String = row.try_get("plan_json").map_err(store_error)?;
        let team_json: String = row.try_get("team_json").map_err(store_error)?;
        let plan: WorkflowPlan = serde_json::from_str(&plan_json).map_err(store_error)?;
        let team: crate::spec::TeamConfig =
            serde_json::from_str(&team_json).map_err(store_error)?;
        let phase_text: String = row.try_get("phase").map_err(store_error)?;
        let phase: WorkflowPhase =
            serde_json::from_str(&format!("\"{phase_text}\"")).map_err(store_error)?;
        Ok(WorkflowRecord {
            id: WorkflowId(id_text),
            name: row.try_get("name").map_err(store_error)?,
            goal: row.try_get("goal").map_err(store_error)?,
            phase,
            plan,
            team,
            created_at_ms: to_ms(
                row.try_get::<i64, _>("created_at_ms")
                    .map_err(store_error)?,
            ),
            updated_at_ms: to_ms(
                row.try_get::<i64, _>("updated_at_ms")
                    .map_err(store_error)?,
            ),
            terminal_detail: row.try_get("terminal_detail").ok(),
        })
    }

    fn task_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<TaskRecord, WorkflowError> {
        let record_json: String = row.try_get("record_json").map_err(store_error)?;
        serde_json::from_str(&record_json).map_err(store_error)
    }

    fn message_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<AgentMessage, WorkflowError> {
        let json: String = row.try_get("message_json").map_err(store_error)?;
        serde_json::from_str(&json).map_err(store_error)
    }

    fn event_from_row(
        row: &sqlx::sqlite::SqliteRow,
    ) -> Result<(u64, WorkflowEvent), WorkflowError> {
        let json: String = row.try_get("event_json").map_err(store_error)?;
        let seq: i64 = row.try_get("seq").map_err(store_error)?;
        Ok((
            to_ms(seq),
            serde_json::from_str(&json).map_err(store_error)?,
        ))
    }

    fn gate_from_row(row: &sqlx::sqlite::SqliteRow) -> Result<GateResult, WorkflowError> {
        let evidence_json: String = row.try_get("evidence_json").map_err(store_error)?;
        let verdict_text: String = row.try_get("verdict").map_err(store_error)?;
        let verdict: crate::events::GateVerdict =
            serde_json::from_str(&format!("\"{verdict_text}\"")).map_err(store_error)?;
        let round: i64 = row.try_get("round").map_err(store_error)?;
        Ok(GateResult {
            gate: row.try_get("gate").map_err(store_error)?,
            verdict,
            round: u32::try_from(round).unwrap_or(0),
            evidence: serde_json::from_str(&evidence_json).map_err(store_error)?,
            at_ms: to_ms(row.try_get::<i64, _>("at_ms").map_err(store_error)?),
        })
    }
}

fn workflow_row_values(
    record: &WorkflowRecord,
) -> (
    String,
    String,
    String,
    String,
    String,
    String,
    i64,
    i64,
    Option<String>,
) {
    (
        record.id.0.clone(),
        record.name.clone(),
        record.goal.clone(),
        enum_text(&record.phase),
        serde_json::to_string(&record.plan).unwrap_or_else(|_| "{}".into()),
        serde_json::to_string(&record.team).unwrap_or_else(|_| "{}".into()),
        from_ms(record.created_at_ms),
        from_ms(record.updated_at_ms),
        record.terminal_detail.clone(),
    )
}

#[async_trait]
impl WorkflowStore for SqliteWorkflowStore {
    async fn create_workflow(&self, wf: &WorkflowRecord) -> Result<(), WorkflowError> {
        let (id, name, goal, phase, plan_json, team_json, created, updated, terminal) =
            workflow_row_values(wf);
        let _guard = global_write_lock().await;
        sqlx::query(
            "INSERT INTO team_workflows \
             (id, name, goal, phase, plan_json, team_json, created_at_ms, \
              updated_at_ms, terminal_detail) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&name)
        .bind(&goal)
        .bind(&phase)
        .bind(&plan_json)
        .bind(&team_json)
        .bind(created)
        .bind(updated)
        .bind(terminal)
        .execute(&self.pool)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn get_workflow(&self, id: &WorkflowId) -> Result<Option<WorkflowRecord>, WorkflowError> {
        let row = sqlx::query(
            "SELECT id, name, goal, phase, plan_json, team_json, created_at_ms, \
             updated_at_ms, terminal_detail FROM team_workflows WHERE id = ?",
        )
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(store_error)?;
        row.map(|row| Self::record_from_row(&row)).transpose()
    }

    async fn list_workflows(&self) -> Result<Vec<WorkflowRecord>, WorkflowError> {
        let rows = sqlx::query(
            "SELECT id, name, goal, phase, plan_json, team_json, created_at_ms, \
             updated_at_ms, terminal_detail FROM team_workflows \
             ORDER BY created_at_ms DESC",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(store_error)?;
        rows.iter().map(Self::record_from_row).collect()
    }

    async fn set_phase(
        &self,
        id: &WorkflowId,
        phase: WorkflowPhase,
        detail: Option<String>,
    ) -> Result<(), WorkflowError> {
        let _guard = global_write_lock().await;
        let result = sqlx::query(
            "UPDATE team_workflows SET phase = ?, updated_at_ms = ?, \
             terminal_detail = COALESCE(?, terminal_detail) WHERE id = ?",
        )
        .bind(enum_text(&phase))
        .bind(from_ms(crate::now_ms()))
        .bind(detail)
        .bind(&id.0)
        .execute(&self.pool)
        .await
        .map_err(store_error)?;
        if result.rows_affected() == 0 {
            return Err(WorkflowError::UnknownWorkflow(id.to_string()));
        }
        Ok(())
    }

    async fn put_tasks(&self, id: &WorkflowId, tasks: &[TaskRecord]) -> Result<(), WorkflowError> {
        let _guard = global_write_lock().await;
        for task in tasks {
            let record_json = serde_json::to_string(task).map_err(store_error)?;
            sqlx::query(
                "INSERT INTO team_tasks (workflow_id, task_id, state, record_json) \
                 VALUES (?, ?, ?, ?) \
                 ON CONFLICT(workflow_id, task_id) DO UPDATE SET \
                 state = excluded.state, record_json = excluded.record_json",
            )
            .bind(&id.0)
            .bind(&task.def.id)
            .bind(enum_text(&task.state))
            .bind(&record_json)
            .execute(&self.pool)
            .await
            .map_err(store_error)?;
        }
        Ok(())
    }

    async fn get_tasks(&self, id: &WorkflowId) -> Result<Vec<TaskRecord>, WorkflowError> {
        let rows = sqlx::query(
            "SELECT task_id, state, record_json FROM team_tasks \
             WHERE workflow_id = ?",
        )
        .bind(&id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(store_error)?;
        rows.iter().map(Self::task_from_row).collect()
    }

    async fn record_transition(
        &self,
        id: &WorkflowId,
        task_id: &str,
        to: TaskState,
        agent: Option<String>,
        reason: String,
        evidence: Option<String>,
    ) -> Result<u64, WorkflowError> {
        let _guard = global_write_lock().await;
        // One transaction: task row + audit row, commit-atomic
        // (persist-before-ack — the transition did not happen unless
        // both rows commit).
        let mut tx = self.pool.begin().await.map_err(store_error)?;
        let task: Option<sqlx::sqlite::SqliteRow> = sqlx::query(
            "SELECT task_id, state, record_json FROM team_tasks \
             WHERE workflow_id = ? AND task_id = ?",
        )
        .bind(&id.0)
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(store_error)?;
        let Some(row) = task else {
            return Err(WorkflowError::UnknownTask(task_id.to_owned()));
        };
        let mut record = Self::task_from_row(&row)?;
        let from_state = task_state_from_row(&row).await;
        if !to.accepts_from(from_state) {
            return Err(WorkflowError::StateTransition {
                task: task_id.to_owned(),
                from: from_state,
                to,
            });
        }
        record.state = to;
        record.detail = reason.clone();
        record.last_activity_ms = crate::now_ms();
        if to == TaskState::Running {
            record.started_at_ms = Some(record.last_activity_ms);
        } else if to.is_terminal() || to == TaskState::Ready {
            record.started_at_ms = None;
        }
        if let Some(agent) = &agent {
            record.assigned_to = Some(agent.clone());
        } else if to.is_terminal() {
            record.assigned_to = None;
        }
        if to == TaskState::Assigned {
            record.attempts = record.attempts.saturating_add(1);
        }
        let at_ms = from_ms(record.last_activity_ms);
        sqlx::query(
            "UPDATE team_tasks SET state = ?, record_json = ? \
             WHERE workflow_id = ? AND task_id = ?",
        )
        .bind(enum_text(&record.state))
        .bind(serde_json::to_string(&record).map_err(store_error)?)
        .bind(&id.0)
        .bind(task_id)
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
        sqlx::query(
            "INSERT INTO team_transitions \
             (workflow_id, task_id, from_state, to_state, reason, evidence, at_ms) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id.0)
        .bind(task_id)
        .bind(enum_text(&from_state))
        .bind(enum_text(&to))
        .bind(&reason)
        .bind(&evidence)
        .bind(at_ms)
        .execute(&mut *tx)
        .await
        .map_err(store_error)?;
        sqlx::query("UPDATE team_workflows SET updated_at_ms = ? WHERE id = ?")
            .bind(at_ms)
            .bind(&id.0)
            .execute(&mut *tx)
            .await
            .map_err(store_error)?;
        let seq: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(seq), 0) FROM team_transitions WHERE workflow_id = ?",
        )
        .bind(&id.0)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_error)?;
        tx.commit().await.map_err(store_error)?;
        Ok(to_ms(seq))
    }

    async fn list_transitions(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<TransitionRecord>, WorkflowError> {
        let rows = sqlx::query(
            "SELECT seq, task_id, from_state, to_state, reason, evidence, at_ms \
             FROM team_transitions WHERE workflow_id = ? ORDER BY seq",
        )
        .bind(&id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(store_error)?;
        rows.iter()
            .map(|row| {
                let from_text: String = row.try_get("from_state").map_err(store_error)?;
                let to_text: String = row.try_get("to_state").map_err(store_error)?;
                let parse = |text: &str| -> Result<TaskState, WorkflowError> {
                    serde_json::from_str(&format!("\"{text}\"")).map_err(store_error)
                };
                Ok(TransitionRecord {
                    task_id: row.try_get("task_id").map_err(store_error)?,
                    from: parse(&from_text)?,
                    to: parse(&to_text)?,
                    reason: row.try_get("reason").map_err(store_error)?,
                    evidence: row.try_get("evidence").ok(),
                    at_ms: to_ms(row.try_get::<i64, _>("at_ms").map_err(store_error)?),
                })
            })
            .collect()
    }

    async fn record_message(&self, message: &AgentMessage) -> Result<u64, WorkflowError> {
        let json = serde_json::to_string(message).map_err(store_error)?;
        let _guard = global_write_lock().await;
        sqlx::query("INSERT INTO team_messages (workflow_id, message_json) VALUES (?, ?)")
            .bind(&message.workflow_id.0)
            .bind(&json)
            .execute(&self.pool)
            .await
            .map_err(store_error)?;
        let seq: i64 = sqlx::query_scalar(
            "SELECT seq FROM team_messages WHERE message_json = ? ORDER BY seq DESC LIMIT 1",
        )
        .bind(&json)
        .fetch_one(&self.pool)
        .await
        .map_err(store_error)?;
        Ok(to_ms(seq))
    }

    async fn list_messages(
        &self,
        id: &WorkflowId,
        task_id: Option<&str>,
    ) -> Result<Vec<AgentMessage>, WorkflowError> {
        let rows = sqlx::query(
            "SELECT seq, message_json FROM team_messages \
             WHERE workflow_id = ? ORDER BY seq",
        )
        .bind(&id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(store_error)?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in rows.iter() {
            let message = Self::message_from_row(row)?;
            if let Some(task) = task_id {
                if message.task_id.as_deref() != Some(task) {
                    continue;
                }
            }
            messages.push(message);
        }
        Ok(messages)
    }

    async fn record_gate_result(
        &self,
        id: &WorkflowId,
        result: &GateResult,
    ) -> Result<u64, WorkflowError> {
        let evidence_json = serde_json::to_string(&result.evidence).map_err(store_error)?;
        let _guard = global_write_lock().await;
        sqlx::query(
            "INSERT INTO team_gate_results \
             (workflow_id, gate, verdict, round, evidence_json, at_ms) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(&id.0)
        .bind(&result.gate)
        .bind(enum_text(&result.verdict))
        .bind(i64::from(result.round))
        .bind(&evidence_json)
        .bind(from_ms(result.at_ms))
        .execute(&self.pool)
        .await
        .map_err(store_error)?;
        let seq: i64 = sqlx::query_scalar("SELECT last_insert_rowid()")
            .fetch_one(&self.pool)
            .await
            .map_err(store_error)?;
        Ok(to_ms(seq))
    }

    async fn list_gate_results(&self, id: &WorkflowId) -> Result<Vec<GateResult>, WorkflowError> {
        let rows = sqlx::query(
            "SELECT seq, gate, verdict, round, evidence_json, at_ms \
             FROM team_gate_results WHERE workflow_id = ? ORDER BY seq",
        )
        .bind(&id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(store_error)?;
        rows.iter().map(Self::gate_from_row).collect()
    }

    async fn upsert_approval(&self, request: &ApprovalRequest) -> Result<(), WorkflowError> {
        let json = serde_json::to_string(request).map_err(store_error)?;
        let _guard = global_write_lock().await;
        sqlx::query(
            "INSERT INTO team_approvals (workflow_id, fingerprint, request_json) \
             VALUES (?, ?, ?) \
             ON CONFLICT(workflow_id, fingerprint) DO NOTHING",
        )
        .bind(&request.workflow_id.0)
        .bind(&request.id)
        .bind(&json)
        .execute(&self.pool)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn decide_approval(
        &self,
        id: &WorkflowId,
        fingerprint: &str,
        decision: &ApprovalDecision,
    ) -> Result<(), WorkflowError> {
        let existing = self.get_approval(id, fingerprint).await?;
        let Some(mut request) = existing else {
            return Err(WorkflowError::Store(format!(
                "unknown approval {fingerprint}"
            )));
        };
        request.decision = Some(decision.clone());
        let json = serde_json::to_string(&request).map_err(store_error)?;
        let _guard = global_write_lock().await;
        sqlx::query(
            "UPDATE team_approvals SET request_json = ? \
             WHERE workflow_id = ? AND fingerprint = ?",
        )
        .bind(&json)
        .bind(&id.0)
        .bind(fingerprint)
        .execute(&self.pool)
        .await
        .map_err(store_error)?;
        Ok(())
    }

    async fn get_approval(
        &self,
        id: &WorkflowId,
        fingerprint: &str,
    ) -> Result<Option<ApprovalRequest>, WorkflowError> {
        let row: Option<(String,)> = sqlx::query_as(
            "SELECT request_json FROM team_approvals \
             WHERE workflow_id = ? AND fingerprint = ?",
        )
        .bind(&id.0)
        .bind(fingerprint)
        .fetch_optional(&self.pool)
        .await
        .map_err(store_error)?;
        row.map(|(json,)| serde_json::from_str::<ApprovalRequest>(&json).map_err(store_error))
            .transpose()
    }

    async fn pending_approvals(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<ApprovalRequest>, WorkflowError> {
        let rows: Vec<(String,)> =
            sqlx::query_as("SELECT request_json FROM team_approvals WHERE workflow_id = ?")
                .bind(&id.0)
                .fetch_all(&self.pool)
                .await
                .map_err(store_error)?;
        rows.iter()
            .map(|(json,)| serde_json::from_str::<ApprovalRequest>(json).map_err(store_error))
            .filter(|r| match r {
                Ok(request) => request.decision.is_none(),
                Err(_) => false,
            })
            .collect()
    }

    async fn pending_approvals_all(&self) -> Result<Vec<ApprovalRequest>, WorkflowError> {
        let rows: Vec<(String,)> = sqlx::query_as("SELECT request_json FROM team_approvals")
            .fetch_all(&self.pool)
            .await
            .map_err(store_error)?;
        let mut pending: Vec<ApprovalRequest> = rows
            .iter()
            .map(|(json,)| serde_json::from_str::<ApprovalRequest>(json).map_err(store_error))
            .filter_map(|parsed| match parsed {
                Ok(request) if request.decision.is_none() => Some(request),
                _ => None,
            })
            .collect();
        pending.sort_by_key(|r| r.requested_at_ms);
        Ok(pending)
    }

    async fn record_event(
        &self,
        id: &WorkflowId,
        event: &WorkflowEvent,
    ) -> Result<u64, WorkflowError> {
        let json = serde_json::to_string(event).map_err(store_error)?;
        let _guard = global_write_lock().await;
        sqlx::query("INSERT INTO team_events (workflow_id, event_json) VALUES (?, ?)")
            .bind(&id.0)
            .bind(&json)
            .execute(&self.pool)
            .await
            .map_err(store_error)?;
        let seq: i64 = sqlx::query_scalar("SELECT last_insert_rowid()")
            .fetch_one(&self.pool)
            .await
            .map_err(store_error)?;
        Ok(to_ms(seq))
    }

    async fn list_events(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<(u64, WorkflowEvent)>, WorkflowError> {
        let rows = sqlx::query(
            "SELECT seq, event_json FROM team_events WHERE workflow_id = ? ORDER BY seq",
        )
        .bind(&id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(store_error)?;
        rows.iter().map(Self::event_from_row).collect()
    }
}
