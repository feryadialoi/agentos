//! Durable execution state (SQLite): execution records, replayable events,
//! permission requests, decisions and audit records live in the same
//! database file as the session store.
//!
//! Durable vs ephemeral (brief §14): sessions/messages/execution records/
//! replayable events/permission decisions/audit rows are durable; Tokio
//! tasks, cancel tokens, live subscriber channels and connection state are
//! ephemeral and owned by the supervisor and hub modules.

use std::path::Path;

use agentos_core::run_journal::RunProgress;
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
CREATE TABLE IF NOT EXISTS permission_grants (
    session_id TEXT NOT NULL,
    grant_key TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    PRIMARY KEY (session_id, grant_key)
);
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
CREATE TABLE IF NOT EXISTS gateway_ingress (
    provider TEXT NOT NULL,
    installation_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    state TEXT NOT NULL,
    received_ms INTEGER NOT NULL,
    PRIMARY KEY (provider, installation_id, message_id)
);
CREATE TABLE IF NOT EXISTS gateway_inbox (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_key TEXT NOT NULL,
    message_id TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    input_text TEXT NOT NULL,
    state TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    claimed_ms INTEGER,
    UNIQUE (conversation_key, message_id)
);
CREATE INDEX IF NOT EXISTS ix_gateway_inbox_ready
    ON gateway_inbox(conversation_key, state, seq);
CREATE TABLE IF NOT EXISTS gateway_turns (
    conversation_key TEXT PRIMARY KEY,
    generation INTEGER NOT NULL,
    execution_id TEXT,
    source_message_id TEXT NOT NULL,
    status TEXT NOT NULL,
    updated_ms INTEGER NOT NULL,
    channel_id TEXT
);
-- Turns a restart cut off, kept until the person has been told. They live
-- outside gateway_turns because that table holds one row per conversation:
-- a new message would start the next turn there and erase the record.
CREATE TABLE IF NOT EXISTS gateway_interrupted_turns (
    conversation_key TEXT NOT NULL,
    generation INTEGER NOT NULL,
    source_message_id TEXT NOT NULL,
    channel_id TEXT,
    interrupted_ms INTEGER NOT NULL,
    PRIMARY KEY (conversation_key, generation)
);
CREATE TABLE IF NOT EXISTS gateway_deliveries (
    idempotency_key TEXT PRIMARY KEY,
    conversation_key TEXT NOT NULL,
    generation INTEGER NOT NULL,
    kind TEXT NOT NULL,
    provider_message_id TEXT,
    state TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    updated_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS gateway_outbox (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    severity TEXT NOT NULL,
    channel_id TEXT NOT NULL,
    thread_id TEXT,
    payload_json TEXT NOT NULL,
    state TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_attempt_ms INTEGER NOT NULL,
    last_error TEXT,
    delivered_ms INTEGER,
    provider_message_id TEXT,
    digest_id INTEGER
);
CREATE INDEX IF NOT EXISTS ix_gateway_outbox_due
    ON gateway_outbox(state, next_attempt_ms, id);
CREATE TABLE IF NOT EXISTS gateway_usage (
    day TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    subject TEXT NOT NULL,
    input_tokens INTEGER NOT NULL DEFAULT 0,
    output_tokens INTEGER NOT NULL DEFAULT 0,
    turns INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (day, bot_id, subject)
);
CREATE TABLE IF NOT EXISTS gateway_usage_marks (
    day TEXT NOT NULL,
    mark TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    PRIMARY KEY (day, mark)
);
-- What an unfinished run needs to go on after a restart (ADR 0055). Rows
-- are deleted when their execution ends.
CREATE TABLE IF NOT EXISTS run_records (
    execution_id TEXT PRIMARY KEY,
    spec_json TEXT NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS run_steps (
    execution_id TEXT NOT NULL,
    call_id TEXT NOT NULL,
    tool TEXT NOT NULL,
    started_ms INTEGER NOT NULL,
    finished_ms INTEGER,
    is_error INTEGER,
    content TEXT,
    PRIMARY KEY (execution_id, call_id)
);
-- The buttons of permission cards, while their run lasts. `posted`: the card
-- was handed to the outbox.
CREATE TABLE IF NOT EXISTS gateway_card_tokens (
    token TEXT PRIMARY KEY,
    execution_id TEXT NOT NULL,
    permission_id TEXT NOT NULL,
    payload TEXT NOT NULL,
    expires_ms INTEGER NOT NULL,
    posted INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS ix_card_tokens_execution ON gateway_card_tokens(execution_id);
-- `began`: where the run begins in the stored conversation. `crashes`: how
-- often in a row it was cut off, when `crash_mark` steps were saved.
-- `seen_ms`: when a server last stopped in good order, or started, with it.
CREATE TABLE IF NOT EXISTS run_progress (
    execution_id TEXT PRIMARY KEY,
    began INTEGER,
    progress_json TEXT,
    crashes INTEGER NOT NULL DEFAULT 0,
    crash_mark INTEGER NOT NULL DEFAULT 0,
    seen_ms INTEGER NOT NULL DEFAULT 0
);
"#;

/// One usage ledger row: what one subject used with one bot on one UTC day.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageRow {
    pub bot_id: String,
    pub subject: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub turns: u64,
}

/// Adds one finished execution to the usage ledger. The single statement
/// adds to the stored counters, so concurrent writers never lose an update.
async fn add_usage(
    conn: &mut sqlx::SqliteConnection,
    day: &str,
    account: &crate::budgets::UsageAccount,
    input_tokens: u64,
    output_tokens: u64,
) -> Result<(), String> {
    sqlx::query(
        "INSERT INTO gateway_usage (day, bot_id, subject, input_tokens, output_tokens, turns) \
         VALUES (?, ?, ?, ?, ?, 1) \
         ON CONFLICT (day, bot_id, subject) DO UPDATE SET \
            input_tokens = input_tokens + excluded.input_tokens, \
            output_tokens = output_tokens + excluded.output_tokens, \
            turns = turns + 1",
    )
    .bind(day)
    .bind(&account.bot_id)
    .bind(&account.subject)
    .bind(input_tokens as i64)
    .bind(output_tokens as i64)
    .execute(conn)
    .await
    .map_err(|e| format!("recording usage: {e}"))?;
    Ok(())
}

/// One `audit_log` row as the audit read API returns it.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditRow {
    /// The row's `seq`; also the paging cursor.
    pub id: i64,
    pub ts_ms: u64,
    pub category: String,
    pub actor: String,
    pub action: String,
    /// Parsed `detail_json`; `None` when absent or unreadable.
    pub detail: Option<serde_json::Value>,
}

/// One durable outbound gateway message (ADR 0038). `state` is
/// `pending | sending | delivered | dead`, plus `held` (kept back by
/// quiet hours) and `digested` (a held row folded into the digest row
/// named by `digest_id`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OutboxRow {
    pub id: i64,
    pub created_ms: u64,
    /// Source of the message (`attention`, `permission`, `mcp_auth`,
    /// `chat_chunk`, `digest`).
    pub kind: String,
    pub severity: String,
    pub channel_id: String,
    pub thread_id: Option<String>,
    /// The serialized provider-neutral `OutboundMessage`.
    #[serde(skip)]
    pub payload_json: String,
    pub state: String,
    pub attempts: u32,
    pub next_attempt_ms: u64,
    pub last_error: Option<String>,
    pub delivered_ms: Option<u64>,
    pub provider_message_id: Option<String>,
    /// For a `digested` row: the id of the digest row that carries it.
    pub digest_id: Option<i64>,
}

/// What a new outbox row carries besides its state.
#[derive(Debug, Clone)]
pub struct NewOutboxRow<'a> {
    pub kind: &'a str,
    pub severity: &'a str,
    pub channel_id: &'a str,
    pub thread_id: Option<&'a str>,
    pub payload_json: &'a str,
}

/// Result of an operator action on one outbox row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxChange {
    Done,
    NotFound,
    /// The row exists but is not `dead`.
    NotDead,
}

/// Outbox column list, a macro so queries stay `&'static str` (sqlx
/// refuses dynamic SQL strings).
macro_rules! outbox_columns {
    () => {
        "id, created_ms, kind, severity, channel_id, thread_id, payload_json, state, \
         attempts, next_attempt_ms, last_error, delivered_ms, provider_message_id, digest_id"
    };
}

type OutboxTuple = (
    i64,
    i64,
    String,
    String,
    String,
    Option<String>,
    String,
    String,
    i64,
    i64,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<i64>,
);

fn outbox_row(raw: OutboxTuple) -> OutboxRow {
    OutboxRow {
        id: raw.0,
        created_ms: raw.1 as u64,
        kind: raw.2,
        severity: raw.3,
        channel_id: raw.4,
        thread_id: raw.5,
        payload_json: raw.6,
        state: raw.7,
        attempts: raw.8.max(0) as u32,
        next_attempt_ms: raw.9 as u64,
        last_error: raw.10,
        delivered_ms: raw.11.map(|value| value as u64),
        provider_message_id: raw.12,
        digest_id: raw.13,
    }
}

/// A persisted Discord message claimed from a conversation inbox.
#[derive(Debug, Clone)]
pub struct GatewayInboxRow {
    pub conversation_key: String,
    pub message_id: String,
    pub payload_json: String,
    pub input_text: String,
}

/// The outcome of one outbox worker claim.
#[derive(Debug, Clone)]
pub enum OutboxClaim {
    /// The row is `sending` and this attempt is counted.
    Send(Box<OutboxRow>),
    /// The row (by id) was already at the attempt cap and is `dead` now.
    GivenUp(i64),
}

/// A Discord turn that was in flight when the process stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedTurn {
    pub conversation_key: String,
    pub generation: u64,
    pub source_message_id: String,
    /// Where the turn was answering. `None` for a turn begun by a release
    /// that did not record it.
    pub channel_id: Option<String>,
    /// The status message that is still in the channel.
    pub progress_message: Option<String>,
    /// Calls that may have run without anybody knowing how they ended.
    pub uncertain: Vec<crate::run_record::UncertainCall>,
}

/// A Discord turn that outlives a restart: its run goes on, or had
/// completed without its answer being sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTurn {
    pub generation: u64,
    pub execution_id: String,
    pub session_id: String,
    pub input_text: String,
    pub delivery: crate::run_record::ChatDelivery,
    pub progress_message: Option<String>,
}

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

/// A run without an end, as a restart finds it.
#[derive(Debug, Clone)]
pub struct UnfinishedRun {
    pub row: ExecutionRow,
    pub principal: String,
    /// How it was started ([`crate::run_record::SavedRun`]), when saved.
    pub record: Option<String>,
    pub began: Option<u64>,
    pub progress: RunProgress,
    /// Tool calls with a saved result.
    pub results: u64,
    /// How often in a row it was cut off by a crash before this restart,
    /// and how many steps it had then.
    pub crashes: u32,
    pub crash_mark: u64,
    pub last_seq: u64,
    /// The last sign of life.
    pub last_ms: u64,
}

