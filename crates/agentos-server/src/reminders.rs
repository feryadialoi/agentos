//! Reminders: the agent schedules a message for later, and the server
//! posts it back into the conversation it was set from when it falls due.
//!
//! Rows live in their own SQLite file so the agent's tools can be built
//! before the server state exists.
//!
//! A one-shot reminder is delivered at least once: it is marked sent only
//! after Discord accepted it, and a failed post is retried with a backoff.
//!
//! A recurring reminder (`repeat`) fires every day, or on chosen weekdays,
//! at a local time on a fixed UTC offset. Each occurrence is claimed in the
//! store before it is delivered: the due time moves to the next occurrence
//! first, so a restart never fires the same occurrence twice. The price is
//! that an occurrence the process died on is not delivered again.
//!
//! With `run_as_turn` the text is not posted as it is: it runs as a chat
//! turn of the bot that owns the reminder, on behalf of the person who set
//! it, and the model's answer is posted. Such a turn is claimed first too.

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
CREATE TABLE IF NOT EXISTS reminder_fires (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    reminder_id INTEGER NOT NULL,
    at_ms INTEGER NOT NULL,
    ok INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS reminder_fires_at ON reminder_fires (at_ms);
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

/// Recurrence: the local minute of the day (`NULL` for a one-shot
/// reminder), the fixed offset of that local clock from UTC in minutes, and
/// the weekdays as a bit set (Monday is bit 0).
const ADD_REPEAT_MINUTE: &str = "ALTER TABLE reminders ADD COLUMN repeat_minute INTEGER";
const ADD_REPEAT_OFFSET: &str =
    "ALTER TABLE reminders ADD COLUMN repeat_offset_min INTEGER NOT NULL DEFAULT 0";
const ADD_REPEAT_DAYS: &str =
    "ALTER TABLE reminders ADD COLUMN repeat_days INTEGER NOT NULL DEFAULT 127";
/// The text runs as a chat turn instead of being posted as it is.
const ADD_RUN_AS_TURN: &str =
    "ALTER TABLE reminders ADD COLUMN run_as_turn INTEGER NOT NULL DEFAULT 0";
/// The Discord server the reminder was set in; empty for a direct message.
/// A turn needs it to find the same conversation again.
const ADD_GUILD: &str = "ALTER TABLE reminders ADD COLUMN guild TEXT NOT NULL DEFAULT ''";

/// Failed deliveries after which a one-shot reminder is `dead`. With the
/// backoff below that is about 3.4 hours of trying. A recurring reminder
/// that fails this many occurrences in a row is `paused`.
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
/// How long the record of fired reminders is kept (the daily digest reads
/// one day of it).
const FIRES_RETENTION_MS: i64 = 90 * DAY_MS;

const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;
/// Weekday names of the `weekdays` input, Monday first (bit 0).
const DAY_NAMES: [&str; 7] = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"];
/// The weekday bit set of a reminder that fires every day.
pub const EVERY_DAY: u8 = 0b111_1111;

/// When a recurring reminder fires: a local time of day on a fixed UTC
/// offset, on some or all weekdays. There is no time zone database in this
/// workspace, so daylight saving time is not followed: the offset stays
/// what it was when the reminder was set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recurrence {
    /// Minutes since local midnight, 0 to 1439.
    minute: u16,
    /// Minutes the local clock is ahead of UTC, -840 to 840.
    offset_min: i32,
    /// Weekdays it fires on; Monday is bit 0. Never empty.
    days: u8,
}

impl Recurrence {
    /// `None` when the time is not on the clock, the offset is beyond 14
    /// hours, or no weekday is chosen.
    pub fn new(minute: u16, offset_min: i32, days: u8) -> Option<Self> {
        (minute < 24 * 60 && offset_min.abs() <= 14 * 60 && days != 0 && days <= EVERY_DAY)
            .then_some(Self {
                minute,
                offset_min,
                days,
            })
    }

    /// The first occurrence strictly after `now_ms`. With at least one
    /// weekday chosen it is never more than seven days ahead.
    pub fn next_after(&self, now_ms: i64) -> i64 {
        let offset = i64::from(self.offset_min) * MINUTE_MS;
        let today = (now_ms + offset).div_euclid(DAY_MS);
        for ahead in 0..=7 {
            let day = today + ahead;
            // 1970-01-01 was a Thursday, and Monday is bit 0.
            let weekday = (day + 3).rem_euclid(7);
            let at = day * DAY_MS + i64::from(self.minute) * MINUTE_MS - offset;
            if self.days & (1 << weekday) != 0 && at > now_ms {
                return at;
            }
        }
        // Not reached: the same weekday comes round within eight days.
        now_ms + 7 * DAY_MS
    }

    /// For example `every day at 08:00 (UTC+07:00)` or
    /// `every mon, tue at 08:00 (UTC+07:00)`.
    pub fn describe(&self) -> String {
        let days = if self.days == EVERY_DAY {
            "day".to_owned()
        } else {
            DAY_NAMES
                .iter()
                .enumerate()
                .filter(|(bit, _)| self.days & (1 << bit) != 0)
                .map(|(_, name)| *name)
                .collect::<Vec<_>>()
                .join(", ")
        };
        let sign = if self.offset_min < 0 { '-' } else { '+' };
        let offset = self.offset_min.abs();
        format!(
            "every {days} at {:02}:{:02} (UTC{sign}{:02}:{:02})",
            self.minute / 60,
            self.minute % 60,
            offset / 60,
            offset % 60
        )
    }
}

/// One stored reminder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reminder {
    pub id: i64,
    pub user_id: String,
    /// Application id of the bot that set it; empty for the main bot.
    pub bot: String,
    pub conversation: String,
    pub text: String,
    /// When it fires next.
    pub due_ms: i64,
    /// The Discord server it was set in; empty for a direct message.
    pub guild: String,
    /// `None` for a one-shot reminder.
    pub repeat: Option<Recurrence>,
    /// The text runs as a chat turn and the answer is posted.
    pub run_as_turn: bool,
    /// A recurring reminder that failed [`MAX_ATTEMPTS`] times in a row.
    /// It no longer fires.
    pub paused: bool,
}

