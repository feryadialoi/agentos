//! Reminders: the agent schedules a message for later, and the server
//! posts it back into the conversation it was set from when it falls due.
//!
//! Rows live in their own SQLite file so the agent's tools can be built
//! before the server state exists. Delivery is at-least-once: a reminder
//! is marked sent only after Discord accepted it, and a failed post is
//! retried on the next tick.

use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS reminders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id TEXT NOT NULL,
    conversation TEXT NOT NULL,
    text TEXT NOT NULL,
    due_ms INTEGER NOT NULL,
    state TEXT NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS reminders_due ON reminders (state, due_ms);
";

/// Added after the first release: the bot that set the reminder posts it.
/// Empty means the main bot (rows written before the column existed).
const ADD_BOT: &str = "ALTER TABLE reminders ADD COLUMN bot TEXT NOT NULL DEFAULT ''";

/// Failed deliveries so far, and the earliest time of the next one. A
/// reminder that cannot be posted (channel deleted, bot removed) used to be
/// tried every tick forever, and 50 of them filled the scan and blocked
/// every later reminder.
const ADD_ATTEMPTS: &str = "ALTER TABLE reminders ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0";
const ADD_NEXT_MS: &str = "ALTER TABLE reminders ADD COLUMN next_ms INTEGER NOT NULL DEFAULT 0";

/// Failed deliveries after which a reminder is `dead`. With the backoff
/// below that is about 3.4 hours of trying.
const MAX_ATTEMPTS: i64 = 10;

/// Wait before delivery attempt `attempts + 1`: 20 s doubling, capped at 1 h.
fn retry_delay_ms(attempts: i64) -> i64 {
    (20_000_i64 << attempts.clamp(0, 20)).min(3_600_000)
}

/// How often the dispatcher looks for due reminders.
const TICK: std::time::Duration = std::time::Duration::from_secs(20);
/// The furthest ahead a reminder may be set.
const MAX_AHEAD_MS: i64 = 366 * 24 * 3_600_000;
/// How many open reminders one user may hold.
const MAX_OPEN_PER_USER: i64 = 50;

/// One stored reminder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    pub id: i64,
    pub user_id: String,
    /// Application id of the bot that set it; empty for the main bot.
    pub bot: String,
    pub conversation: String,
    pub text: String,
    pub due_ms: i64,
}

/// Durable reminder rows.
#[derive(Debug, Clone)]
pub struct ReminderStore {
    pool: SqlitePool,
}