impl UnfinishedRun {
    /// Saved steps: answers of the model and results of tools.
    pub fn steps(&self) -> u64 {
        u64::from(self.progress.turns) + self.results
    }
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
    /// Whose usage ledger row the tokens are added to, in the same
    /// transaction as the terminal row. `None` for executions that are
    /// not gateway chat turns.
    pub usage_account: Option<crate::budgets::UsageAccount>,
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
    /// | undeliverable (its card never reached anyone)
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
        Self::with_pool(pool).await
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
        migrate_inbox(&pool).await?;
        migrate_columns(&pool).await?;
        migrate_outbox(&pool).await?;
        recover_outbox(&pool).await?;
        Ok(Self { pool })
    }

    /// What a restart does to gateway work the dead process still held. To
    /// be called once at the start, before any bot is connected.
    ///
    /// - The turn of a run in `going_on` stays `running`, with the messages
    ///   that belong to it. So does one whose run had completed and whose
    ///   answer may not have reached the channel. Both are returned.
    /// - Another turn that was `starting` or `running` becomes
    ///   `interrupted`. It is never run again: its tools may already have
    ///   had side effects. The gateway tells the person at boot
    ///   (`interrupted_gateway_turns`), with the calls in `uncertain`, which
    ///   holds execution ids with [`crate::run_record::UncertainCall`]s.
    /// - A claimed inbox message whose turn had started is `interrupted` too.
    /// - A claimed inbox message whose turn never started goes back to
    ///   `queued`: nothing ran, so running it is safe.
    /// - A `steered` message was handed to a turn that never finished, so it
    ///   was never answered: it goes back to `queued` as a normal follow-up.
    /// - `processing` ingress rows are dropped so a redelivery is accepted.
    pub async fn recover_gateway(
        &self,
        going_on: &[(String, crate::run_record::ChatDelivery)],
        uncertain: &[(String, Vec<crate::run_record::UncertainCall>)],
    ) -> Result<Vec<OpenTurn>, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        let mut missing = Vec::new();
        // `resuming` marks the turns to leave alone until the end of this
        // transaction, so nobody else ever sees it.
        for (execution, delivery) in going_on {
            let json = serde_json::to_string(delivery).map_err(|e| e.to_string())?;
            let found = sqlx::query(
                "UPDATE gateway_turns \
                 SET status = 'resuming', execution_id = ?, delivery_json = ? \
                 WHERE conversation_key = ? AND source_message_id = ? \
                   AND status IN ('starting', 'running')",
            )
            .bind(execution)
            .bind(&json)
            .bind(&delivery.conversation_key)
            .bind(&delivery.message_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
            if found.rows_affected() == 0 {
                missing.push((execution, delivery, json));
            }
        }
        for statement in [
            "DELETE FROM gateway_ingress WHERE state = 'processing'",
            "UPDATE gateway_turns SET status = 'resuming' \
             WHERE status IN ('starting', 'running') AND delivery_json IS NOT NULL \
               AND execution_id IN (SELECT id FROM executions WHERE status = 'completed')",
            "INSERT OR IGNORE INTO gateway_interrupted_turns \
               (conversation_key, generation, source_message_id, channel_id, interrupted_ms, \
                progress_message_id) \
             SELECT conversation_key, generation, source_message_id, channel_id, updated_ms, \
                progress_message_id \
             FROM gateway_turns WHERE status IN ('starting', 'running')",
            "UPDATE gateway_turns SET status = 'interrupted' \
             WHERE status IN ('starting', 'running')",
        ] {
            sqlx::query(statement)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        // The process died between accepting the run and beginning its turn.
        for (execution, delivery, json) in missing {
            sqlx::query(
                "INSERT INTO gateway_turns \
                 (conversation_key, generation, source_message_id, status, updated_ms, \
                  channel_id, execution_id, delivery_json) \
                 VALUES (?, 1, ?, 'resuming', ?, ?, ?, ?) \
                 ON CONFLICT(conversation_key) DO UPDATE SET \
                 generation = gateway_turns.generation + 1, \
                 source_message_id = excluded.source_message_id, status = 'resuming', \
                 updated_ms = excluded.updated_ms, channel_id = excluded.channel_id, \
                 execution_id = excluded.execution_id, delivery_json = excluded.delivery_json, \
                 progress_message_id = NULL",
            )
            .bind(&delivery.conversation_key)
            .bind(&delivery.message_id)
            .bind(now_ms() as i64)
            .bind(&delivery.surface)
            .bind(execution)
            .bind(json)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        for (execution, calls) in uncertain {
            sqlx::query(
                "UPDATE gateway_interrupted_turns SET uncertain_json = ? \
                 WHERE (conversation_key, generation) IN \
                   (SELECT conversation_key, generation FROM gateway_turns \
                    WHERE execution_id = ?)",
            )
            .bind(serde_json::to_string(calls).map_err(|e| e.to_string())?)
            .bind(execution)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        for statement in [
            "UPDATE gateway_inbox SET state = 'interrupted' WHERE state = 'claimed' AND EXISTS ( \
               SELECT 1 FROM gateway_turns t \
               WHERE t.conversation_key = gateway_inbox.conversation_key \
                 AND t.source_message_id = gateway_inbox.message_id \
                 AND t.status <> 'resuming')",
            "UPDATE gateway_inbox SET state = 'queued' WHERE state = 'claimed' AND NOT EXISTS ( \
               SELECT 1 FROM gateway_turns t \
               WHERE t.conversation_key = gateway_inbox.conversation_key \
                 AND t.source_message_id = gateway_inbox.message_id \
                 AND t.status = 'resuming')",
            "UPDATE gateway_inbox SET state = 'queued' WHERE state = 'steered' \
               AND conversation_key NOT IN \
                 (SELECT conversation_key FROM gateway_turns WHERE status = 'resuming')",
            // Nobody knows whether this answer arrived. It is sent again
            // with the same nonces, so Discord shows it once.
            "DELETE FROM gateway_deliveries WHERE state = 'reserved' AND kind = 'answer' \
               AND (conversation_key, generation) IN \
                 (SELECT conversation_key, generation FROM gateway_turns \
                  WHERE status = 'resuming')",
        ] {
            sqlx::query(statement)
                .execute(&mut *tx)
                .await
                .map_err(|e| e.to_string())?;
        }
        type Raw = (String, i64, String, String, String, String, Option<String>);
        let rows: Vec<Raw> = sqlx::query_as(
            "SELECT t.conversation_key, t.generation, e.id, e.session_id, e.input_text, \
                    t.delivery_json, t.progress_message_id \
             FROM gateway_turns t JOIN executions e ON e.id = t.execution_id \
             WHERE t.status = 'resuming' ORDER BY e.created_ms, e.id",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        sqlx::query("UPDATE gateway_turns SET status = 'running' WHERE status = 'resuming'")
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        let turns = rows
            .into_iter()
            .map(|row| {
                Ok(OpenTurn {
                    generation: row.1 as u64,
                    execution_id: row.2,
                    session_id: row.3,
                    input_text: row.4,
                    delivery: serde_json::from_str(&row.5)
                        .map_err(|e| format!("reading where {} answers: {e}", row.0))?,
                    progress_message: row.6,
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(turns)
    }

    /// Remembers which status message of a turn is in the channel.
    pub async fn save_turn_progress(
        &self,
        conversation_key: &str,
        generation: u64,
        message_id: Option<&str>,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE gateway_turns SET progress_message_id = ? \
             WHERE conversation_key = ? AND generation = ?",
        )
        .bind(message_id)
        .bind(conversation_key)
        .bind(generation as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The messages handed to a conversation's running turn, oldest first.
    pub async fn steered_gateway_messages(
        &self,
        conversation_key: &str,
    ) -> Result<Vec<GatewayInboxRow>, String> {
        let rows: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT message_id, payload_json, input_text FROM gateway_inbox \
             WHERE conversation_key = ? AND state = 'steered' ORDER BY seq",
        )
        .bind(conversation_key)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(message_id, payload_json, input_text)| GatewayInboxRow {
                conversation_key: conversation_key.to_owned(),
                message_id,
                payload_json,
                input_text,
            })
            .collect())
    }

    /// Queues one outbound gateway message as `pending`, due now.
    /// Returns the row id.
    pub async fn enqueue_outbox(&self, row: &NewOutboxRow<'_>) -> Result<i64, String> {
        self.insert_outbox(row, "pending", 0, None).await
    }

    /// Records a message that already failed outside the queue (a chat
    /// chunk past its inline retries) as `dead`, so operators see it and
    /// can retry it from the delivery dashboard.
    pub async fn record_dead_outbox(
        &self,
        row: &NewOutboxRow<'_>,
        attempts: u32,
        error: &str,
    ) -> Result<i64, String> {
        self.insert_outbox(row, "dead", attempts, Some(error)).await
    }

    /// Keeps a message back during quiet hours as `held`; the worker
    /// folds held rows into a digest once the window closes.
    pub async fn hold_outbox(&self, row: &NewOutboxRow<'_>) -> Result<i64, String> {
        self.insert_outbox(row, "held", 0, None).await
    }

    /// Every `held` row, oldest first.
    pub async fn held_outbox(&self) -> Result<Vec<OutboxRow>, String> {
        let rows = sqlx::query_as::<_, OutboxTuple>(concat!(
            "SELECT ",
            outbox_columns!(),
            " FROM gateway_outbox WHERE state = 'held' ORDER BY id"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(rows.into_iter().map(outbox_row).collect())
    }

    /// In one transaction: queues each digest as a `pending` row and
    /// marks the held rows it carries `digested`, linked to it. A row
    /// that is no longer `held` is left alone. Returns the digest ids.
    pub async fn digest_outbox(
        &self,
        digests: &[(NewOutboxRow<'_>, Vec<i64>)],
    ) -> Result<Vec<i64>, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let now = now_ms() as i64;
        let mut tx = self.pool.begin().await.map_err(|error| error.to_string())?;
        let mut ids = Vec::with_capacity(digests.len());
        for (row, held) in digests {
            let digest_id = sqlx::query(
                "INSERT INTO gateway_outbox \
                 (created_ms, kind, severity, channel_id, thread_id, payload_json, state, \
                  attempts, next_attempt_ms) \
                 VALUES (?, ?, ?, ?, ?, ?, 'pending', 0, ?)",
            )
            .bind(now)
            .bind(row.kind)
            .bind(row.severity)
            .bind(row.channel_id)
            .bind(row.thread_id)
            .bind(row.payload_json)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(|error| error.to_string())?
            .last_insert_rowid();
            for id in held {
                sqlx::query(
                    "UPDATE gateway_outbox SET state = 'digested', digest_id = ?, \
                     delivered_ms = ? WHERE id = ? AND state = 'held'",
                )
                .bind(digest_id)
                .bind(now)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(|error| error.to_string())?;
            }
            ids.push(digest_id);
        }
        tx.commit().await.map_err(|error| error.to_string())?;
        Ok(ids)
    }

    async fn insert_outbox(
        &self,
        row: &NewOutboxRow<'_>,
        state: &str,
        attempts: u32,
        error: Option<&str>,
    ) -> Result<i64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let now = now_ms() as i64;
        let result = sqlx::query(
            "INSERT INTO gateway_outbox \
             (created_ms, kind, severity, channel_id, thread_id, payload_json, state, \
              attempts, next_attempt_ms, last_error) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(now)
        .bind(row.kind)
        .bind(row.severity)
        .bind(row.channel_id)
        .bind(row.thread_id)
        .bind(row.payload_json)
        .bind(state)
        .bind(attempts as i64)
        .bind(now)
        .bind(error)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(result.last_insert_rowid())
    }

    /// Claims the oldest due `pending` row (`next_attempt_ms <= now_ms`)
    /// as `sending` and counts the attempt. `None` = nothing is due.
    pub async fn claim_due_outbox(&self, now_ms: u64) -> Result<Option<OutboxRow>, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let claimed = sqlx::query_as::<_, OutboxTuple>(concat!(
            "UPDATE gateway_outbox SET state = 'sending', attempts = attempts + 1 \
             WHERE id = (SELECT id FROM gateway_outbox \
                         WHERE state = 'pending' AND next_attempt_ms <= ? \
                         ORDER BY next_attempt_ms, id LIMIT 1) \
             RETURNING ",
            outbox_columns!()
        ))
        .bind(now_ms as i64)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(claimed.map(outbox_row))
    }

    /// What the worker claims: like [`Self::claim_due_outbox`], except that
    /// a due row already at `max_attempts` is made `dead` instead of being
    /// claimed. A row is only due at the cap when the process stopped
    /// during each of its sends (a failed send at the cap makes it dead),
    /// so a row that takes the process down with it is not picked up again
    /// after every restart, and stored attempts never pass the cap.
    pub async fn claim_outbox_within(
        &self,
        now_ms: u64,
        max_attempts: u32,
    ) -> Result<Option<OutboxClaim>, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let due: Option<(i64, i64)> = sqlx::query_as(
            "SELECT id, attempts FROM gateway_outbox \
             WHERE state = 'pending' AND next_attempt_ms <= ? \
             ORDER BY next_attempt_ms, id LIMIT 1",
        )
        .bind(now_ms as i64)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        let Some((id, attempts)) = due else {
            return Ok(None);
        };
        if attempts >= i64::from(max_attempts) {
            sqlx::query(
                "UPDATE gateway_outbox SET state = 'dead', next_attempt_ms = ?, \
                 last_error = 'the process stopped during every send attempt' \
                 WHERE id = ? AND state = 'pending'",
            )
            .bind(now_ms as i64)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
            return Ok(Some(OutboxClaim::GivenUp(id)));
        }
        let claimed = sqlx::query_as::<_, OutboxTuple>(concat!(
            "UPDATE gateway_outbox SET state = 'sending', attempts = attempts + 1 \
             WHERE id = ? AND state = 'pending' RETURNING ",
            outbox_columns!()
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(claimed.map(|row| OutboxClaim::Send(Box::new(outbox_row(row)))))
    }

    /// The earliest `next_attempt_ms` among `pending` rows.
    pub async fn next_outbox_due_ms(&self) -> Result<Option<u64>, String> {
        let next: Option<i64> = sqlx::query_scalar(
            "SELECT MIN(next_attempt_ms) FROM gateway_outbox WHERE state = 'pending'",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(next.map(|value| value as u64))
    }

    /// `sending` -> `delivered`, keeping the provider's message id.
    pub async fn mark_outbox_delivered(
        &self,
        id: i64,
        provider_message_id: Option<&str>,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE gateway_outbox SET state = 'delivered', delivered_ms = ?, \
             provider_message_id = ?, last_error = NULL \
             WHERE id = ? AND state = 'sending'",
        )
        .bind(now_ms() as i64)
        .bind(provider_message_id)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// `sending` -> `pending` due at `next_attempt_ms`, or -> `dead`
    /// when `next_attempt_ms` is `None`. The error is kept either way.
    pub async fn fail_outbox(
        &self,
        id: i64,
        error: &str,
        next_attempt_ms: Option<u64>,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let (state, next) = match next_attempt_ms {
            Some(next) => ("pending", next as i64),
            None => ("dead", now_ms() as i64),
        };
        sqlx::query(
            "UPDATE gateway_outbox SET state = ?, next_attempt_ms = ?, last_error = ? \
             WHERE id = ? AND state = 'sending'",
        )
        .bind(state)
        .bind(next)
        .bind(error)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Newest-first page of outbox rows, optionally one state only and
    /// only ids below `before` (the previous page's last id).
    pub async fn list_outbox(
        &self,
        state: Option<&str>,
        limit: u32,
        before: Option<i64>,
    ) -> Result<Vec<OutboxRow>, String> {
        let rows = sqlx::query_as::<_, OutboxTuple>(concat!(
            "SELECT ",
            outbox_columns!(),
            " FROM gateway_outbox \
             WHERE (? IS NULL OR state = ?) AND (? IS NULL OR id < ?) \
             ORDER BY id DESC LIMIT ?"
        ))
        .bind(state)
        .bind(state)
        .bind(before)
        .bind(before)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(rows.into_iter().map(outbox_row).collect())
    }

    /// Row counts per state (states with no rows are absent).
    pub async fn outbox_counts(&self) -> Result<Vec<(String, u64)>, String> {
        let rows: Vec<(String, i64)> = sqlx::query_as(
            "SELECT state, COUNT(*) FROM gateway_outbox GROUP BY state ORDER BY state",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(state, count)| (state, count.max(0) as u64))
            .collect())
    }

    pub async fn get_outbox(&self, id: i64) -> Result<Option<OutboxRow>, String> {
        let row = sqlx::query_as::<_, OutboxTuple>(concat!(
            "SELECT ",
            outbox_columns!(),
            " FROM gateway_outbox WHERE id = ?"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(row.map(outbox_row))
    }

    /// Operator retry: `dead` -> `pending`, due now, attempts reset.
    pub async fn retry_outbox(&self, id: i64) -> Result<OutboxChange, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "UPDATE gateway_outbox SET state = 'pending', attempts = 0, next_attempt_ms = ? \
             WHERE id = ? AND state = 'dead'",
        )
        .bind(now_ms() as i64)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        self.outbox_change(id, result.rows_affected()).await
    }

    /// Operator delete: only `dead` rows can be removed.
    pub async fn delete_outbox(&self, id: i64) -> Result<OutboxChange, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query("DELETE FROM gateway_outbox WHERE id = ? AND state = 'dead'")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        self.outbox_change(id, result.rows_affected()).await
    }

    async fn outbox_change(&self, id: i64, affected: u64) -> Result<OutboxChange, String> {
        if affected == 1 {
            return Ok(OutboxChange::Done);
        }
        let exists: Option<i64> = sqlx::query_scalar("SELECT id FROM gateway_outbox WHERE id = ?")
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|error| error.to_string())?;
        Ok(match exists {
            Some(_) => OutboxChange::NotDead,
            None => OutboxChange::NotFound,
        })
    }

    /// Retention sweep for delivered and digested outbox rows (dead and
    /// held rows stay). Returns rows pruned.
    pub async fn prune_outbox_delivered(&self, older_than_ms: u64) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "DELETE FROM gateway_outbox \
             WHERE state IN ('delivered', 'digested') AND delivered_ms < ?",
        )
        .bind(older_than_ms as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(result.rows_affected())
    }

    /// Claims one provider event before any externally visible side effect.
    /// Discord may redeliver after reconnects; only the first delivery wins.
    pub async fn claim_gateway_ingress(
        &self,
        provider: &str,
        installation_id: &str,
        message_id: &str,
    ) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO gateway_ingress \
             (provider, installation_id, message_id, state, received_ms) \
             VALUES (?, ?, ?, 'processing', ?)",
        )
        .bind(provider)
        .bind(installation_id)
        .bind(message_id)
        .bind(now_ms() as i64)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn complete_gateway_ingress(
        &self,
        provider: &str,
        installation_id: &str,
        message_id: &str,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE gateway_ingress SET state = 'processed' \
             WHERE provider = ? AND installation_id = ? AND message_id = ?",
        )
        .bind(provider)
        .bind(installation_id)
        .bind(message_id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Persists a follow-up while its conversation has an active turn.
    ///
    /// The key is `(conversation_key, message_id)`: two bots that were both
    /// mentioned in one Discord message each queue their own row. Returns
    /// `true` for a new row. A row this conversation had already claimed
    /// (its turn found the session busy again) goes back to `queued` at its
    /// original position and returns `false`.
    pub async fn enqueue_gateway_message(
        &self,
        conversation_key: &str,
        message_id: &str,
        payload_json: &str,
        input_text: &str,
    ) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let requeued = sqlx::query(
            "UPDATE gateway_inbox SET state = 'queued', claimed_ms = NULL \
             WHERE conversation_key = ? AND message_id = ? AND state = 'claimed'",
        )
        .bind(conversation_key)
        .bind(message_id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        if requeued.rows_affected() > 0 {
            return Ok(false);
        }
        let result = sqlx::query(
            "INSERT OR IGNORE INTO gateway_inbox \
             (conversation_key, message_id, payload_json, input_text, state, created_ms) \
             VALUES (?, ?, ?, ?, 'queued', ?)",
        )
        .bind(conversation_key)
        .bind(message_id)
        .bind(payload_json)
        .bind(input_text)
        .bind(now_ms() as i64)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(result.rows_affected() == 1)
    }

    /// Records a message handed to the conversation's running turn as
    /// `steered`, so it is not lost if that turn never answers it (see
    /// [`ExecutionStore::settle_steered_gateway_message`] and the restart
    /// recovery). A row claimed from the inbox becomes `steered` in place.
    /// `false` when the message already has a row in another state.
    pub async fn steer_gateway_message(
        &self,
        conversation_key: &str,
        message_id: &str,
        payload_json: &str,
        input_text: &str,
    ) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let claimed = sqlx::query(
            "UPDATE gateway_inbox SET state = 'steered' \
             WHERE conversation_key = ? AND message_id = ? AND state = 'claimed'",
        )
        .bind(conversation_key)
        .bind(message_id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        if claimed.rows_affected() > 0 {
            return Ok(true);
        }
        let result = sqlx::query(
            "INSERT OR IGNORE INTO gateway_inbox \
             (conversation_key, message_id, payload_json, input_text, state, created_ms) \
             VALUES (?, ?, ?, ?, 'steered', ?)",
        )
        .bind(conversation_key)
        .bind(message_id)
        .bind(payload_json)
        .bind(input_text)
        .bind(now_ms() as i64)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(result.rows_affected() == 1)
    }

    /// Settles a `steered` row when its turn ends: `done` when the turn
    /// completed after the model read it, otherwise back to `queued` to run
    /// as a normal follow-up. `false` when no `steered` row was there
    /// (`/stop` cancelled it, or it was never recorded).
    pub async fn settle_steered_gateway_message(
        &self,
        conversation_key: &str,
        message_id: &str,
        answered: bool,
    ) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "UPDATE gateway_inbox SET state = ?, claimed_ms = NULL \
             WHERE conversation_key = ? AND message_id = ? AND state = 'steered'",
        )
        .bind(if answered { "done" } else { "queued" })
        .bind(conversation_key)
        .bind(message_id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(result.rows_affected() > 0)
    }

    /// Removes a `steered` row whose turn ended before it could take the
    /// message; the caller queues it the ordinary way instead.
    pub async fn drop_steered_gateway_message(
        &self,
        conversation_key: &str,
        message_id: &str,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "DELETE FROM gateway_inbox \
             WHERE conversation_key = ? AND message_id = ? AND state = 'steered'",
        )
        .bind(conversation_key)
        .bind(message_id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Conversations that still hold queued follow-ups, oldest first. One
    /// with a turn in it is left out: the end of that turn runs the next.
    pub async fn queued_gateway_conversations(&self) -> Result<Vec<String>, String> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT conversation_key FROM gateway_inbox WHERE state = 'queued' \
               AND conversation_key NOT IN \
                 (SELECT conversation_key FROM gateway_turns \
                  WHERE status IN ('starting', 'running')) \
             GROUP BY conversation_key ORDER BY MIN(seq)",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(rows.into_iter().map(|(key,)| key).collect())
    }

    /// Whether a new message must wait behind follow-ups already queued in
    /// its conversation. A message claimed from the inbox is the queue's
    /// head being run now, so it never waits behind the rest.
    pub async fn gateway_queue_ahead(
        &self,
        conversation_key: &str,
        message_id: &str,
    ) -> Result<bool, String> {
        let ahead: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM gateway_inbox \
                            WHERE conversation_key = ? AND state = 'queued') \
                AND NOT EXISTS (SELECT 1 FROM gateway_inbox \
                            WHERE conversation_key = ? AND message_id = ? \
                              AND state = 'claimed')",
        )
        .bind(conversation_key)
        .bind(conversation_key)
        .bind(message_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(ahead)
    }

    /// Atomically claims the oldest queued follow-up for one conversation.
    pub async fn claim_next_gateway_message(
        &self,
        conversation_key: &str,
    ) -> Result<Option<GatewayInboxRow>, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut tx = self.pool.begin().await.map_err(|error| error.to_string())?;
        let row: Option<(i64, String, String, String)> = sqlx::query_as(
            "SELECT seq, message_id, payload_json, input_text FROM gateway_inbox \
             WHERE conversation_key = ? AND state = 'queued' ORDER BY seq LIMIT 1",
        )
        .bind(conversation_key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
        let Some((seq, message_id, payload_json, input_text)) = row else {
            tx.commit().await.map_err(|error| error.to_string())?;
            return Ok(None);
        };
        sqlx::query(
            "UPDATE gateway_inbox SET state = 'claimed', claimed_ms = ? \
             WHERE seq = ? AND state = 'queued'",
        )
        .bind(now_ms() as i64)
        .bind(seq)
        .execute(&mut *tx)
        .await
        .map_err(|error| error.to_string())?;
        tx.commit().await.map_err(|error| error.to_string())?;
        Ok(Some(GatewayInboxRow {
            conversation_key: conversation_key.to_owned(),
            message_id,
            payload_json,
            input_text,
        }))
    }

    /// Marks one conversation's row for a message done. Another bot's row
    /// for the same Discord message belongs to its own conversation and
    /// stays as it is.
    pub async fn finish_gateway_message(
        &self,
        conversation_key: &str,
        message_id: &str,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE gateway_inbox SET state = 'done' \
             WHERE conversation_key = ? AND message_id = ?",
        )
        .bind(conversation_key)
        .bind(message_id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Cancels messages that have not started yet, and steered ones: the
    /// turn they were handed to is the one being stopped.
    pub async fn cancel_gateway_queue(&self, conversation_key: &str) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "UPDATE gateway_inbox SET state = 'cancelled' \
             WHERE conversation_key = ? AND state IN ('queued', 'steered')",
        )
        .bind(conversation_key)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(result.rows_affected())
    }

    /// Advances the durable generation for a conversation turn.
    /// `channel_id` is where the turn answers, kept so a restart can tell
    /// the person there that the turn was cut off.
    pub async fn begin_gateway_turn(
        &self,
        conversation_key: &str,
        source_message_id: &str,
        channel_id: &str,
    ) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "INSERT INTO gateway_turns \
             (conversation_key, generation, source_message_id, status, updated_ms, channel_id) \
             VALUES (?, 1, ?, 'starting', ?, ?) \
             ON CONFLICT(conversation_key) DO UPDATE SET \
             generation = gateway_turns.generation + 1, execution_id = NULL, \
             delivery_json = NULL, progress_message_id = NULL, \
             source_message_id = excluded.source_message_id, status = 'starting', \
             updated_ms = excluded.updated_ms, channel_id = excluded.channel_id",
        )
        .bind(conversation_key)
        .bind(source_message_id)
        .bind(now_ms() as i64)
        .bind(channel_id)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        let generation: i64 =
            sqlx::query_scalar("SELECT generation FROM gateway_turns WHERE conversation_key = ?")
                .bind(conversation_key)
                .fetch_one(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
        Ok(generation as u64)
    }

    /// Turns a restart cut off and nobody has been told about yet.
    pub async fn interrupted_gateway_turns(&self) -> Result<Vec<InterruptedTurn>, String> {
        type Raw = (
            String,
            i64,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let rows: Vec<Raw> = sqlx::query_as(
            "SELECT conversation_key, generation, source_message_id, channel_id, \
                    progress_message_id, uncertain_json \
             FROM gateway_interrupted_turns ORDER BY interrupted_ms, conversation_key",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(rows
            .into_iter()
            .map(|row| InterruptedTurn {
                conversation_key: row.0,
                generation: row.1 as u64,
                source_message_id: row.2,
                channel_id: row.3,
                progress_message: row.4,
                uncertain: row
                    .5
                    .and_then(|json| serde_json::from_str(&json).ok())
                    .unwrap_or_default(),
            })
            .collect())
    }

    /// Ties a turn to its run. `delivery` is the
    /// [`crate::run_record::ChatDelivery`] of a turn that goes on after a
    /// restart.
    pub async fn bind_gateway_execution(
        &self,
        conversation_key: &str,
        generation: u64,
        execution_id: &str,
        delivery: Option<&str>,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE gateway_turns \
             SET execution_id = ?, status = 'running', delivery_json = ?, updated_ms = ? \
             WHERE conversation_key = ? AND generation = ?",
        )
        .bind(execution_id)
        .bind(delivery)
        .bind(now_ms() as i64)
        .bind(conversation_key)
        .bind(generation as i64)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub async fn finish_gateway_turn(
        &self,
        conversation_key: &str,
        generation: u64,
        status: &str,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE gateway_turns SET status = ?, updated_ms = ? \
             WHERE conversation_key = ? AND generation = ?",
        )
        .bind(status)
        .bind(now_ms() as i64)
        .bind(conversation_key)
        .bind(generation as i64)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        // Closing an interrupted turn (the person was told) drops its record.
        // A later turn of the same conversation has another generation and
        // leaves it alone.
        sqlx::query(
            "DELETE FROM gateway_interrupted_turns \
             WHERE conversation_key = ? AND generation = ?",
        )
        .bind(conversation_key)
        .bind(generation as i64)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Reserves one outbound semantic delivery. A replay cannot post it twice.
    pub async fn claim_gateway_delivery(
        &self,
        idempotency_key: &str,
        conversation_key: &str,
        generation: u64,
        kind: &str,
    ) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let now = now_ms() as i64;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO gateway_deliveries \
             (idempotency_key, conversation_key, generation, kind, state, created_ms, updated_ms) \
             VALUES (?, ?, ?, ?, 'reserved', ?, ?)",
        )
        .bind(idempotency_key)
        .bind(conversation_key)
        .bind(generation as i64)
        .bind(kind)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn complete_gateway_delivery(&self, idempotency_key: &str) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE gateway_deliveries SET state = 'delivered', updated_ms = ? \
             WHERE idempotency_key = ?",
        )
        .bind(now_ms() as i64)
        .bind(idempotency_key)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    pub async fn fail_gateway_delivery(&self, idempotency_key: &str) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "UPDATE gateway_deliveries SET state = 'failed', updated_ms = ? \
             WHERE idempotency_key = ? AND state = 'reserved'",
        )
        .bind(now_ms() as i64)
        .bind(idempotency_key)
        .execute(&self.pool)
        .await
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Inserts a queued execution; returns `false` when the idempotency key
    /// is already used (the caller then replays or conflicts).
    pub async fn insert_execution(
        &self,
        row: &ExecutionRow,
        principal: &str,
        idempotency_key: Option<&str>,
        request_hash: Option<&str>,
        run_record: Option<&str>,
    ) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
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
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        let inserted = result.rows_affected() > 0;
        if let Some(record) = run_record.filter(|_| inserted) {
            sqlx::query(
                "INSERT INTO run_records (execution_id, spec_json, created_ms) VALUES (?, ?, ?)",
            )
            .bind(&row.id)
            .bind(record)
            .bind(row.created_ms as i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("saving how a run started: {e}"))?;
        }
        tx.commit().await.map_err(|e| e.to_string())?;
        Ok(inserted)
    }

    /// Saves where a run begins in the stored conversation.
    pub async fn run_began(&self, execution_id: &str, position: usize) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "INSERT INTO run_progress (execution_id, began) VALUES (?, ?) \
             ON CONFLICT (execution_id) DO UPDATE SET began = excluded.began",
        )
        .bind(execution_id)
        .bind(position as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Saves what a run has used, as of the model's latest answer.
    pub async fn run_answered(
        &self,
        execution_id: &str,
        progress: &RunProgress,
    ) -> Result<(), String> {
        let json = serde_json::to_string(progress).map_err(|e| e.to_string())?;
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "INSERT INTO run_progress (execution_id, progress_json) VALUES (?, ?) \
             ON CONFLICT (execution_id) DO UPDATE SET progress_json = excluded.progress_json",
        )
        .bind(execution_id)
        .bind(json)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Every run without an end, oldest first, with what was saved of it.
    pub async fn unfinished_runs(&self) -> Result<Vec<UnfinishedRun>, String> {
        sqlx::query_as(
            "SELECT e.*, r.spec_json, p.began, p.progress_json, \
                 COALESCE(p.crashes, 0) AS crashes, COALESCE(p.crash_mark, 0) AS crash_mark, \
                 (SELECT COUNT(*) FROM run_steps s \
                    WHERE s.execution_id = e.id AND s.finished_ms IS NOT NULL) AS results, \
                 (SELECT COALESCE(MAX(v.seq), 0) FROM execution_events v \
                    WHERE v.execution_id = e.id) AS last_seq, \
                 MAX(e.created_ms, COALESCE(p.seen_ms, 0), \
                     (SELECT COALESCE(MAX(v.ts_ms), 0) FROM execution_events v \
                        WHERE v.execution_id = e.id), \
                     (SELECT COALESCE(MAX(MAX(s.started_ms, COALESCE(s.finished_ms, 0))), 0) \
                        FROM run_steps s WHERE s.execution_id = e.id)) AS last_ms \
             FROM executions e \
             LEFT JOIN run_records r ON r.execution_id = e.id \
             LEFT JOIN run_progress p ON p.execution_id = e.id \
             WHERE e.status NOT IN ('completed', 'failed', 'cancelled') \
             ORDER BY e.created_ms, e.id",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| format!("reading unfinished runs: {e}"))
    }

    /// Puts a run back in the queue after a restart, before anything of it
    /// runs: a crash from here on is counted from `crashes`.
    pub async fn requeue_run(&self, run: &UnfinishedRun, crashes: u32) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query("UPDATE executions SET status = 'queued' WHERE id = ?")
            .bind(&run.row.id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(
            "INSERT INTO run_progress (execution_id, crashes, crash_mark, seen_ms) \
             VALUES (?, ?, ?, ?) \
             ON CONFLICT (execution_id) DO UPDATE SET crashes = excluded.crashes, \
                 crash_mark = excluded.crash_mark, seen_ms = excluded.seen_ms",
        )
        .bind(&run.row.id)
        .bind(crashes)
        .bind(run.steps() as i64)
        .bind(now_ms() as i64)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())
    }

    /// Records that a run was stopped in good order and goes on after the
    /// restart. Only a run that is still `running` then was cut off by a
    /// crash; one that waits for a card keeps saying so.
    pub async fn pause_run(&self, execution_id: &str) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query("UPDATE executions SET status = 'queued' WHERE id = ? AND status = 'running'")
            .bind(execution_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::query(
            "INSERT INTO run_progress (execution_id, seen_ms) VALUES (?, ?) \
             ON CONFLICT (execution_id) DO UPDATE SET seen_ms = excluded.seen_ms",
        )
        .bind(execution_id)
        .bind(now_ms() as i64)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        tx.commit().await.map_err(|e| e.to_string())
    }

    /// Saves that a tool call is about to run. A repeatable call that a
    /// restart cut off starts a second time.
    pub async fn start_step(
        &self,
        execution_id: &str,
        call_id: &str,
        tool: &str,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "INSERT INTO run_steps (execution_id, call_id, tool, started_ms) VALUES (?, ?, ?, ?) \
             ON CONFLICT (execution_id, call_id) DO UPDATE SET started_ms = excluded.started_ms",
        )
        .bind(execution_id)
        .bind(call_id)
        .bind(tool)
        .bind(now_ms() as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Saves the result of a started tool call.
    pub async fn finish_step(
        &self,
        execution_id: &str,
        call_id: &str,
        content: &str,
        is_error: bool,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "UPDATE run_steps SET finished_ms = ?, is_error = ?, content = ? \
             WHERE execution_id = ? AND call_id = ?",
        )
        .bind(now_ms() as i64)
        .bind(is_error)
        .bind(content)
        .bind(execution_id)
        .bind(call_id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if result.rows_affected() == 0 {
            return Err("the start of this call was never saved".into());
        }
        Ok(())
    }

    /// How an unfinished run was started, when that was saved.
    pub async fn run_record(&self, execution_id: &str) -> Result<Option<String>, String> {
        sqlx::query_scalar("SELECT spec_json FROM run_records WHERE execution_id = ?")
            .bind(execution_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())
    }

    /// The saved tool calls of an unfinished run, in the order they started.
    pub async fn run_steps(
        &self,
        execution_id: &str,
    ) -> Result<Vec<crate::run_record::SavedStep>, String> {
        let rows: Vec<(String, String, Option<String>, Option<bool>)> = sqlx::query_as(
            "SELECT call_id, tool, content, is_error FROM run_steps \
             WHERE execution_id = ? ORDER BY rowid",
        )
        .bind(execution_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(
                |(call_id, tool, content, is_error)| crate::run_record::SavedStep {
                    call_id,
                    tool,
                    result: content.zip(is_error),
                },
            )
            .collect())
    }

    /// Deletes what was saved for runs that have ended or no longer exist.
    /// The end of a run deletes its own rows; this catches the others, such
    /// as runs an older version ended after a rollback.
    pub async fn prune_run_records(&self) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut pruned = 0;
        for table in [
            "run_records",
            "run_steps",
            "run_progress",
            "gateway_card_tokens",
        ] {
            pruned += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE execution_id NOT IN \
                 (SELECT id FROM executions \
                  WHERE status NOT IN ('completed', 'failed', 'cancelled'))"
            )))
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?
            .rows_affected();
        }
        Ok(pruned)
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
        // A run that goes on after a restart keeps its first start.
        sqlx::query(
            "UPDATE executions SET status = 'running', started_ms = COALESCE(started_ms, ?) \
             WHERE id = ?",
        )
        .bind(started_ms as i64)
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Records the model that actually answers an execution, when a
    /// fallback took over from the one stored at submission.
    pub async fn set_model(&self, id: &str, model: &str) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query("UPDATE executions SET model = ? WHERE id = ?")
            .bind(model)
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
            let stamped = sqlx::query(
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
            // The ledger is charged only by the stamp that made the row
            // terminal, so an execution is counted exactly once. A run that
            // never reached the model (queue full, shutdown) is not a turn.
            let spent = outcome.input_tokens > 0 || outcome.output_tokens > 0;
            if let Some(account) = &outcome.usage_account
                && stamped.rows_affected() == 1
                && (spent || outcome.status == RunStatus::Completed)
            {
                add_usage(
                    &mut conn,
                    &crate::budgets::utc_day(outcome.finished_ms),
                    account,
                    outcome.input_tokens,
                    outcome.output_tokens,
                )
                .await?;
            }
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
            // An ended run never goes on, so what was saved for that goes.
            for statement in [
                "DELETE FROM run_records WHERE execution_id = ?",
                "DELETE FROM run_steps WHERE execution_id = ?",
                "DELETE FROM run_progress WHERE execution_id = ?",
                "DELETE FROM gateway_card_tokens WHERE execution_id = ?",
            ] {
                sqlx::query(statement)
                    .bind(id)
                    .execute(&mut *conn)
                    .await
                    .map_err(|e| format!("deleting the saved run: {e}"))?;
            }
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

    /// `call_id` is the model's call that asks, `note_json` what the card
    /// says beside it; both let the request outlive a restart.
    pub async fn insert_permission_request(
        &self,
        row: &PermissionRow,
        call_id: Option<&str>,
        note_json: Option<&str>,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "INSERT INTO permission_requests \
             (id, execution_id, session_id, tool, input_json, side_effect, state, created_ms, \
              call_id, note_json) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&row.id)
        .bind(&row.execution_id)
        .bind(&row.session_id)
        .bind(&row.tool)
        .bind(&row.input_json)
        .bind(&row.side_effect)
        .bind(&row.state)
        .bind(row.created_ms as i64)
        .bind(call_id)
        .bind(note_json)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The open and answered requests of a run for calls that never started:
    /// the newest per call.
    pub async fn carried_permissions(
        &self,
        execution_id: &str,
    ) -> Result<Vec<CarriedPermission>, String> {
        let calls: Vec<(String, String, Option<String>)> = sqlx::query_as(
            "SELECT id, call_id, note_json FROM permission_requests p \
             WHERE execution_id = ?1 AND call_id IS NOT NULL \
               AND state IN ('pending', 'allowed_once', 'allowed_session', 'denied') \
               AND NOT EXISTS (SELECT 1 FROM run_steps s \
                               WHERE s.execution_id = ?1 AND s.call_id = p.call_id) \
               AND NOT EXISTS (SELECT 1 FROM permission_requests later \
                               WHERE later.execution_id = ?1 AND later.call_id = p.call_id \
                                 AND later.rowid > p.rowid)",
        )
        .bind(execution_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let mut carried = Vec::with_capacity(calls.len());
        for (id, call_id, note_json) in calls {
            if let Some(row) = self.get_permission(execution_id, &id).await? {
                carried.push(CarriedPermission {
                    row,
                    call_id,
                    note_json,
                });
            }
        }
        Ok(carried)
    }

    /// Saves the buttons of a card, so that they work after a restart.
    pub async fn save_card_buttons(
        &self,
        execution_id: &str,
        permission_id: &str,
        buttons: &[CardButton],
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut tx = self.pool.begin().await.map_err(|e| e.to_string())?;
        for button in buttons {
            sqlx::query(
                "INSERT INTO gateway_card_tokens \
                 (token, execution_id, permission_id, payload, expires_ms) \
                 VALUES (?, ?, ?, ?, ?)",
            )
            .bind(&button.token)
            .bind(execution_id)
            .bind(permission_id)
            .bind(&button.payload)
            .bind(button.expires_ms as i64)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }
        tx.commit().await.map_err(|e| e.to_string())
    }

    /// The card is in the outbox, so the next process posts no second one.
    pub async fn mark_card_posted(&self, permission_id: &str) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query("UPDATE gateway_card_tokens SET posted = 1 WHERE permission_id = ?")
            .bind(permission_id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// The buttons of a run's cards that were handed to the outbox. A crash
    /// can come before `posted` is saved, so the outbox itself counts too;
    /// it forgets old rows, which is what `posted` is for.
    pub async fn card_buttons(&self, execution_id: &str) -> Result<Vec<CardButton>, String> {
        let rows: Vec<(String, String, String, i64)> = sqlx::query_as(
            "SELECT token, permission_id, payload, expires_ms FROM gateway_card_tokens \
             WHERE execution_id = ? AND (posted = 1 OR EXISTS \
               (SELECT 1 FROM gateway_outbox \
                WHERE kind = 'permission' AND instr(payload_json, token) > 0))",
        )
        .bind(execution_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(token, permission_id, payload, expires_ms)| CardButton {
                token,
                permission_id,
                payload,
                expires_ms: expires_ms.max(0) as u64,
            })
            .collect())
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

    /// Records an "Always allow" grant for a session. `grant_key` is the
    /// broker's key (tool, plus the exact request for a built-in tool).
    pub async fn insert_permission_grant(
        &self,
        session_id: &str,
        grant_key: &str,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::query(
            "INSERT OR IGNORE INTO permission_grants (session_id, grant_key, created_ms) \
             VALUES (?, ?, ?)",
        )
        .bind(session_id)
        .bind(grant_key)
        .bind(now_ms() as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub async fn has_permission_grant(
        &self,
        session_id: &str,
        grant_key: &str,
    ) -> Result<bool, String> {
        let found: Option<i64> = sqlx::query_scalar(
            "SELECT 1 FROM permission_grants WHERE session_id = ? AND grant_key = ?",
        )
        .bind(session_id)
        .bind(grant_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(found.is_some())
    }

    /// Removes one grant, or every grant of the session when `grant_key`
    /// is `None`.
    pub async fn delete_permission_grants(
        &self,
        session_id: &str,
        grant_key: Option<&str>,
    ) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "DELETE FROM permission_grants \
             WHERE session_id = ? AND (? IS NULL OR grant_key = ?)",
        )
        .bind(session_id)
        .bind(grant_key)
        .bind(grant_key)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(result.rows_affected())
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

    /// Newest-first page of one category's audit rows, only rows with
    /// `seq` below `before` (the previous page's last id) when given.
    pub async fn list_audit(
        &self,
        category: &str,
        limit: u32,
        before: Option<i64>,
    ) -> Result<Vec<AuditRow>, String> {
        let rows: Vec<(i64, i64, String, String, Option<String>)> = sqlx::query_as(
            "SELECT seq, ts_ms, actor, action, detail_json FROM audit_log \
             WHERE category = ? AND (? IS NULL OR seq < ?) \
             ORDER BY seq DESC LIMIT ?",
        )
        .bind(category)
        .bind(before)
        .bind(before)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(id, ts_ms, actor, action, detail)| AuditRow {
                id,
                ts_ms: ts_ms.max(0) as u64,
                category: category.to_owned(),
                actor,
                action,
                detail: detail.and_then(|text| serde_json::from_str(&text).ok()),
            })
            .collect())
    }

    /// Startup recovery: in-flight executions are marked
    /// Runs that finished at or after `since_ms`: how many failed at the
    /// model provider, how many completed, and the newest provider error.
    pub async fn provider_window(
        &self,
        since_ms: u64,
    ) -> Result<crate::alerts::ProviderWindow, String> {
        let (failed, completed): (Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT SUM(status = 'failed' AND error_class = 'provider'), \
                    SUM(status = 'completed') \
             FROM executions WHERE finished_ms >= ?",
        )
        .bind(since_ms as i64)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let last_error: Option<Option<String>> = sqlx::query_scalar(
            "SELECT error_message FROM executions \
             WHERE status = 'failed' AND error_class = 'provider' AND finished_ms >= ? \
             ORDER BY finished_ms DESC LIMIT 1",
        )
        .bind(since_ms as i64)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(crate::alerts::ProviderWindow {
            failed: failed.unwrap_or(0).max(0) as u64,
            completed: completed.unwrap_or(0).max(0) as u64,
            last_error: last_error.flatten(),
        })
    }

    /// Marks the runs a restart cut off, except `going_on`, as
    /// `failed`/`interrupted_by_restart` and appends an `execution.failed`
    /// event to each. Returns their ids.
    pub async fn recover_interrupted(&self, going_on: &[&str]) -> Result<Vec<String>, String> {
        let now = now_ms();
        // A permission request the dead process was waiting on can only be
        // answered when its run goes on and asks for the same call again.
        // Otherwise the run is failed below and the card answers "expired".
        // Left `pending`, the row would list as an open approval forever.
        let kept = serde_json::to_string(going_on).map_err(|e| e.to_string())?;
        sqlx::query(
            "UPDATE permission_requests SET state = 'cancelled', decided_ms = ? \
             WHERE state = 'pending' AND (call_id IS NULL \
               OR execution_id NOT IN (SELECT value FROM json_each(?)))",
        )
        .bind(now as i64)
        .bind(kept)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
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
            if going_on.contains(&id.as_str()) {
                continue;
            }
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
                    error: "interrupted by process restart; not resumed".into(),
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

    /// Retention sweep for permission-request rows, except those that still
    /// wait for an answer. Returns rows pruned.
    pub async fn prune_permission_requests(&self, older_than_ms: u64) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let old = "DELETE FROM permission_requests WHERE created_ms < ? AND state != 'pending'";
        let result = sqlx::query(old)
            .bind(older_than_ms as i64)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(result.rows_affected())
    }

    /// Adds one finished turn to the usage ledger for `day` (`YYYY-MM-DD`,
    /// UTC). Gateway turns are charged by [`Self::finish_and_emit`]; this is
    /// the same write on its own.
    pub async fn record_usage(
        &self,
        day: &str,
        account: &crate::budgets::UsageAccount,
        input_tokens: u64,
        output_tokens: u64,
    ) -> Result<(), String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut conn = self
            .pool
            .acquire()
            .await
            .map_err(|e| format!("acquiring connection: {e}"))?;
        add_usage(&mut conn, day, account, input_tokens, output_tokens).await
    }

    /// Tokens used on `day` by the whole process, by the account's bot and
    /// by the account's subject with that bot.
    pub async fn usage_totals(
        &self,
        day: &str,
        account: &crate::budgets::UsageAccount,
    ) -> Result<crate::budgets::UsageTotals, String> {
        let (global, bot, subject): (i64, i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(input_tokens + output_tokens), 0), \
                    COALESCE(SUM(CASE WHEN bot_id = ?1 \
                        THEN input_tokens + output_tokens END), 0), \
                    COALESCE(SUM(CASE WHEN bot_id = ?1 AND subject = ?2 \
                        THEN input_tokens + output_tokens END), 0) \
             FROM gateway_usage WHERE day = ?3",
        )
        .bind(&account.bot_id)
        .bind(&account.subject)
        .bind(day)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(crate::budgets::UsageTotals {
            global: global.max(0) as u64,
            bot: bot.max(0) as u64,
            subject: subject.max(0) as u64,
        })
    }

    /// The average tokens of one finished turn of `bot_id` from `first_day`
    /// on; `None` while the ledger holds no turn of it in that time.
    pub async fn usage_turn_average(
        &self,
        first_day: &str,
        bot_id: &str,
    ) -> Result<Option<u64>, String> {
        let (tokens, turns): (i64, i64) = sqlx::query_as(
            "SELECT COALESCE(SUM(input_tokens + output_tokens), 0), COALESCE(SUM(turns), 0) \
             FROM gateway_usage WHERE bot_id = ? AND day >= ?",
        )
        .bind(bot_id)
        .bind(first_day)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok((turns > 0).then(|| tokens.max(0) as u64 / turns as u64))
    }

    /// Every ledger row of `day`, largest first.
    pub async fn usage_rows(&self, day: &str) -> Result<Vec<UsageRow>, String> {
        let rows: Vec<(String, String, i64, i64, i64)> = sqlx::query_as(
            "SELECT bot_id, subject, input_tokens, output_tokens, turns FROM gateway_usage \
             WHERE day = ? ORDER BY input_tokens + output_tokens DESC, bot_id, subject",
        )
        .bind(day)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(bot_id, subject, input, output, turns)| UsageRow {
                bot_id,
                subject,
                input_tokens: input.max(0) as u64,
                output_tokens: output.max(0) as u64,
                turns: turns.max(0) as u64,
            })
            .collect())
    }

    /// Claims a once-per-day marker (an over-budget notice, a budget
    /// alert). `true` for the first claim of `mark` on `day` only.
    pub async fn claim_usage_mark(&self, day: &str, mark: &str) -> Result<bool, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let result = sqlx::query(
            "INSERT OR IGNORE INTO gateway_usage_marks (day, mark, created_ms) VALUES (?, ?, ?)",
        )
        .bind(day)
        .bind(mark)
        .bind(now_ms() as i64)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(result.rows_affected() == 1)
    }

    /// Retention sweep for the usage ledger and its markers: drops every
    /// day before `first_kept_day`. Returns rows pruned.
    pub async fn prune_usage(&self, first_kept_day: &str) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let mut pruned = 0;
        for statement in [
            "DELETE FROM gateway_usage WHERE day < ?",
            "DELETE FROM gateway_usage_marks WHERE day < ?",
        ] {
            let result = sqlx::query(statement)
                .bind(first_kept_day)
                .execute(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
            pruned += result.rows_affected();
        }
        Ok(pruned)
    }

    /// Conversations holding `message_id` as a claimed follow-up, for a
    /// claimed message that is refused before its turn begins.
    pub async fn claimed_gateway_conversations(
        &self,
        message_id: &str,
    ) -> Result<Vec<String>, String> {
        let rows: Vec<(String,)> = sqlx::query_as(
            "SELECT conversation_key FROM gateway_inbox \
             WHERE message_id = ? AND state = 'claimed'",
        )
        .bind(message_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(|(key,)| key).collect())
    }

    /// Whether a once-per-day marker was claimed (see
    /// [`Self::claim_usage_mark`]).
    pub async fn has_usage_mark(&self, day: &str, mark: &str) -> Result<bool, String> {
        let found: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM gateway_usage_marks WHERE day = ? AND mark = ?",
        )
        .bind(day)
        .bind(mark)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(found > 0)
    }

    /// Every execution that reached a terminal state in
    /// `[from_ms, to_ms)`, for the daily digest.
    pub async fn finished_runs(
        &self,
        from_ms: u64,
        to_ms: u64,
    ) -> Result<Vec<FinishedRun>, String> {
        type Raw = (
            String,
            Option<String>,
            Option<String>,
            Option<i64>,
            i64,
            Option<String>,
        );
        let rows: Vec<Raw> = sqlx::query_as(
            "SELECT status, model, error_class, started_ms, finished_ms, idempotency_key \
             FROM executions \
             WHERE finished_ms >= ? AND finished_ms < ? \
               AND status IN ('completed', 'failed', 'cancelled')",
        )
        .bind(from_ms as i64)
        .bind(to_ms as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(
                |(status, model, error_class, started_ms, finished_ms, idempotency_key)| {
                    FinishedRun {
                        status: status_from_text(&status),
                        model,
                        error_class,
                        started_ms: started_ms.map(|value| value.max(0) as u64),
                        finished_ms: finished_ms.max(0) as u64,
                        idempotency_key,
                    }
                },
            )
            .collect())
    }

    /// Outbox rows that were given up (`dead`) in `[from_ms, to_ms)`. A
    /// dead row keeps the time it was given up in `next_attempt_ms`.
    pub async fn outbox_given_up(&self, from_ms: u64, to_ms: u64) -> Result<u64, String> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM gateway_outbox \
             WHERE state = 'dead' AND next_attempt_ms >= ? AND next_attempt_ms < ?",
        )
        .bind(from_ms as i64)
        .bind(to_ms as i64)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(count.max(0) as u64)
    }

    /// The status of the newest execution recorded under
    /// `idempotency_key`, `None` when there is none.
    pub async fn run_status_by_key(
        &self,
        idempotency_key: &str,
    ) -> Result<Option<RunStatus>, String> {
        let status: Option<String> = sqlx::query_scalar(
            "SELECT status FROM executions WHERE idempotency_key = ? \
             ORDER BY created_ms DESC LIMIT 1",
        )
        .bind(idempotency_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(status.map(|status| status_from_text(&status)))
    }
}