/// What a new reminder carries.
#[derive(Debug, Clone)]
pub struct NewReminder<'a> {
    pub user_id: &'a str,
    pub bot: &'a str,
    pub conversation: &'a str,
    pub guild: &'a str,
    pub text: &'a str,
    /// The first time it fires.
    pub due_ms: i64,
    pub repeat: Option<Recurrence>,
    pub run_as_turn: bool,
}

/// Reminders of one day for the owner digest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReminderCounts {
    /// Deliveries in the day that succeeded.
    pub fired: u64,
    /// Deliveries in the day that failed.
    pub failed: u64,
    /// Reminders waiting to fire now.
    pub pending: u64,
    /// Recurring reminders paused after repeated failures, now.
    pub paused: u64,
}

/// Reminder column list, a macro so queries stay `&'static str`.
macro_rules! reminder_columns {
    () => {
        "id, user_id, bot, conversation, text, due_ms, guild, repeat_minute, \
         repeat_offset_min, repeat_days, run_as_turn, state"
    };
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
        for statement in [
            ADD_BOT,
            ADD_ATTEMPTS,
            ADD_NEXT_MS,
            ADD_REPEAT_MINUTE,
            ADD_REPEAT_OFFSET,
            ADD_REPEAT_DAYS,
            ADD_RUN_AS_TURN,
            ADD_GUILD,
        ] {
            add_column(&pool, statement).await?;
        }
        sqlx::query("DELETE FROM reminder_fires WHERE at_ms < ?")
            .bind(now_ms() - FIRES_RETENTION_MS)
            .execute(&pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Self { pool })
    }

    /// Adds a one-shot reminder that is posted as it is.
    pub async fn add(
        &self,
        user_id: &str,
        bot: &str,
        conversation: &str,
        text: &str,
        due_ms: i64,
    ) -> Result<i64, String> {
        self.add_reminder(&NewReminder {
            user_id,
            bot,
            conversation,
            guild: "",
            text,
            due_ms,
            repeat: None,
            run_as_turn: false,
        })
        .await
    }

    pub async fn add_reminder(&self, new: &NewReminder<'_>) -> Result<i64, String> {
        let open: (i64,) = sqlx::query_as(
            "SELECT COUNT(*) FROM reminders WHERE user_id = ? AND state = 'pending'",
        )
        .bind(new.user_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if open.0 >= MAX_OPEN_PER_USER {
            return Err(format!(
                "you already have {MAX_OPEN_PER_USER} open reminders; cancel some first"
            ));
        }
        let row: (i64,) = sqlx::query_as(
            "INSERT INTO reminders (user_id, bot, conversation, guild, text, due_ms, state, \
             created_ms, repeat_minute, repeat_offset_min, repeat_days, run_as_turn) \
             VALUES (?, ?, ?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?) RETURNING id",
        )
        .bind(new.user_id)
        .bind(new.bot)
        .bind(new.conversation)
        .bind(new.guild)
        .bind(new.text)
        .bind(new.due_ms)
        .bind(now_ms())
        .bind(new.repeat.map(|rule| i64::from(rule.minute)))
        .bind(new.repeat.map_or(0, |rule| i64::from(rule.offset_min)))
        .bind(
            new.repeat
                .map_or(i64::from(EVERY_DAY), |rule| i64::from(rule.days)),
        )
        .bind(new.run_as_turn)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.0)
    }

    /// A user's open reminders, soonest first: the pending ones and the
    /// recurring ones that were paused.
    pub async fn pending_for(&self, user_id: &str) -> Result<Vec<Reminder>, String> {
        let rows: Vec<Row> = sqlx::query_as(concat!(
            "SELECT ",
            reminder_columns!(),
            " FROM reminders WHERE user_id = ? AND state IN ('pending', 'paused') ORDER BY due_ms"
        ))
        .bind(user_id)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(Reminder::from_row).collect())
    }

    /// One reminder in any state.
    pub async fn get(&self, id: i64) -> Result<Option<Reminder>, String> {
        let row: Option<Row> = sqlx::query_as(concat!(
            "SELECT ",
            reminder_columns!(),
            " FROM reminders WHERE id = ?"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(row.map(Reminder::from_row))
    }

    /// Every pending reminder due at or before `now_ms`.
    pub async fn due(&self, now_ms: i64) -> Result<Vec<Reminder>, String> {
        let rows: Vec<Row> = sqlx::query_as(concat!(
            "SELECT ",
            reminder_columns!(),
            " FROM reminders WHERE state = 'pending' AND due_ms <= ? AND next_ms <= ? \
             ORDER BY due_ms LIMIT 50"
        ))
        .bind(now_ms)
        .bind(now_ms)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows.into_iter().map(Reminder::from_row).collect())
    }

    /// Cancels one of the user's own open reminders (pending or paused).
    pub async fn cancel(&self, user_id: &str, id: i64) -> Result<bool, String> {
        let done = sqlx::query(
            "UPDATE reminders SET state = 'cancelled' \
             WHERE id = ? AND user_id = ? AND state IN ('pending', 'paused')",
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

    /// Claims the occurrence of a recurring reminder that was due at
    /// `seen_due_ms` by moving its due time to `next_due_ms`. `true` for
    /// the one caller that moved it: whoever claims delivers, and nobody
    /// delivers that occurrence again, also not after a restart.
    pub async fn claim_occurrence(
        &self,
        id: i64,
        seen_due_ms: i64,
        next_due_ms: i64,
    ) -> Result<bool, String> {
        let done = sqlx::query(
            "UPDATE reminders SET due_ms = ? \
             WHERE id = ? AND state = 'pending' AND due_ms = ? AND repeat_minute IS NOT NULL",
        )
        .bind(next_due_ms)
        .bind(id)
        .bind(seen_due_ms)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(done.rows_affected() == 1)
    }

    /// Claims a one-shot reminder that runs as a turn: it is `sent` before
    /// the turn starts, so a restart does not run the turn a second time.
    pub async fn claim_once(&self, id: i64) -> Result<bool, String> {
        let done = sqlx::query(
            "UPDATE reminders SET state = 'sent' \
             WHERE id = ? AND state = 'pending' AND repeat_minute IS NULL",
        )
        .bind(id)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(done.rows_affected() == 1)
    }

    /// A claimed one-shot turn that did not run to an answer.
    pub async fn mark_dead(&self, id: i64) -> Result<(), String> {
        sqlx::query("UPDATE reminders SET state = 'dead' WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// An occurrence of a recurring reminder was delivered: the count of
    /// failures in a row starts again.
    pub async fn occurrence_delivered(&self, id: i64) -> Result<(), String> {
        sqlx::query("UPDATE reminders SET attempts = 0 WHERE id = ?")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// An occurrence of a recurring reminder failed. After
    /// [`MAX_ATTEMPTS`] failures in a row the reminder is `paused`.
    /// Returns whether this failure paused it.
    pub async fn occurrence_failed(&self, id: i64) -> Result<bool, String> {
        let attempts: i64 = sqlx::query_scalar(
            "UPDATE reminders SET attempts = attempts + 1 WHERE id = ? RETURNING attempts",
        )
        .bind(id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        if attempts < MAX_ATTEMPTS {
            return Ok(false);
        }
        let done =
            sqlx::query("UPDATE reminders SET state = 'paused' WHERE id = ? AND state = 'pending'")
                .bind(id)
                .execute(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        Ok(done.rows_affected() == 1)
    }

    /// Records the outcome of one delivery, for the owner digest.
    pub async fn record_fire(&self, id: i64, at_ms: i64, ok: bool) -> Result<(), String> {
        sqlx::query("INSERT INTO reminder_fires (reminder_id, at_ms, ok) VALUES (?, ?, ?)")
            .bind(id)
            .bind(at_ms)
            .bind(ok)
            .execute(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Deliveries in `[from_ms, to_ms)` and the reminders open now.
    pub async fn counts(&self, from_ms: i64, to_ms: i64) -> Result<ReminderCounts, String> {
        let (fired, failed): (Option<i64>, Option<i64>) = sqlx::query_as(
            "SELECT SUM(ok = 1), SUM(ok = 0) FROM reminder_fires WHERE at_ms >= ? AND at_ms < ?",
        )
        .bind(from_ms)
        .bind(to_ms)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let (pending, paused): (Option<i64>, Option<i64>) =
            sqlx::query_as("SELECT SUM(state = 'pending'), SUM(state = 'paused') FROM reminders")
                .fetch_one(&self.pool)
                .await
                .map_err(|e| e.to_string())?;
        let count = |value: Option<i64>| value.unwrap_or(0).max(0) as u64;
        Ok(ReminderCounts {
            fired: count(fired),
            failed: count(failed),
            pending: count(pending),
            paused: count(paused),
        })
    }
}

type Row = (
    i64,
    String,
    String,
    String,
    String,
    i64,
    String,
    Option<i64>,
    i64,
    i64,
    bool,
    String,
);

impl Reminder {
    fn from_row(
        (
            id,
            user_id,
            bot,
            conversation,
            text,
            due_ms,
            guild,
            repeat_minute,
            repeat_offset_min,
            repeat_days,
            run_as_turn,
            state,
        ): Row,
    ) -> Self {
        // A row that does not describe a valid rule fires once, like a
        // one-shot reminder, instead of never.
        let repeat = repeat_minute.and_then(|minute| {
            Recurrence::new(
                u16::try_from(minute).ok()?,
                i32::try_from(repeat_offset_min).ok()?,
                u8::try_from(repeat_days).ok()?,
            )
        });
        Self {
            id,
            user_id,
            bot,
            conversation,
            text,
            due_ms,
            guild,
            repeat,
            run_as_turn,
            paused: state == "paused",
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
                "give exactly one of `at`, `in_minutes` or `repeat`".into(),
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

/// `HH:MM` (00:00 to 23:59) as minutes since midnight.
fn parse_clock(raw: &str) -> Option<u16> {
    let (hours, minutes) = raw.split_once(':')?;
    if hours.len() != 2 || minutes.len() != 2 {
        return None;
    }
    let hours: u16 = hours.parse().ok().filter(|h| *h < 24)?;
    let minutes: u16 = minutes.parse().ok().filter(|m| *m < 60)?;
    Some(hours * 60 + minutes)
}

/// `+HH:MM` or `-HH:MM` as signed minutes.
fn parse_utc_offset(raw: &str) -> Option<i32> {
    let sign = match raw.chars().next()? {
        '+' => 1,
        '-' => -1,
        _ => return None,
    };
    Some(sign * i32::from(parse_clock(&raw[1..])?))
}

/// The recurrence rule of a `repeat` input, `None` when the input has none.
fn recurrence_from(input: &Value) -> Result<Option<Recurrence>, ToolError> {
    let Some(repeat) = input.get("repeat").filter(|repeat| !repeat.is_null()) else {
        return Ok(None);
    };
    let invalid = |message: &str| ToolError::InvalidInput(message.to_owned());
    let minute = repeat
        .get("time")
        .and_then(Value::as_str)
        .and_then(parse_clock)
        .ok_or_else(|| invalid("`repeat.time` must be a 24-hour local time like 08:00"))?;
    let offset = repeat
        .get("utc_offset")
        .and_then(Value::as_str)
        .and_then(parse_utc_offset)
        .ok_or_else(|| {
            invalid("`repeat.utc_offset` must be the person's UTC offset like +07:00 or -05:30")
        })?;
    let days = match repeat.get("weekdays").filter(|days| !days.is_null()) {
        None => EVERY_DAY,
        Some(days) => {
            let names = days
                .as_array()
                .filter(|names| !names.is_empty())
                .ok_or_else(|| {
                    invalid("`repeat.weekdays` must be a list like [\"mon\", \"fri\"]")
                })?;
            let mut bits = 0u8;
            for name in names {
                let bit = name
                    .as_str()
                    .map(str::to_ascii_lowercase)
                    .and_then(|name| DAY_NAMES.iter().position(|day| *day == name))
                    .ok_or_else(|| {
                        invalid("`repeat.weekdays` takes mon, tue, wed, thu, fri, sat and sun")
                    })?;
                bits |= 1 << bit;
            }
            bits
        }
    };
    Recurrence::new(minute, offset, days)
        .map(Some)
        .ok_or_else(|| invalid("`repeat.utc_offset` must be within 14 hours of UTC"))
}

/// Who and where a reminder belongs to: only chat turns carry both.
struct ChatCaller {
    user: String,
    /// The installation the turn came through.
    bot: String,
    conversation: String,
    /// Empty for a direct message.
    guild: String,
}

fn chat_caller(ctx: &ToolContext) -> Result<ChatCaller, ToolError> {
    let caller = ctx.caller.as_ref();
    match (
        caller.and_then(|c| c.user_id.clone()),
        caller.and_then(|c| c.conversation.clone()),
    ) {
        (Some(user), Some(conversation)) => Ok(ChatCaller {
            user,
            bot: caller
                .map(|c| c.installation_id.clone())
                .unwrap_or_default(),
            conversation,
            guild: caller.and_then(|c| c.guild_id.clone()).unwrap_or_default(),
        }),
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
                    "text": { "type": "string", "description": "What to remind them of, written to be read later. With `run_as_turn`, the instruction you will carry out when it fires." },
                    "at": { "type": "string", "description": "When, as RFC 3339 with an offset, e.g. 2026-11-12T09:00:00+07:00." },
                    "in_minutes": { "type": "number", "description": "Or: how many minutes from now." },
                    "repeat": {
                        "type": "object",
                        "description": "Or: fire repeatedly at a local time of day.",
                        "properties": {
                            "time": { "type": "string", "description": "Local time, 24-hour HH:MM, e.g. 08:00." },
                            "utc_offset": { "type": "string", "description": "The person's UTC offset, e.g. +07:00. It is fixed: daylight saving time is not followed." },
                            "weekdays": {
                                "type": "array",
                                "items": { "type": "string", "enum": DAY_NAMES },
                                "description": "Only on these days. Leave out for every day."
                            }
                        },
                        "required": ["time", "utc_offset"],
                        "additionalProperties": false
                    },
                    "run_as_turn": { "type": "boolean", "description": "When it fires, run `text` as a request to you and post your answer, instead of posting `text` as it is. Use it for a brief or a check that needs your tools or memory at that time." }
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
         person's offset), `in_minutes`, or `repeat` (a local time of day with the person's \
         UTC offset, every day or on some weekdays) for a recurring reminder. Set \
         `run_as_turn` when the reminder should make you do something at that time and post \
         the result, for example a morning brief. The result states the current time in \
         UTC, so call reminder_list first if you need the time to work out `at`."
    }
    fn input_schema(&self) -> &Value {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let caller = chat_caller(ctx)?;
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
        let repeat = recurrence_from(input)?;
        let due = match repeat {
            Some(_) if input.get("at").is_some() || input.get("in_minutes").is_some() => {
                return Err(ToolError::InvalidInput(
                    "give exactly one of `at`, `in_minutes` or `repeat`".into(),
                ));
            }
            Some(rule) => rule.next_after(now),
            None => due_from(input, now)?,
        };
        let run_as_turn = input
            .get("run_as_turn")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let id = self
            .store
            .add_reminder(&NewReminder {
                user_id: &caller.user,
                bot: &caller.bot,
                conversation: &caller.conversation,
                guild: &caller.guild,
                text,
                due_ms: due,
                repeat,
                run_as_turn,
            })
            .await
            .map_err(ToolError::Execution)?;
        Ok(ToolOutput::text(match repeat {
            Some(rule) => format!(
                "Reminder {id} set {}, first at {} (now is {}).",
                rule.describe(),
                rfc3339(due),
                rfc3339(now)
            ),
            None => format!(
                "Reminder {id} set for {} (now is {}).",
                rfc3339(due),
                rfc3339(now)
            ),
        }))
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
        "Lists the person's pending reminders with their ids, also the recurring ones and \
         those paused after repeated failures, and the current time in UTC."
    }
    fn input_schema(&self) -> &Value {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    fn repeatable(&self) -> bool {
        true
    }
    async fn execute(&self, _input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let caller = chat_caller(ctx)?;
        let pending = self
            .store
            .pending_for(&caller.user)
            .await
            .map_err(ToolError::Execution)?;
        let mut out = format!("Now: {}\n", rfc3339(now_ms()));
        if pending.is_empty() {
            out.push_str("No pending reminders.");
        }
        for reminder in pending {
            out.push_str(&list_line(&reminder));
            out.push('\n');
        }
        Ok(ToolOutput::text(out))
    }
}

/// One line of `reminder_list`.
fn list_line(reminder: &Reminder) -> String {
    let mut when = match (&reminder.repeat, reminder.paused) {
        (Some(rule), true) => format!("{}, PAUSED after repeated failures", rule.describe()),
        (Some(rule), false) => format!("{}, next {}", rule.describe(), rfc3339(reminder.due_ms)),
        (None, _) => rfc3339(reminder.due_ms),
    };
    if reminder.run_as_turn {
        when.push_str(", runs as a turn");
    }
    format!("{}: {when}: {}", reminder.id, reminder.text)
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
        "Cancels one of the person's pending, recurring or paused reminders by id."
    }
    fn input_schema(&self) -> &Value {
        &self.schema
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let caller = chat_caller(ctx)?;
        let id = input
            .get("id")
            .and_then(Value::as_i64)
            .ok_or_else(|| ToolError::InvalidInput("`id` must be an integer".into()))?;
        let cancelled = self
            .store
            .cancel(&caller.user, id)
            .await
            .map_err(ToolError::Execution)?;
        Ok(ToolOutput::text(if cancelled {
            format!("Reminder {id} cancelled.")
        } else {
            format!("No pending reminder {id} of yours.")
        }))
    }
}

/// How a due reminder reaches its conversation.
#[async_trait]
pub trait Delivery: Send + Sync + 'static {
    /// Posts one message through `bot` into `conversation`. `true` when
    /// the platform accepted it.
    async fn post(&self, bot: &str, conversation: &str, payload: Value) -> bool;

    /// Runs the reminder's text as a chat turn of the bot that owns it, on
    /// behalf of the person who set it, and posts the answer in the
    /// reminder's conversation.
    async fn turn(&self, reminder: &Reminder) -> TurnOutcome;
}

/// How the turn of a reminder ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutcome {
    Answered,
    Failed,
    /// The server stops, and the turn goes on in the next process, which
    /// records the outcome ([`settle_resumed`]).
    GoesOn,
}

/// The message a plain reminder is posted as.
fn reminder_payload(reminder: &Reminder) -> Value {
    json!({
        "content": format!("⏰ <@{}> {}", reminder.user_id, reminder.text),
        "allowed_mentions": { "users": [reminder.user_id] },
    })
}

/// Delivers every reminder due at `now_ms`. Plain posts are sent before
/// this returns. Turns run in tasks of their own, because a turn can wait
/// minutes on the model or on a permission card and must not hold up the
/// reminders behind it; their handles are returned (tests await them).
pub async fn tick(
    store: &Arc<ReminderStore>,
    delivery: &Arc<dyn Delivery>,
    now_ms: i64,
) -> Vec<tokio::task::JoinHandle<()>> {
    let due = match store.due(now_ms).await {
        Ok(due) => due,
        Err(error) => {
            tracing::warn!(%error, "reminder scan failed");
            return Vec::new();
        }
    };
    let mut turns = Vec::new();
    for reminder in due {
        if reminder.repeat.is_none() && !reminder.run_as_turn {
            deliver_once(store, delivery, &reminder, now_ms).await;
            continue;
        }
        // Claimed before it is delivered: see the module documentation.
        let claimed = match reminder.repeat {
            Some(rule) => {
                store
                    .claim_occurrence(reminder.id, reminder.due_ms, rule.next_after(now_ms))
                    .await
            }
            None => store.claim_once(reminder.id).await,
        };
        match claimed {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                tracing::warn!(%error, id = reminder.id, "reminder could not be claimed");
                continue;
            }
        }
        if reminder.run_as_turn {
            let (store, delivery) = (store.clone(), delivery.clone());
            turns.push(tokio::spawn(async move {
                let ok = match delivery.turn(&reminder).await {
                    TurnOutcome::Answered => true,
                    TurnOutcome::Failed => false,
                    TurnOutcome::GoesOn => return,
                };
                settle_claimed(&store, &delivery, &reminder, ok, now_ms).await;
            }));
        } else {
            let ok = delivery
                .post(
                    &reminder.bot,
                    &reminder.conversation,
                    reminder_payload(&reminder),
                )
                .await;
            settle_claimed(store, delivery, &reminder, ok, now_ms).await;
        }
    }
    turns
}

/// A one-shot reminder that is posted as it is: marked sent only after the
/// platform accepted it, retried with a backoff otherwise.
async fn deliver_once(
    store: &ReminderStore,
    delivery: &Arc<dyn Delivery>,
    reminder: &Reminder,
    now_ms: i64,
) {
    let ok = delivery
        .post(
            &reminder.bot,
            &reminder.conversation,
            reminder_payload(reminder),
        )
        .await;
    record_fire(store, reminder.id, now_ms, ok).await;
    if ok {
        if let Err(error) = store.mark_sent(reminder.id).await {
            tracing::warn!(%error, id = reminder.id, "reminder sent but not marked");
        }
        return;
    }
    match store.mark_failed(reminder.id, now_ms).await {
        Ok(true) => tracing::error!(
            id = reminder.id,
            "reminder could not be delivered and was given up"
        ),
        Ok(false) => tracing::warn!(id = reminder.id, "reminder delivery failed; retrying later"),
        Err(error) => tracing::warn!(%error, id = reminder.id, "reminder failure not recorded"),
    }
}

/// Records how a reminder's turn went that an earlier process started.
pub async fn settle_resumed(
    store: &ReminderStore,
    delivery: Arc<dyn Delivery>,
    id: i64,
    answered: bool,
) {
    match store.get(id).await {
        Ok(Some(reminder)) => {
            settle_claimed(store, &delivery, &reminder, answered, now_ms()).await;
        }
        Ok(None) => tracing::warn!(id, "the reminder of a resumed turn is gone"),
        Err(error) => tracing::warn!(%error, id, "reminder outcome not recorded"),
    }
}

/// Records how a claimed delivery went. A recurring reminder that failed
/// [`MAX_ATTEMPTS`] occurrences in a row is paused and its owner told once.
async fn settle_claimed(
    store: &ReminderStore,
    delivery: &Arc<dyn Delivery>,
    reminder: &Reminder,
    ok: bool,
    now_ms: i64,
) {
    record_fire(store, reminder.id, now_ms, ok).await;
    let id = reminder.id;
    let recorded = match (reminder.repeat.is_some(), ok) {
        (true, true) => store.occurrence_delivered(id).await.map(|()| false),
        (true, false) => store.occurrence_failed(id).await,
        (false, true) => Ok(false),
        (false, false) => store.mark_dead(id).await.map(|()| false),
    };
    let paused = recorded.unwrap_or_else(|error| {
        tracing::warn!(%error, id, "reminder outcome not recorded");
        false
    });
    if !ok {
        tracing::warn!(id, paused, "reminder delivery failed");
    }
    if paused {
        let text: String = reminder.text.chars().take(200).collect();
        let payload = json!({
            "content": format!(
                "⏸️ <@{}> Your recurring reminder {id} failed {MAX_ATTEMPTS} times in a row \
                 and is paused: {text}\nAsk me to cancel it or to set it again.",
                reminder.user_id
            ),
            "allowed_mentions": { "users": [reminder.user_id] },
        });
        if !delivery
            .post(&reminder.bot, &reminder.conversation, payload)
            .await
        {
            tracing::error!(
                id,
                "the owner could not be told that the reminder is paused"
            );
        }
    }
}

async fn record_fire(store: &ReminderStore, id: i64, at_ms: i64, ok: bool) {
    if let Err(error) = store.record_fire(id, at_ms, ok).await {
        tracing::warn!(%error, id, "reminder delivery not recorded");
    }
}

/// Delivers due reminders until shutdown.
pub async fn run_dispatcher(
    store: Arc<ReminderStore>,
    shutdown: tokio_util::sync::CancellationToken,
    delivery: Arc<dyn Delivery>,
) {
    loop {
        // Turn tasks are left to run: they settle their own outcome.
        drop(tick(&store, &delivery, now_ms()).await);
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    use proptest::prelude::*;

    use super::*;

    /// 2026-03-02T00:00:00Z, a Monday.
    const MONDAY: i64 = 1_772_409_600_000;
    const HOUR_MS: i64 = 60 * MINUTE_MS;

    fn rule(time: &str, offset: &str, days: u8) -> Recurrence {
        Recurrence::new(
            parse_clock(time).expect("time"),
            parse_utc_offset(offset).expect("offset"),
            days,
        )
        .expect("rule")
    }

    /// Records deliveries instead of calling Discord; `ok` is what each
    /// delivery reports.
    struct FakeDelivery {
        ok: AtomicBool,
        posts: Mutex<Vec<String>>,
        turns: Mutex<Vec<i64>>,
    }

    impl FakeDelivery {
        fn new(ok: bool) -> Arc<Self> {
            Arc::new(Self {
                ok: AtomicBool::new(ok),
                posts: Mutex::new(Vec::new()),
                turns: Mutex::new(Vec::new()),
            })
        }

        fn posts(&self) -> Vec<String> {
            self.posts.lock().expect("posts").clone()
        }

        fn turns(&self) -> Vec<i64> {
            self.turns.lock().expect("turns").clone()
        }
    }

    #[async_trait]
    impl Delivery for FakeDelivery {
        async fn post(&self, _bot: &str, _conversation: &str, payload: Value) -> bool {
            // The pause notice is always accepted, so a test sees it.
            let text = payload["content"].as_str().unwrap_or_default().to_owned();
            let notice = text.starts_with("⏸️");
            self.posts.lock().expect("posts").push(text);
            notice || self.ok.load(Ordering::SeqCst)
        }

        async fn turn(&self, reminder: &Reminder) -> TurnOutcome {
            self.turns.lock().expect("turns").push(reminder.id);
            if self.ok.load(Ordering::SeqCst) {
                TurnOutcome::Answered
            } else {
                TurnOutcome::Failed
            }
        }
    }

    /// One tick at `now`, with every turn it started run to its end.
    async fn run_tick(store: &Arc<ReminderStore>, delivery: &Arc<FakeDelivery>, now: i64) {
        let delivery: Arc<dyn Delivery> = delivery.clone();
        for turn in tick(store, &delivery, now).await {
            turn.await.expect("turn task");
        }
    }

    async fn open(dir: &tempfile::TempDir) -> Arc<ReminderStore> {
        Arc::new(
            ReminderStore::open(&dir.path().join("r.sqlite3"))
                .await
                .expect("store"),
        )
    }

    async fn add_recurring(
        store: &ReminderStore,
        rule: Recurrence,
        now: i64,
        run_as_turn: bool,
    ) -> i64 {
        store
            .add_reminder(&NewReminder {
                user_id: "u1",
                bot: "",
                conversation: "chan",
                guild: "",
                text: "give me my brief",
                due_ms: rule.next_after(now),
                repeat: Some(rule),
                run_as_turn,
            })
            .await
            .expect("add")
    }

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

    #[test]
    fn the_next_occurrence_follows_the_local_clock_of_the_offset() {
        // 08:00 at UTC+07:00 is 01:00 UTC.
        let daily = rule("08:00", "+07:00", EVERY_DAY);
        assert_eq!(rfc3339(daily.next_after(MONDAY)), "2026-03-02T01:00:00Z");
        // At the very time it fires, the next one is a day later.
        assert_eq!(
            rfc3339(daily.next_after(MONDAY + HOUR_MS)),
            "2026-03-03T01:00:00Z"
        );
        // 01:00 at UTC+13:00 falls on the previous UTC day.
        let east = rule("01:00", "+13:00", EVERY_DAY);
        assert_eq!(rfc3339(east.next_after(MONDAY)), "2026-03-02T12:00:00Z");
        // 22:00 at UTC-05:30 falls on the next UTC day.
        let west = rule("22:00", "-05:30", EVERY_DAY);
        assert_eq!(rfc3339(west.next_after(MONDAY)), "2026-03-02T03:30:00Z");
        assert_eq!(
            rfc3339(west.next_after(MONDAY + 4 * HOUR_MS)),
            "2026-03-03T03:30:00Z"
        );
        // Across a month end and a leap day: 2028-02-28 23:30 UTC.
        let late = chrono::DateTime::parse_from_rfc3339("2028-02-28T23:30:00Z")
            .expect("time")
            .timestamp_millis();
        let midnight = rule("00:15", "+00:00", EVERY_DAY);
        assert_eq!(rfc3339(midnight.next_after(late)), "2028-02-29T00:15:00Z");
        assert_eq!(
            rfc3339(midnight.next_after(late + DAY_MS)),
            "2028-03-01T00:15:00Z"
        );
    }

    #[test]
    fn weekdays_are_those_of_the_local_date() {
        let weekdays = 0b001_1111; // mon to fri
        let brief = rule("08:00", "+07:00", weekdays);
        // Friday 2026-03-06 08:00 local has passed: the next is Monday.
        let friday_noon_utc = MONDAY + 4 * DAY_MS + 12 * HOUR_MS;
        assert_eq!(
            rfc3339(brief.next_after(friday_noon_utc)),
            "2026-03-09T01:00:00Z"
        );
        // Sunday 23:30 UTC is already Monday 06:30 at UTC+07:00.
        let sunday_late_utc = MONDAY - 30 * MINUTE_MS;
        assert_eq!(
            rfc3339(brief.next_after(sunday_late_utc)),
            "2026-03-02T01:00:00Z"
        );
        // Only Sundays, asked on a Sunday after the time: a week later.
        let sunday = rule("09:00", "+00:00", 0b100_0000);
        let sunday_ten = MONDAY - DAY_MS + 10 * HOUR_MS;
        assert_eq!(
            rfc3339(sunday.next_after(sunday_ten)),
            "2026-03-08T09:00:00Z"
        );
        assert_eq!(
            brief.describe(),
            "every mon, tue, wed, thu, fri at 08:00 (UTC+07:00)"
        );
        assert_eq!(
            rule("22:00", "-05:30", EVERY_DAY).describe(),
            "every day at 22:00 (UTC-05:30)"
        );
    }

    #[test]
    fn a_fixed_offset_does_not_follow_daylight_saving_time() {
        // Europe moves its clocks on 2026-03-29. A rule set at +01:00 keeps
        // firing at 07:00 UTC, which is 09:00 local after the change.
        let before = chrono::DateTime::parse_from_rfc3339("2026-03-28T12:00:00Z")
            .expect("time")
            .timestamp_millis();
        let morning = rule("08:00", "+01:00", EVERY_DAY);
        let first = morning.next_after(before);
        assert_eq!(rfc3339(first), "2026-03-29T07:00:00Z");
        assert_eq!(rfc3339(morning.next_after(first)), "2026-03-30T07:00:00Z");
    }

    proptest! {
        #[test]
        fn the_next_occurrence_is_after_now_at_the_local_time_within_a_week(
            now in 0i64..4_102_444_800_000, // to 2100
            minute in 0u16..1440,
            offset in -840i32..=840,
            days in 1u8..=EVERY_DAY,
        ) {
            let rule = Recurrence::new(minute, offset, days).expect("rule");
            let next = rule.next_after(now);
            prop_assert!(next > now, "strictly after now");
            prop_assert!(next - now <= 7 * DAY_MS, "never more than 7 days ahead");
            let local = next + i64::from(offset) * MINUTE_MS;
            prop_assert_eq!(local.rem_euclid(DAY_MS), i64::from(minute) * MINUTE_MS);
            let weekday = (local.div_euclid(DAY_MS) + 3).rem_euclid(7);
            prop_assert!(days & (1 << weekday) != 0, "on a chosen weekday");
            // Nothing that matches lies between now and the answer.
            prop_assert_eq!(rule.next_after(next - 1), next);
        }
    }

    #[test]
    fn a_repeat_input_is_parsed_and_checked() {
        assert_eq!(recurrence_from(&json!({ "text": "x" })).unwrap(), None);
        assert_eq!(
            recurrence_from(&json!({ "repeat": { "time": "08:00", "utc_offset": "+07:00" } }))
                .unwrap(),
            Some(rule("08:00", "+07:00", EVERY_DAY))
        );
        assert_eq!(
            recurrence_from(&json!({ "repeat": {
                "time": "18:30", "utc_offset": "-05:00", "weekdays": ["Mon", "fri"]
            } }))
            .unwrap(),
            Some(rule("18:30", "-05:00", 0b001_0001))
        );
        for bad in [
            json!({ "time": "8:00", "utc_offset": "+07:00" }),
            json!({ "time": "24:00", "utc_offset": "+07:00" }),
            json!({ "time": "08:00" }),
            json!({ "time": "08:00", "utc_offset": "07:00" }),
            json!({ "time": "08:00", "utc_offset": "+15:00" }),
            json!({ "time": "08:00", "utc_offset": "+07:00", "weekdays": [] }),
            json!({ "time": "08:00", "utc_offset": "+07:00", "weekdays": ["funday"] }),
        ] {
            assert!(
                recurrence_from(&json!({ "repeat": bad })).is_err(),
                "accepted {bad}"
            );
        }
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

    #[tokio::test]
    async fn a_recurring_reminder_fires_once_per_occurrence_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir).await;
        let daily = rule("08:00", "+07:00", EVERY_DAY);
        let id = add_recurring(&store, daily, MONDAY, false).await;
        let delivery = FakeDelivery::new(true);

        run_tick(&store, &delivery, MONDAY + 30 * MINUTE_MS).await;
        assert!(delivery.posts().is_empty(), "not due yet");

        let fired_at = MONDAY + HOUR_MS + 5_000;
        run_tick(&store, &delivery, fired_at).await;
        assert_eq!(delivery.posts(), ["⏰ <@u1> give me my brief"]);
        run_tick(&store, &delivery, fired_at + 20_000).await;
        assert_eq!(delivery.posts().len(), 1, "the same occurrence fires once");

        // A restart at the same moment: the stored due time already moved.
        drop(store);
        let store = open(&dir).await;
        run_tick(&store, &delivery, fired_at + 40_000).await;
        assert_eq!(delivery.posts().len(), 1, "no second fire after a restart");
        let listed = store.pending_for("u1").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].repeat, Some(daily));
        assert_eq!(rfc3339(listed[0].due_ms), "2026-03-03T01:00:00Z");

        // Down over two occurrences: one fire when it is back, then the
        // next one on schedule.
        let back = MONDAY + 3 * DAY_MS + 5 * HOUR_MS;
        run_tick(&store, &delivery, back).await;
        run_tick(&store, &delivery, back + 20_000).await;
        assert_eq!(
            delivery.posts().len(),
            2,
            "missed occurrences are not replayed"
        );
        let listed = store.pending_for("u1").await.unwrap();
        assert_eq!(rfc3339(listed[0].due_ms), "2026-03-06T01:00:00Z");

        assert!(store.cancel("u1", id).await.unwrap());
        run_tick(&store, &delivery, back + 10 * DAY_MS).await;
        assert_eq!(delivery.posts().len(), 2, "a cancelled reminder is silent");
        assert!(store.pending_for("u1").await.unwrap().is_empty());
    }

    /// The process dies after the occurrence was claimed and before it was
    /// delivered: the restart must not fire it again.
    #[tokio::test]
    async fn a_claimed_occurrence_is_not_fired_again_after_a_crash() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir).await;
        let daily = rule("08:00", "+07:00", EVERY_DAY);
        let id = add_recurring(&store, daily, MONDAY, true).await;
        let now = MONDAY + HOUR_MS;
        let due = store.due(now).await.unwrap();
        assert_eq!(due.len(), 1);
        let next = daily.next_after(now);
        assert!(
            store
                .claim_occurrence(id, due[0].due_ms, next)
                .await
                .unwrap()
        );
        assert!(
            !store
                .claim_occurrence(id, due[0].due_ms, next)
                .await
                .unwrap(),
            "a second claim of the same occurrence loses"
        );

        drop(store);
        let store = open(&dir).await;
        let delivery = FakeDelivery::new(true);
        run_tick(&store, &delivery, now + 60_000).await;
        assert!(delivery.turns().is_empty() && delivery.posts().is_empty());
        run_tick(&store, &delivery, next).await;
        assert_eq!(delivery.turns(), [id], "the next occurrence runs as a turn");
        assert!(delivery.posts().is_empty(), "a turn is not also posted");
    }

    #[tokio::test]
    async fn a_recurring_reminder_is_paused_after_ten_failures_in_a_row_and_its_owner_told_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir).await;
        let daily = rule("08:00", "+00:00", EVERY_DAY);
        let id = add_recurring(&store, daily, MONDAY, true).await;
        let delivery = FakeDelivery::new(false);
        let at = |day: i64| MONDAY + day * DAY_MS + 8 * HOUR_MS;

        // Nine failures, then a success: the count starts again.
        for day in 0..9 {
            run_tick(&store, &delivery, at(day)).await;
        }
        delivery.ok.store(true, Ordering::SeqCst);
        run_tick(&store, &delivery, at(9)).await;
        delivery.ok.store(false, Ordering::SeqCst);
        for day in 10..19 {
            run_tick(&store, &delivery, at(day)).await;
        }
        assert_eq!(delivery.turns().len(), 19);
        assert!(delivery.posts().is_empty(), "nine in a row is not ten");
        assert!(!store.pending_for("u1").await.unwrap()[0].paused);

        run_tick(&store, &delivery, at(19)).await;
        let posts = delivery.posts();
        assert_eq!(posts.len(), 1, "{posts:?}");
        assert!(
            posts[0].contains(&format!("reminder {id} failed 10 times in a row"))
                && posts[0].contains("<@u1>")
                && posts[0].contains("give me my brief"),
            "{}",
            posts[0]
        );

        // Paused: it no longer fires, is still listed, and can be cancelled.
        for day in 20..25 {
            run_tick(&store, &delivery, at(day)).await;
        }
        assert_eq!(delivery.turns().len(), 20);
        assert_eq!(delivery.posts().len(), 1, "told once");
        let listed = store.pending_for("u1").await.unwrap();
        assert!(listed[0].paused);
        assert!(
            list_line(&listed[0]).contains("PAUSED"),
            "{}",
            list_line(&listed[0])
        );
        let counts = store.counts(at(0), at(0) + DAY_MS).await.unwrap();
        assert_eq!((counts.fired, counts.failed), (0, 1));
        assert_eq!((counts.pending, counts.paused), (0, 1));
        assert!(store.cancel("u1", id).await.unwrap());
        assert!(store.pending_for("u1").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_one_shot_turn_runs_once_and_a_failed_one_is_given_up() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir).await;
        let add = |text: &'static str, due_ms: i64| {
            let store = store.clone();
            async move {
                store
                    .add_reminder(&NewReminder {
                        user_id: "u1",
                        bot: "",
                        conversation: "chan",
                        guild: "g1",
                        text,
                        due_ms,
                        repeat: None,
                        run_as_turn: true,
                    })
                    .await
                    .expect("add")
            }
        };
        let first = add("check the build", 1_000).await;
        let delivery = FakeDelivery::new(true);
        run_tick(&store, &delivery, 2_000).await;
        run_tick(&store, &delivery, 3_000).await;
        assert_eq!(delivery.turns(), [first]);

        let second = add("check again", 4_000).await;
        delivery.ok.store(false, Ordering::SeqCst);
        run_tick(&store, &delivery, 5_000).await;
        run_tick(&store, &delivery, 5_000_000).await;
        assert_eq!(
            delivery.turns(),
            [first, second],
            "a failed turn is not retried"
        );
        assert!(store.pending_for("u1").await.unwrap().is_empty());
        let counts = store.counts(0, 10_000).await.unwrap();
        assert_eq!((counts.fired, counts.failed), (1, 1));
    }

    fn chat_context(user: &str) -> ToolContext {
        ToolContext {
            workspace: std::env::temp_dir(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            approval: None,
            caller: Some(agentos_core::tool::ToolCaller {
                installation_id: "zorp".into(),
                principal_id: "member".into(),
                guild_id: Some("g1".into()),
                user_id: Some(user.into()),
                conversation: Some("thread-1".into()),
            }),
            owner: false,
        }
    }

    #[tokio::test]
    async fn the_tools_set_list_and_cancel_a_recurring_turn() {
        let dir = tempfile::tempdir().unwrap();
        let store = open(&dir).await;
        let tools = reminder_tools(store.clone());
        let ctx = chat_context("u1");
        let set = tools[0]
            .execute(
                &json!({
                    "text": "give me my brief",
                    "repeat": { "time": "08:00", "utc_offset": "+07:00", "weekdays": ["mon", "tue", "wed", "thu", "fri"] },
                    "run_as_turn": true
                }),
                &ctx,
            )
            .await
            .expect("set");
        assert!(
            set.content
                .contains("every mon, tue, wed, thu, fri at 08:00 (UTC+07:00)"),
            "{}",
            set.content
        );
        let stored = store.pending_for("u1").await.unwrap();
        assert_eq!(stored.len(), 1);
        assert!(stored[0].run_as_turn && stored[0].repeat.is_some());
        assert_eq!(
            (
                stored[0].bot.as_str(),
                stored[0].guild.as_str(),
                stored[0].conversation.as_str()
            ),
            ("zorp", "g1", "thread-1")
        );

        let both = tools[0]
            .execute(
                &json!({
                    "text": "x", "in_minutes": 5,
                    "repeat": { "time": "08:00", "utc_offset": "+07:00" }
                }),
                &ctx,
            )
            .await;
        assert!(both.is_err(), "a time and a repeat together are refused");

        let listed = tools[1].execute(&json!({}), &ctx).await.expect("list");
        assert!(
            listed
                .content
                .contains("every mon, tue, wed, thu, fri at 08:00 (UTC+07:00), next ")
                && listed.content.contains("runs as a turn: give me my brief"),
            "{}",
            listed.content
        );
        let other = tools[1]
            .execute(&json!({}), &chat_context("u2"))
            .await
            .expect("list");
        assert!(other.content.contains("No pending reminders."));

        let id = stored[0].id;
        let cancelled = tools[2]
            .execute(&json!({ "id": id }), &ctx)
            .await
            .expect("cancel");
        assert_eq!(cancelled.content, format!("Reminder {id} cancelled."));
        assert!(store.pending_for("u1").await.unwrap().is_empty());
    }
}