impl ReminderStore {
    pub async fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
            .map_err(|e| e.to_string())?
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::raw_sql(SCHEMA)
            .execute(&pool)
            .await
            .map_err(|e| e.to_string())?;
        add_column(&pool, ADD_BOT).await?;
        add_column(&pool, ADD_ATTEMPTS).await?;
        add_column(&pool, ADD_NEXT_MS).await?;
        Ok(Self { pool })
    }

    pub async fn add(
        &self,
        user_id: &str,
        bot: &str,
        conversation: &str,
        text: &str,
        due_ms: i64,
    ) -> Result<i64, String> {
        let open: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM reminders WHERE user_id = ? AND state = 'pending'",
        )
        .bind(user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if open.0 >= MAX_OPEN_PER_USER {
            return Err(format!(
                "you already have {MAX_OPEN_PER_USER} open reminders; cancel some first"
            ));
        }
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO reminders (user_id, bot, conversation, text, due_ms, state, created_ms) \
             VALUES (?, ?, ?, ?, ?, 'pending', ?) RETURNING id",
        )
        .bind(user_id)
        .bind(bot)
        .bind(conversation)
        .bind(text)
        .bind(due_ms)
        .bind(now_ms())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.0)
    }

    /// A user's pending reminders, soonest first.
    pub async fn pending_for(&self, user_id: &str) -> Result<Vec<Reminder>, String> {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, user_id, bot, conversation, text, due_ms FROM reminders \
             WHERE user_id = ? AND state = 'pending' ORDER BY due_ms",
        )
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(Reminder::from_row).collect())
    }

    /// Every pending reminder due at or before `now_ms`.
    pub async fn due(&self, now_ms: i64) -> Result<Vec<Reminder>, String> {
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT id, user_id, bot, conversation, text, due_ms FROM reminders \
             WHERE state = 'pending' AND due_ms <= ? AND next_ms <= ? \
             ORDER BY due_ms LIMIT 50",
        )
        .bind(now_ms)
        .bind(now_ms)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(Reminder::from_row).collect())
    }

    /// Cancels one of the user's own pending reminders.
    pub async fn cancel(&self, user_id: &str, id: i64) -> Result<bool, String> {
        let done = sqlx::query(
            "UPDATE reminders SET state = 'cancelled' \
             WHERE id = ? AND user_id = ? AND state = 'pending'",
        )
        .bind(id)
        .bind(user_id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(done.rows_affected() == 1)
    }

    pub async fn mark_sent(&self, id: i64) -> Result<(), String> {
        sqlx::query("UPDATE reminders SET state = 'sent' WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Records one failed delivery. The reminder waits out a growing delay
    /// before the next try, and becomes `dead` after [`MAX_ATTEMPTS`].
    /// Returns whether it is dead now.
    pub async fn mark_failed(&self, id: i64, now_ms: i64) -> Result<bool, String> {
        let attempts: i64 = sqlx::query_scalar(
            "UPDATE reminders SET attempts = attempts + 1 WHERE id = ? RETURNING attempts",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let dead = attempts >= MAX_ATTEMPTS;
        sqlx::query(
            "UPDATE reminders SET state = ?, next_ms = ? WHERE id = ? AND state = 'pending'",
        )
        .bind(if dead { "dead" } else { "pending" })
        .bind(now_ms + retry_delay_ms(attempts - 1))
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(dead)
    }
}

type Row = (i64, String, String, String, String, i64);

impl Reminder {
    fn from_row((id, user_id, bot, conversation, text, due_ms): Row) -> Self {
        Self {
            id,
            user_id,
            bot,
            conversation,
            text,
            due_ms,
        }
    }
}

/// Runs an `ALTER TABLE ... ADD COLUMN` once: a column that already exists
/// is the expected outcome on every start after the first.
pub(crate) async fn add_column(pool: &SqlitePool, statement: &'static str) -> Result<(), String> {
    match sqlx::query(statement).execute(pool).await {
        Ok(_) => Ok(()),
        Err(error) if error.to_string().contains("duplicate column") => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| ms.to_string())
}

/// Resolves the due time from either `at` (RFC 3339 with an offset) or
/// `in_minutes`, relative to `now`.
fn due_from(input: &Value, now: i64) -> Result<i64, ToolError> {
    let at = input.get("at").and_then(Value::as_str);
    let minutes = input.get("in_minutes").and_then(Value::as_f64);
    let due = match (at, minutes) {
        (Some(at), None) => chrono::DateTime::parse_from_rfc3339(at)
            .map_err(|e| {
                ToolError::InvalidInput(format!(
                    "`at` must be RFC 3339 with an offset, like 2026-11-12T09:00:00+07:00: {e}"
                ))
            })?
            .timestamp_millis(),
        (None, Some(minutes)) if minutes > 0.0 => now + (minutes * 60_000.0) as i64,
        (None, Some(_)) => {
            return Err(ToolError::InvalidInput(
                "`in_minutes` must be positive".into(),
            ));
        }
        _ => {
            return Err(ToolError::InvalidInput(
                "give exactly one of `at` or `in_minutes`".into(),
            ));
        }
    };
    if due <= now {
        return Err(ToolError::InvalidInput(format!(
            "that time is in the past (now is {})",
            rfc3339(now)
        )));
    }
    if due - now > MAX_AHEAD_MS {
        return Err(ToolError::InvalidInput(
            "reminders can be set at most a year ahead".into(),
        ));
    }
    Ok(due)
}

/// Who and where a reminder belongs to: only chat turns carry both.
/// Returns `(user, bot, conversation)`; the bot is the installation the
/// turn came through.
fn chat_caller(ctx: &ToolContext) -> Result<(String, String, String), ToolError> {
    let caller = ctx.caller.as_ref();
    match (
        caller.and_then(|c| c.user_id.clone()),
        caller.and_then(|c| c.conversation.clone()),
    ) {
        (Some(user), Some(conversation)) => Ok((
            user,
            caller
                .map(|c| c.installation_id.clone())
                .unwrap_or_default(),
            conversation,
        )),
        _ => Err(ToolError::Execution(
            "reminders are only available in chat conversations".into(),
        )),
    }
}

/// `reminder_set`, `reminder_list` and `reminder_cancel` over one store.
pub fn reminder_tools(store: Arc<ReminderStore>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(SetTool {
            store: store.clone(),
            schema: json!({
                "type": "object",
                "properties": {
                    "text": { "type": "string", "description": "What to remind them of, written to be read later." },
                    "at": { "type": "string", "description": "When, as RFC 3339 with an offset, e.g. 2026-11-12T09:00:00+07:00." },
                    "in_minutes": { "type": "number", "description": "Or: how many minutes from now." }
                },
                "required": ["text"],
                "additionalProperties": false
            }),
        }),
        Arc::new(ListTool {
            store: store.clone(),
            schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }),
        Arc::new(CancelTool {
            store,
            schema: json!({
                "type": "object",
                "properties": { "id": { "type": "integer" } },
                "required": ["id"],
                "additionalProperties": false
            }),
        }),
    ]
}

struct SetTool {
    store: Arc<ReminderStore>,
    schema: Value,
}

#[async_trait]
impl Tool for SetTool {
    fn name(&self) -> &str {
        "reminder_set"
    }
    fn description(&self) -> &str {
        "Schedules a reminder that is posted back into this conversation, mentioning the \
         person, when it falls due. Give `text` and exactly one of `at` (RFC 3339 with the \
         person's offset) or `in_minutes`. The result states the current time in UTC, so \
         call reminder_list first if you need the time to work out `at`."
    }
    fn input_schema(&self) -> &Value {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let (user, bot, conversation) = chat_caller(ctx)?;
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| ToolError::InvalidInput("`text` must not be empty".into()))?;
        if text.chars().count() > 1500 {
            return Err(ToolError::InvalidInput(
                "`text` is limited to 1500 characters".into(),
            ));
        }
        let now = now_ms();
        let due = due_from(input, now)?;
        let id = self
            .store
            .add(&user, &bot, &conversation, text, due)
            .await
            .map_err(ToolError::Execution)?;
        Ok(ToolOutput::text(format!(
            "Reminder {id} set for {} (now is {}).",
            rfc3339(due),
            rfc3339(now)
        )))
    }
}

struct ListTool {
    store: Arc<ReminderStore>,
    schema: Value,
}

#[async_trait]
impl Tool for ListTool {
    fn name(&self) -> &str {
        "reminder_list"
    }
    fn description(&self) -> &str {
        "Lists the person's pending reminders with their ids, and the current time in UTC."
    }
    fn input_schema(&self) -> &Value {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(&self, _input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let (user, _, _) = chat_caller(ctx)?;
        let pending = self
            .store
            .pending_for(&user)
            .await
            .map_err(ToolError::Execution)?;
        let mut out = format!("Now: {}\n", rfc3339(now_ms()));
        if pending.is_empty() {
            out.push_str("No pending reminders.");
        }
        for reminder in pending {
            out.push_str(&format!(
                "{}: {}: {}\n",
                reminder.id,
                rfc3339(reminder.due_ms),
                reminder.text
            ));
        }
        Ok(ToolOutput::text(out))
    }
}

struct CancelTool {
    store: Arc<ReminderStore>,
    schema: Value,
}

#[async_trait]
impl Tool for CancelTool {
    fn name(&self) -> &str {
        "reminder_cancel"
    }
    fn description(&self) -> &str {
        "Cancels one of the person's pending reminders by id."
    }
    fn input_schema(&self) -> &Value {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let (user, _, _) = chat_caller(ctx)?;
        let id = input
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| ToolError::InvalidInput("`id` must be an integer".into()))?;
        let cancelled = self
            .store
            .cancel(&user, id)
            .await
            .map_err(ToolError::Execution)?;
        Ok(ToolOutput::text(if cancelled {
            format!("Reminder {id} cancelled.")
        } else {
            format!("No pending reminder {id} of yours.")
        }))
    }
}

/// Posts due reminders until shutdown. `post(bot, conversation, payload)`
/// delivers one message through the bot that set the reminder and reports
/// whether the platform accepted it.
pub async fn run_dispatcher<F, Fut>(
    store: Arc<ReminderStore>,
    shutdown: tokio_util::sync::CancellationToken,
    post: F,
) where
    F: Fn(String, String, Value) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    loop {
        match store.due(now_ms()).await {
            Ok(due) => {
                for reminder in due {
                    let payload = json!({
                        "content": format!("⏰ <@{}> {}", reminder.user_id, reminder.text),
                        "allowed_mentions": { "users": [reminder.user_id] },
                    });
                    if post(reminder.bot.clone(), reminder.conversation.clone(), payload).await {
                        if let Err(error) = store.mark_sent(reminder.id).await {
                            tracing::warn!(%error, id = reminder.id, "reminder sent but not marked");
                        }
                    } else {
                        match store.mark_failed(reminder.id, now_ms()).await {
                            Ok(true) => tracing::error!(
                                id = reminder.id,
                                "reminder could not be delivered and was given up"
                            ),
                            Ok(false) => tracing::warn!(
                                id = reminder.id,
                                "reminder delivery failed; retrying later"
                            ),
                            Err(error) => {
                                tracing::warn!(%error, id = reminder.id, "reminder failure not recorded")
                            }
                        }
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "reminder scan failed"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn due_time_accepts_one_of_at_or_minutes() {
        let now = 1_780_000_000_000; // 2026-05-28
        assert_eq!(
            due_from(&json!({"in_minutes": 5}), now).unwrap(),
            now + 300_000
        );
        let at = due_from(&json!({"at": "2027-01-15T09:00:00+07:00"}), now).unwrap();
        assert_eq!(rfc3339(at), "2027-01-15T02:00:00Z");
        assert!(due_from(&json!({}), now).is_err());
        assert!(due_from(&json!({"in_minutes": 5, "at": "2027-01-15T09:00:00Z"}), now).is_err());
        assert!(due_from(&json!({"in_minutes": -1}), now).is_err());
        assert!(due_from(&json!({"at": "2020-01-01T00:00:00Z"}), now).is_err());
        assert!(due_from(&json!({"at": "tomorrow"}), now).is_err());
    }

    #[tokio::test]
    async fn store_lists_cancels_and_delivers_only_due_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = ReminderStore::open(&dir.path().join("r.sqlite3"))
            .await
            .unwrap();
        let soon = store.add("u1", "", "chan", "stretch", 1_000).await.unwrap();
        let later = store
            .add("u1", "", "chan", "call mum", 9_000)
            .await
            .unwrap();
        store
            .add("u2", "zorp", "chan", "not yours", 1_000)
            .await
            .unwrap();

        assert_eq!(store.pending_for("u1").await.unwrap().len(), 2);
        assert!(
            !store.cancel("u2", later).await.unwrap(),
            "others cannot cancel"
        );
        assert!(store.cancel("u1", later).await.unwrap());

        let due = store.due(5_000).await.unwrap();
        assert_eq!(due.len(), 2);
        assert!(
            due.iter().any(|r| r.bot == "zorp"),
            "a reminder remembers the bot that set it"
        );
        assert!(due.iter().any(|r| r.id == soon));
        store.mark_sent(soon).await.unwrap();
        assert_eq!(store.due(5_000).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_reminder_that_keeps_failing_backs_off_then_dies_without_blocking_others() {
        let dir = tempfile::tempdir().unwrap();
        let store = ReminderStore::open(&dir.path().join("r.sqlite3"))
            .await
            .unwrap();
        let broken = store.add("u1", "", "gone", "broken", 1_000).await.unwrap();
        let fine = store.add("u1", "", "chan", "fine", 2_000).await.unwrap();

        let mut now = 5_000;
        assert!(!store.mark_failed(broken, now).await.unwrap());
        let due: Vec<i64> = store.due(now).await.unwrap().iter().map(|r| r.id).collect();
        assert_eq!(
            due,
            vec![fine],
            "a failed reminder waits before its next try"
        );
        now += retry_delay_ms(0);
        assert_eq!(
            store.due(now).await.unwrap().len(),
            2,
            "then it is tried again"
        );

        let mut dead = false;
        for _ in 1..MAX_ATTEMPTS {
            now += 3_600_000;
            dead = store.mark_failed(broken, now).await.unwrap();
        }
        assert!(dead, "it is given up after {MAX_ATTEMPTS} failures");
        now += 10 * 3_600_000;
        let due: Vec<i64> = store.due(now).await.unwrap().iter().map(|r| r.id).collect();
        assert_eq!(due, vec![fine], "a dead reminder is never scanned again");
        assert_eq!(retry_delay_ms(0), 20_000);
        assert_eq!(retry_delay_ms(1), 40_000);
        assert_eq!(retry_delay_ms(50), 3_600_000);
    }
}