/// One terminal execution as the daily digest reads it.
#[derive(Debug, Clone)]
pub struct FinishedRun {
    pub status: RunStatus,
    pub model: Option<String>,
    pub error_class: Option<String>,
    pub started_ms: Option<u64>,
    pub finished_ms: u64,
    /// `<bot session prefix>:chat:<message id>` for a gateway chat turn.
    pub idempotency_key: Option<String>,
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

impl sqlx::FromRow<'_, sqlx::sqlite::SqliteRow> for UnfinishedRun {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> Result<Self, sqlx::Error> {
        use sqlx::Row;
        let progress: Option<String> = row.try_get("progress_json")?;
        let progress = progress.map_or(Ok(RunProgress::default()), |json| {
            serde_json::from_str(&json)
        });
        // Without its limits a run cannot go on, but the server must start.
        let record = match &progress {
            Ok(_) => row.try_get("spec_json")?,
            Err(error) => {
                tracing::error!(%error, "reading the saved progress of a run");
                None
            }
        };
        let count = |column: &str| -> Result<u64, sqlx::Error> {
            Ok(row.try_get::<i64, _>(column)?.max(0) as u64)
        };
        Ok(Self {
            row: ExecRowRaw::from_row(row)?.into(),
            principal: row
                .try_get::<Option<String>, _>("principal")?
                .unwrap_or_default(),
            record,
            began: row
                .try_get::<Option<i64>, _>("began")?
                .map(|began| began.max(0) as u64),
            progress: progress.unwrap_or_default(),
            results: count("results")?,
            crashes: count("crashes")? as u32,
            crash_mark: count("crash_mark")?,
            last_seq: count("last_seq")?,
            last_ms: count("last_ms")?,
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

/// Adds `gateway_outbox.digest_id` to a table created before quiet
/// hours existed (`CREATE TABLE IF NOT EXISTS` never alters a table).
async fn migrate_outbox(pool: &SqlitePool) -> Result<(), String> {
    let present: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pragma_table_info('gateway_outbox') WHERE name = 'digest_id'",
    )
    .fetch_one(pool)
    .await
    .map_err(|e| e.to_string())?;
    if present == 0 {
        sqlx::query("ALTER TABLE gateway_outbox ADD COLUMN digest_id INTEGER")
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Columns that came after their table. All may be empty, so an older
/// version still reads and writes these tables.
/// A permission request that its run may ask for again after a restart.
pub struct CarriedPermission {
    pub row: PermissionRow,
    pub call_id: String,
    pub note_json: Option<String>,
}

/// One button of a permission card.
pub struct CardButton {
    pub token: String,
    pub permission_id: String,
    pub payload: String,
    pub expires_ms: u64,
}

async fn migrate_columns(pool: &SqlitePool) -> Result<(), String> {
    for (table, column) in [
        // Where the turn answers.
        ("gateway_turns", "channel_id"),
        // `run_record::ChatDelivery`, for a turn that goes on after a restart.
        ("gateway_turns", "delivery_json"),
        // The status message ("Thinking") that is still in the channel.
        ("gateway_turns", "progress_message_id"),
        ("gateway_interrupted_turns", "progress_message_id"),
        // `run_record::UncertainCall`s, for the notice.
        ("gateway_interrupted_turns", "uncertain_json"),
        // For a request that outlives a restart: the call that asks, and
        // what its card says beside it.
        ("permission_requests", "call_id"),
        ("permission_requests", "note_json"),
    ] {
        let present: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pragma_table_info(?) WHERE name = ?")
                .bind(table)
                .bind(column)
                .fetch_one(pool)
                .await
                .map_err(|e| e.to_string())?;
        if present == 0 {
            sqlx::query(sqlx::AssertSqlSafe(format!(
                "ALTER TABLE {table} ADD COLUMN {column} TEXT"
            )))
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Databases created before the inbox was keyed per conversation have
/// `message_id` UNIQUE on its own, which let one bot's row stand in for
/// every bot mentioned in the same message. SQLite cannot drop a column
/// constraint, so the table is rebuilt with every row and `seq` kept.
async fn migrate_inbox(pool: &SqlitePool) -> Result<(), String> {
    let ddl: Option<String> = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'gateway_inbox'",
    )
    .fetch_optional(pool)
    .await
    .map_err(|e| e.to_string())?;
    if !ddl.is_some_and(|ddl| ddl.contains("message_id TEXT NOT NULL UNIQUE")) {
        return Ok(());
    }
    let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
    for statement in [
        "CREATE TABLE gateway_inbox_rebuilt (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            conversation_key TEXT NOT NULL,
            message_id TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            input_text TEXT NOT NULL,
            state TEXT NOT NULL,
            created_ms INTEGER NOT NULL,
            claimed_ms INTEGER,
            UNIQUE (conversation_key, message_id)
        )",
        "INSERT INTO gateway_inbox_rebuilt \
         (seq, conversation_key, message_id, payload_json, input_text, state, created_ms, claimed_ms) \
         SELECT seq, conversation_key, message_id, payload_json, input_text, state, created_ms, claimed_ms \
         FROM gateway_inbox",
        "DROP TABLE gateway_inbox",
        "ALTER TABLE gateway_inbox_rebuilt RENAME TO gateway_inbox",
        "CREATE INDEX IF NOT EXISTS ix_gateway_inbox_ready \
         ON gateway_inbox(conversation_key, state, seq)",
    ] {
        sqlx::query(statement)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())
}

/// A restarted process cannot still be sending: a `sending` row becomes
/// `pending` again (the send may have landed, so delivery is at least
/// once, ADR 0038).
async fn recover_outbox(pool: &SqlitePool) -> Result<(), String> {
    sqlx::query("UPDATE gateway_outbox SET state = 'pending' WHERE state = 'sending'")
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        ExecutionRow, ExecutionStore, NewOutboxRow, OutboxChange, RunStatus, TerminalOutcome,
        now_ms,
    };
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

    #[tokio::test]
    async fn the_provider_window_counts_only_recent_provider_failures_and_successes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("window.sqlite3"))
            .await
            .expect("store");
        // (id, status, error class, error message, finished at)
        let runs = [
            ("old", "failed", Some("provider"), Some("old outage"), 100),
            ("auth-1", "failed", Some("provider"), Some("first"), 1_000),
            (
                "auth-2",
                "failed",
                Some("provider"),
                Some("402 Payment Required"),
                2_000,
            ),
            (
                "turns",
                "failed",
                Some("max_turns"),
                Some("too many turns"),
                2_500,
            ),
            ("fine", "completed", None, None, 1_500),
        ];
        for (id, status, class, message, finished) in runs {
            store
                .insert_execution(&row(id, RunStatus::Queued), "tester", None, None, None)
                .await
                .expect("insert");
            sqlx::query(
                "UPDATE executions SET status = ?, error_class = ?, error_message = ?, \
                 finished_ms = ? WHERE id = ?",
            )
            .bind(status)
            .bind(class)
            .bind(message)
            .bind(finished)
            .bind(id)
            .execute(&store.pool)
            .await
            .expect("finish");
        }
        let window = store.provider_window(500).await.expect("window");
        assert_eq!(
            window.failed, 2,
            "the old failure and the max_turns one are not counted"
        );
        assert_eq!(window.completed, 1);
        assert_eq!(window.last_error.as_deref(), Some("402 Payment Required"));

        let empty = store.provider_window(10_000).await.expect("empty window");
        assert_eq!(empty, crate::alerts::ProviderWindow::default());
    }

    // spec: durable-execution.R-006
    #[tokio::test]
    async fn what_is_saved_for_an_ended_or_missing_run_is_pruned() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("db.sqlite3"))
            .await
            .expect("store");
        for (id, status) in [
            ("live", RunStatus::Running),
            ("ended", RunStatus::Completed),
        ] {
            assert!(
                store
                    .insert_execution(&row(id, status), "local", None, None, Some("{}"))
                    .await
                    .expect("insert")
            );
        }
        for id in ["live", "ended", "missing"] {
            store.start_step(id, "call", "shell").await.expect("start");
        }

        assert_eq!(store.prune_run_records().await.expect("prune"), 3);

        assert!(store.run_record("live").await.expect("record").is_some());
        assert_eq!(store.run_steps("live").await.expect("steps").len(), 1);
        assert!(store.run_record("ended").await.expect("record").is_none());
        for id in ["ended", "missing"] {
            assert!(store.run_steps(id).await.expect("steps").is_empty());
        }
    }

    /// SC-003 of specs/durable-execution.md: what saving costs one call.
    /// Run it with `cargo test --release -p agentos-server --lib -- --ignored
    /// --nocapture saving_a_call`.
    #[tokio::test]
    #[ignore = "a measurement, not a check"]
    async fn saving_a_call_is_timed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("db.sqlite3"))
            .await
            .expect("store");
        let result = "x".repeat(8 * 1024);
        let mut times = Vec::new();
        for call in 0..1_000 {
            let call = call.to_string();
            let begun = std::time::Instant::now();
            store
                .start_step("run", &call, "shell")
                .await
                .expect("start");
            store
                .finish_step("run", &call, &result, false)
                .await
                .expect("finish");
            times.push(begun.elapsed());
        }
        times.sort();
        println!(
            "start and result of one call, 8 KiB: p50 {:?}, p95 {:?}, max {:?}",
            times[500], times[950], times[999]
        );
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
                .insert_execution(&queued, "local", None, None, None)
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
                    usage_account: None,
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
                    usage_account: None,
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

    #[tokio::test]
    async fn two_bots_queue_and_finish_the_same_message_independently() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("inbox.sqlite3"))
            .await
            .expect("store");
        // "@A @B ..." while both bots are busy: one Discord message, two conversations.
        for bot in ["discord:a:chan", "discord:b:chan"] {
            assert!(
                store
                    .enqueue_gateway_message(bot, "m1", "{}", "hello")
                    .await
                    .expect("enqueue"),
                "{bot} gets its own row"
            );
        }
        let claimed = store
            .claim_next_gateway_message("discord:a:chan")
            .await
            .expect("claim a")
            .expect("row for a");
        store
            .finish_gateway_message("discord:a:chan", &claimed.message_id)
            .await
            .expect("finish a");
        let for_b = store
            .claim_next_gateway_message("discord:b:chan")
            .await
            .expect("claim b");
        assert_eq!(
            for_b.map(|row| row.message_id).as_deref(),
            Some("m1"),
            "bot A finishing m1 must not finish bot B's row"
        );
    }

    #[tokio::test]
    async fn a_new_message_waits_behind_queued_ones_but_the_queue_head_does_not() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("inbox.sqlite3"))
            .await
            .expect("store");
        assert!(!store.gateway_queue_ahead("c", "new").await.expect("check"));
        for id in ["b1", "b2"] {
            store
                .enqueue_gateway_message("c", id, "{}", id)
                .await
                .expect("enqueue");
        }
        assert!(store.gateway_queue_ahead("c", "new").await.expect("check"));
        assert!(
            !store
                .gateway_queue_ahead("other", "new")
                .await
                .expect("check"),
            "another conversation's queue is not in the way"
        );
        // b1 claimed from the inbox runs even though b2 is still queued.
        let head = store
            .claim_next_gateway_message("c")
            .await
            .expect("claim")
            .expect("row");
        assert_eq!(head.message_id, "b1");
        assert!(!store.gateway_queue_ahead("c", "b1").await.expect("check"));
        assert!(store.gateway_queue_ahead("c", "new").await.expect("check"));
    }

    #[tokio::test]
    async fn a_claimed_message_that_finds_the_session_busy_goes_back_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("inbox.sqlite3"))
            .await
            .expect("store");
        for id in ["m1", "m2"] {
            store
                .enqueue_gateway_message("conversation", id, "{}", id)
                .await
                .expect("enqueue");
        }
        let first = store
            .claim_next_gateway_message("conversation")
            .await
            .expect("claim")
            .expect("row");
        assert_eq!(first.message_id, "m1");
        // Another turn took the session first, so m1 is queued again.
        assert!(
            !store
                .enqueue_gateway_message("conversation", "m1", "{}", "m1")
                .await
                .expect("requeue"),
            "a requeue is not a new message"
        );
        let again = store
            .claim_next_gateway_message("conversation")
            .await
            .expect("claim again")
            .expect("row");
        assert_eq!(again.message_id, "m1", "m1 keeps its place ahead of m2");
    }

    #[tokio::test]
    async fn a_restart_cancels_permission_requests_nobody_can_answer_any_more() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("perm.sqlite3"))
            .await
            .expect("store");
        let request = |id: &str, state: &str| super::PermissionRow {
            id: id.into(),
            execution_id: "execution".into(),
            session_id: "session".into(),
            tool: "shell".into(),
            input_json: "{}".into(),
            side_effect: "external_process".into(),
            state: state.into(),
            created_ms: 1,
            decided_ms: None,
        };
        store
            .insert_permission_request(&request("waiting", "pending"), None, None)
            .await
            .expect("pending row");
        store
            .insert_permission_request(&request("decided", "allowed_once"), None, None)
            .await
            .expect("decided row");

        store.recover_interrupted(&[]).await.expect("recover");

        for (id, expected) in [("waiting", "cancelled"), ("decided", "allowed_once")] {
            let row = store
                .get_permission("execution", id)
                .await
                .expect("read")
                .expect("row");
            assert_eq!(row.state, expected, "{id}");
        }
    }

    #[tokio::test]
    async fn a_restart_interrupts_started_turns_and_requeues_only_unstarted_messages() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("restart.sqlite3");
        {
            let store = ExecutionStore::open(&path).await.expect("store");
            // "started": claimed from the inbox and its turn began.
            // "unstarted": claimed, but the process died before the turn began.
            // "direct": a turn begun straight from a message, never queued.
            for (conversation, message) in [("started", "m1"), ("unstarted", "m2")] {
                store
                    .enqueue_gateway_message(conversation, message, "{}", message)
                    .await
                    .expect("enqueue");
                store
                    .claim_next_gateway_message(conversation)
                    .await
                    .expect("claim")
                    .expect("row");
            }
            let generation = store
                .begin_gateway_turn("started", "m1", "chan-1")
                .await
                .expect("begin");
            store
                .bind_gateway_execution("started", generation, "execution", None)
                .await
                .expect("bind");
            store
                .begin_gateway_turn("direct", "m3", "chan-3")
                .await
                .expect("begin direct");
            let done = store
                .begin_gateway_turn("finished", "m4", "chan-4")
                .await
                .expect("begin finished");
            store
                .finish_gateway_turn("finished", done, "completed")
                .await
                .expect("finish");
            store.pool.close().await;
        }

        let store = ExecutionStore::open(&path).await.expect("reopen");
        let open = store.recover_gateway(&[], &[]).await.expect("recover");
        assert_eq!(open, []);
        let mut interrupted = store
            .interrupted_gateway_turns()
            .await
            .expect("interrupted turns");
        interrupted.sort_by(|a, b| a.conversation_key.cmp(&b.conversation_key));
        let seen: Vec<(&str, &str, Option<&str>)> = interrupted
            .iter()
            .map(|turn| {
                (
                    turn.conversation_key.as_str(),
                    turn.source_message_id.as_str(),
                    turn.channel_id.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                ("direct", "m3", Some("chan-3")),
                ("started", "m1", Some("chan-1")),
            ],
            "running and starting turns are reported; a completed one is not"
        );
        assert!(
            store
                .claim_next_gateway_message("started")
                .await
                .expect("claim started")
                .is_none(),
            "a message whose turn had started is not run again"
        );
        assert_eq!(
            store
                .claim_next_gateway_message("unstarted")
                .await
                .expect("claim unstarted")
                .map(|row| row.message_id)
                .as_deref(),
            Some("m2"),
            "a message whose turn never started runs after the restart"
        );

        // Once the person has been told, the turn is closed for good.
        for turn in &interrupted {
            store
                .finish_gateway_turn(&turn.conversation_key, turn.generation, "failed")
                .await
                .expect("close");
        }
        store.pool.close().await;
        let store = ExecutionStore::open(&path).await.expect("third open");
        store.recover_gateway(&[], &[]).await.expect("recover");
        assert!(
            store
                .interrupted_gateway_turns()
                .await
                .expect("interrupted turns")
                .is_empty(),
            "the notice is not repeated on the next restart"
        );
    }

    #[tokio::test]
    async fn an_inbox_with_the_old_unique_message_id_is_rebuilt_with_its_rows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("old.sqlite3");
        {
            let store = ExecutionStore::open(&path).await.expect("store");
            // Put the table back into the shape older releases created.
            for statement in [
                "DROP TABLE gateway_inbox",
                "CREATE TABLE gateway_inbox (
                    seq INTEGER PRIMARY KEY AUTOINCREMENT,
                    conversation_key TEXT NOT NULL,
                    message_id TEXT NOT NULL UNIQUE,
                    payload_json TEXT NOT NULL,
                    input_text TEXT NOT NULL,
                    state TEXT NOT NULL,
                    created_ms INTEGER NOT NULL,
                    claimed_ms INTEGER
                )",
                "INSERT INTO gateway_inbox \
                 (seq, conversation_key, message_id, payload_json, input_text, state, created_ms) \
                 VALUES (7, 'discord:a:chan', 'm1', '{}', 'kept', 'queued', 1)",
            ] {
                sqlx::query(statement)
                    .execute(&store.pool)
                    .await
                    .expect("old schema");
            }
            store.pool.close().await;
        }
        let store = ExecutionStore::open(&path).await.expect("reopen");
        assert!(
            store
                .enqueue_gateway_message("discord:b:chan", "m1", "{}", "second bot")
                .await
                .expect("enqueue"),
            "the rebuilt table accepts the same message for another conversation"
        );
        let kept = store
            .claim_next_gateway_message("discord:a:chan")
            .await
            .expect("claim")
            .expect("old row survives");
        assert_eq!(kept.input_text, "kept");
        let next_seq: i64 =
            sqlx::query_scalar("SELECT seq FROM gateway_inbox WHERE conversation_key = ?")
                .bind("discord:b:chan")
                .fetch_one(&store.pool)
                .await
                .expect("seq");
        assert!(next_seq > 7, "new rows continue after the old seq");
    }

    #[tokio::test]
    async fn gateway_ingress_queue_turns_and_delivery_are_idempotent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("gateway.sqlite3"))
            .await
            .expect("store");

        assert!(
            store
                .claim_gateway_ingress("discord", "app", "m1")
                .await
                .expect("first ingress")
        );
        assert!(
            !store
                .claim_gateway_ingress("discord", "app", "m1")
                .await
                .expect("duplicate ingress")
        );

        for id in ["m2", "m3"] {
            assert!(
                store
                    .enqueue_gateway_message("conversation", id, "{}", id)
                    .await
                    .expect("enqueue")
            );
        }
        assert!(
            !store
                .enqueue_gateway_message("conversation", "m2", "{}", "duplicate")
                .await
                .expect("duplicate enqueue")
        );
        store
            .enqueue_gateway_message("other", "o1", "{}", "o1")
            .await
            .expect("enqueue other");
        assert_eq!(
            store
                .queued_gateway_conversations()
                .await
                .expect("queued conversations"),
            vec!["conversation".to_owned(), "other".to_owned()],
            "startup drain sees every conversation with queued input, oldest first"
        );
        store
            .cancel_gateway_queue("other")
            .await
            .expect("cancel other");
        let first = store
            .claim_next_gateway_message("conversation")
            .await
            .expect("claim")
            .expect("queued row");
        assert_eq!(first.message_id, "m2", "inbox is FIFO");
        store
            .finish_gateway_message("conversation", &first.message_id)
            .await
            .expect("finish message");
        assert_eq!(
            store
                .cancel_gateway_queue("conversation")
                .await
                .expect("cancel queue"),
            1
        );
        assert!(
            store
                .claim_next_gateway_message("conversation")
                .await
                .expect("empty after cancel")
                .is_none()
        );

        let generation = store
            .begin_gateway_turn("conversation", "m2", "channel")
            .await
            .expect("begin turn");
        assert_eq!(generation, 1);
        store
            .bind_gateway_execution("conversation", generation, "execution", None)
            .await
            .expect("bind execution");
        store
            .finish_gateway_turn("conversation", generation, "completed")
            .await
            .expect("finish turn");

        assert!(
            store
                .claim_gateway_delivery("answer:1", "conversation", generation, "answer")
                .await
                .expect("first delivery")
        );
        assert!(
            !store
                .claim_gateway_delivery("answer:1", "conversation", generation, "answer")
                .await
                .expect("duplicate delivery")
        );
        store
            .complete_gateway_delivery("answer:1")
            .await
            .expect("complete delivery");
    }

    fn outbox_message(channel: &str) -> NewOutboxRow<'_> {
        NewOutboxRow {
            kind: "attention",
            severity: "attention",
            channel_id: channel,
            thread_id: None,
            payload_json: "{}",
        }
    }

    /// The server can die between handing a card over and saving that.
    #[tokio::test]
    async fn a_card_in_the_outbox_counts_as_posted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("cards.sqlite3"))
            .await
            .expect("store");
        let button = super::CardButton {
            token: "abc123".into(),
            permission_id: "permission".into(),
            payload: "{}".into(),
            expires_ms: 1,
        };
        store
            .save_card_buttons("run", "permission", &[button])
            .await
            .expect("save");
        let known = store.card_buttons("run").await.expect("buttons");
        assert!(known.is_empty(), "nobody has seen this card");

        let card = NewOutboxRow {
            kind: "permission",
            payload_json: r#"{"action":"gw:pmallow:abc123"}"#,
            ..outbox_message("c-1")
        };
        store.enqueue_outbox(&card).await.expect("enqueue");
        assert_eq!(store.card_buttons("run").await.expect("buttons").len(), 1);
    }

    #[tokio::test]
    async fn outbox_rows_move_through_their_states() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = ExecutionStore::open(&dir.path().join("outbox.sqlite3"))
            .await
            .expect("store");
        let first = store
            .enqueue_outbox(&outbox_message("c-1"))
            .await
            .expect("enqueue");
        let second = store
            .enqueue_outbox(&outbox_message("c-2"))
            .await
            .expect("enqueue");

        // Oldest due row first; the claim counts the attempt.
        let claimed = store
            .claim_due_outbox(now_ms())
            .await
            .expect("claim")
            .expect("due row");
        assert_eq!((claimed.id, claimed.state.as_str()), (first, "sending"));
        assert_eq!(claimed.attempts, 1);

        // A failure with a next attempt reschedules; not due before then.
        let later = now_ms() + 60_000;
        store
            .fail_outbox(first, "discord rest status 502", Some(later))
            .await
            .expect("reschedule");
        let next = store
            .claim_due_outbox(now_ms())
            .await
            .expect("claim")
            .expect("second row due");
        assert_eq!(next.id, second);
        assert!(
            store
                .claim_due_outbox(now_ms())
                .await
                .expect("claim")
                .is_none(),
            "the rescheduled row is not due yet"
        );
        assert_eq!(store.next_outbox_due_ms().await.expect("due"), Some(later));
        store
            .mark_outbox_delivered(second, Some("m-9"))
            .await
            .expect("delivered");

        let again = store
            .claim_due_outbox(later)
            .await
            .expect("claim")
            .expect("rescheduled row due");
        assert_eq!((again.id, again.attempts), (first, 2));
        store
            .fail_outbox(first, "discord rest status 400", None)
            .await
            .expect("dead");

        let rows = store.list_outbox(None, 10, None).await.expect("list");
        assert_eq!(
            rows.iter().map(|row| row.id).collect::<Vec<_>>(),
            [second, first]
        );
        assert_eq!(rows[0].provider_message_id.as_deref(), Some("m-9"));
        assert_eq!(rows[1].state, "dead");
        assert_eq!(
            rows[1].last_error.as_deref(),
            Some("discord rest status 400")
        );
        let dead = store
            .list_outbox(Some("dead"), 10, None)
            .await
            .expect("list");
        assert_eq!(dead.len(), 1);
        let page = store
            .list_outbox(None, 10, Some(second))
            .await
            .expect("list");
        assert_eq!(page.iter().map(|row| row.id).collect::<Vec<_>>(), [first]);
        assert_eq!(
            store.outbox_counts().await.expect("counts"),
            [("dead".to_owned(), 1), ("delivered".to_owned(), 1)]
        );

        // Operator actions only apply to dead rows.
        assert_eq!(
            store.retry_outbox(second).await.expect("retry"),
            OutboxChange::NotDead
        );
        assert_eq!(
            store.delete_outbox(second).await.expect("delete"),
            OutboxChange::NotDead
        );
        assert_eq!(
            store.retry_outbox(999).await.expect("retry"),
            OutboxChange::NotFound
        );
        assert_eq!(
            store.retry_outbox(first).await.expect("retry"),
            OutboxChange::Done
        );
        let revived = store.get_outbox(first).await.expect("get").expect("row");
        assert_eq!((revived.state.as_str(), revived.attempts), ("pending", 0));
        let dead_id = store
            .record_dead_outbox(&outbox_message("c-3"), 3, "chunk failed")
            .await
            .expect("dead row");
        assert_eq!(
            store.delete_outbox(dead_id).await.expect("delete"),
            OutboxChange::Done
        );
        assert!(store.get_outbox(dead_id).await.expect("get").is_none());

        // Retention prunes delivered rows only.
        assert_eq!(
            store
                .prune_outbox_delivered(now_ms() + 1)
                .await
                .expect("prune"),
            1
        );
        assert!(store.get_outbox(first).await.expect("get").is_some());
    }

    #[tokio::test]
    async fn outbox_sending_rows_return_to_pending_on_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outbox-restart.sqlite3");
        let id = {
            let store = ExecutionStore::open(&path).await.expect("store");
            let id = store
                .enqueue_outbox(&outbox_message("c-1"))
                .await
                .expect("enqueue");
            store
                .claim_due_outbox(now_ms())
                .await
                .expect("claim")
                .expect("due row");
            id
        };
        let reopened = ExecutionStore::open(&path).await.expect("reopen");
        let row = reopened.get_outbox(id).await.expect("get").expect("row");
        assert_eq!(row.state, "pending", "an interrupted send is retried");
        assert_eq!(row.attempts, 1, "the interrupted attempt still counts");

        // The shared-pool open path recovers the same way.
        let claimed = reopened
            .claim_due_outbox(now_ms())
            .await
            .expect("claim")
            .expect("due row");
        assert_eq!(claimed.id, id);
        let shared = ExecutionStore::with_pool(reopened.pool.clone())
            .await
            .expect("with pool");
        let row = shared.get_outbox(id).await.expect("get").expect("row");
        assert_eq!(row.state, "pending");
    }

    #[tokio::test]
    async fn held_rows_fold_into_a_digest_and_old_tables_gain_the_link_column() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("outbox-held.sqlite3");
        // A table created before quiet hours existed (no digest_id).
        {
            use std::str::FromStr as _;
            let options =
                super::SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
                    .expect("options")
                    .create_if_missing(true);
            let pool = super::SqlitePool::connect_with(options)
                .await
                .expect("pool");
            sqlx::raw_sql(
                "CREATE TABLE gateway_outbox (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    created_ms INTEGER NOT NULL,
                    kind TEXT NOT NULL,
                    severity TEXT NOT NULL,
                    channel_id TEXT NOT NULL,
                    thread_id TEXT,
                    payload_json TEXT NOT NULL,
                    state TEXT NOT NULL,
                    attempts INTEGER NOT NULL DEFAULT 0,
                    next_attempt_ms INTEGER NOT NULL,
                    last_error TEXT,
                    delivered_ms INTEGER,
                    provider_message_id TEXT
                );",
            )
            .execute(&pool)
            .await
            .expect("old table");
            pool.close().await;
        }
        let store = ExecutionStore::open(&path).await.expect("store");
        let first = store
            .hold_outbox(&outbox_message("c-1"))
            .await
            .expect("hold");
        let second = store
            .hold_outbox(&outbox_message("c-1"))
            .await
            .expect("hold");
        assert!(
            store
                .claim_due_outbox(now_ms() + 1)
                .await
                .expect("claim")
                .is_none(),
            "held rows are never claimed for sending"
        );
        let held = store.held_outbox().await.expect("held");
        assert_eq!(
            held.iter().map(|row| row.id).collect::<Vec<_>>(),
            [first, second]
        );

        let digest = NewOutboxRow {
            kind: "digest",
            ..outbox_message("c-1")
        };
        let ids = store
            .digest_outbox(&[(digest, vec![first, second])])
            .await
            .expect("digest");
        assert_eq!(ids.len(), 1);
        assert!(store.held_outbox().await.expect("held").is_empty());
        for id in [first, second] {
            let row = store.get_outbox(id).await.expect("get").expect("row");
            assert_eq!(row.state, "digested");
            assert_eq!(row.digest_id, Some(ids[0]));
        }
        let queued = store
            .claim_due_outbox(now_ms() + 1)
            .await
            .expect("claim")
            .expect("the digest is a normal pending row");
        assert_eq!((queued.id, queued.kind.as_str()), (ids[0], "digest"));
        assert_eq!(
            store.outbox_counts().await.expect("counts"),
            [("digested".to_owned(), 2), ("sending".to_owned(), 1)]
        );
        // Digested rows age out with delivered ones.
        assert_eq!(
            store
                .prune_outbox_delivered(now_ms() + 1)
                .await
                .expect("prune"),
            2
        );
    }
}
