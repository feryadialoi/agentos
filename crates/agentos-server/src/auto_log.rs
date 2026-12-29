//! What auto mode decided, kept for 30 days, and the two texts made of it:
//! the latest decisions and the report of the trial run.
//!
//! It has tables of its own and not a place in [`crate::persist`], because the
//! CLI opens it too, and opening the execution store recovers turns that a
//! running server may be working on.

use std::fmt::Write as _;
use std::path::Path;
use std::str::FromStr as _;

use agentos::auto_mode::{Entry, Journal};
use sqlx::Row as _;
use sqlx::sqlite::{
    SqliteArguments, SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions,
    SqliteRow,
};

use crate::persist::now_ms;

const DAY_MS: u64 = 24 * 3600 * 1000;
/// Decisions older than this are deleted.
pub const KEEP_DAYS: u64 = 30;
/// The trial run is long enough after this many days and answered cards.
pub const TRIAL_DAYS: u64 = 7;
pub const TRIAL_CARDS: usize = 50;

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS auto_decisions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    execution_id TEXT NOT NULL,
    mode TEXT NOT NULL,
    tool TEXT NOT NULL,
    input TEXT NOT NULL,
    layer TEXT NOT NULL,
    would_run INTEGER NOT NULL,
    reason TEXT NOT NULL,
    approved INTEGER,
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_auto_decisions_created ON auto_decisions(created_ms);
CREATE TABLE IF NOT EXISTS auto_off (
    session_id TEXT PRIMARY KEY,
    created_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS auto_steers (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id TEXT NOT NULL,
    principal TEXT NOT NULL,
    text TEXT NOT NULL,
    created_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS ix_auto_steers_session ON auto_steers(session_id);
";

/// One stored decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    pub mode: String,
    pub tool: String,
    pub input: String,
    pub layer: String,
    pub would_run: bool,
    pub reason: String,
    /// The owner's answer; `None` without a card or without an answer.
    pub approved: Option<bool>,
    pub created_ms: i64,
}

impl sqlx::FromRow<'_, SqliteRow> for Decided {
    fn from_row(row: &SqliteRow) -> Result<Self, sqlx::Error> {
        Ok(Self {
            mode: row.try_get("mode")?,
            tool: row.try_get("tool")?,
            input: row.try_get("input")?,
            layer: row.try_get("layer")?,
            would_run: row.try_get("would_run")?,
            reason: row.try_get("reason")?,
            approved: row.try_get("approved")?,
            created_ms: row.try_get("created_ms")?,
        })
    }
}

pub struct AutoLog {
    pool: SqlitePool,
}

fn text(error: sqlx::Error) -> String {
    error.to_string()
}

impl AutoLog {
    /// Opens the log in the SQLite file `path`, which other stores may share.
    pub async fn open(path: &Path) -> Result<Self, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", path.display()))
            .map_err(text)?
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true)
            .busy_timeout(std::time::Duration::from_secs(5));
        let pool = SqlitePoolOptions::new().max_connections(2);
        Self::with_pool(pool.connect_with(options).await.map_err(text)?).await
    }

    pub async fn with_pool(pool: SqlitePool) -> Result<Self, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        sqlx::raw_sql(TABLES).execute(&pool).await.map_err(text)?;
        drop(_guard);
        Ok(Self { pool })
    }

    async fn write(
        &self,
        query: sqlx::query::Query<'_, sqlx::Sqlite, SqliteArguments>,
    ) -> Result<u64, String> {
        let _guard = agentos_session::sqlite::global_write_lock().lock().await;
        let done = query.execute(&self.pool).await.map_err(text)?;
        Ok(done.rows_affected())
    }

    /// Switches auto mode off, or on again, in one conversation.
    pub async fn set_off(&self, session: &str, off: bool) -> Result<(), String> {
        let query = if off {
            sqlx::query("INSERT OR REPLACE INTO auto_off (session_id, created_ms) VALUES (?, ?)")
                .bind(session)
                .bind(now_ms() as i64)
        } else {
            sqlx::query("DELETE FROM auto_off WHERE session_id = ?").bind(session)
        };
        self.write(query).await.map(drop)
    }

    /// Keeps messages the owner sent into a running turn. They are in no
    /// other table as the owner's own words.
    pub async fn keep_steers(&self, session: &str, principal: &str, texts: &[String]) {
        for steer in texts {
            let query = sqlx::query(
                "INSERT INTO auto_steers (session_id, principal, text, created_ms) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(session)
            .bind(principal)
            .bind(steer)
            .bind(now_ms() as i64);
            if let Err(error) = self.write(query).await {
                tracing::error!(%error, "keeping a message for the auto mode reviewer");
            }
        }
    }

    /// What `principal` said in the conversation, oldest first: the messages
    /// that started a turn and the ones sent into a running turn. Only for a
    /// file that also holds the execution store.
    pub async fn said(&self, session: &str, principal: &str) -> Result<Vec<String>, String> {
        sqlx::query_scalar(
            "SELECT text FROM ( \
                 SELECT input_text AS text, created_ms FROM executions \
                 WHERE session_id = ?1 AND principal = ?2 \
                 UNION ALL \
                 SELECT text, created_ms FROM auto_steers \
                 WHERE session_id = ?1 AND principal = ?2 \
                 ORDER BY created_ms DESC LIMIT 100 \
             ) ORDER BY created_ms ASC",
        )
        .bind(session)
        .bind(principal)
        .fetch_all(&self.pool)
        .await
        .map_err(text)
    }

    /// The newest decisions first; a negative limit means all.
    async fn newest(&self, limit: i64) -> Result<Vec<Decided>, String> {
        sqlx::query_as(
            "SELECT mode, tool, input, layer, would_run, reason, approved, created_ms \
             FROM auto_decisions ORDER BY id DESC LIMIT ?",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(text)
    }

    /// The latest `count` decisions, newest first.
    pub async fn latest(&self, count: u32) -> Result<Vec<Decided>, String> {
        self.newest(i64::from(count)).await
    }

    /// All decisions that are kept, oldest first.
    pub async fn all(&self) -> Result<Vec<Decided>, String> {
        let mut all = self.newest(-1).await?;
        all.reverse();
        Ok(all)
    }

    /// Deletes decisions older than [`KEEP_DAYS`].
    pub async fn prune(&self) -> Result<u64, String> {
        let oldest = now_ms().saturating_sub(KEEP_DAYS * DAY_MS);
        self.write(
            sqlx::query("DELETE FROM auto_decisions WHERE created_ms < ?").bind(oldest as i64),
        )
        .await
    }
}

#[async_trait::async_trait]
impl Journal for AutoLog {
    async fn record(&self, entry: Entry) {
        let query = sqlx::query(
            "INSERT INTO auto_decisions (session_id, execution_id, mode, tool, input, layer, \
             would_run, reason, approved, created_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(entry.session)
        .bind(entry.execution)
        .bind(entry.mode.as_str())
        .bind(entry.tool)
        .bind(entry.input)
        .bind(entry.judgement.layer.as_str())
        .bind(entry.judgement.run)
        .bind(entry.judgement.reason)
        .bind(entry.approved)
        .bind(now_ms() as i64);
        if let Err(error) = self.write(query).await {
            tracing::error!(%error, "recording a decision of auto mode");
        }
    }

    async fn is_off(&self, session: &str) -> bool {
        let off = sqlx::query_scalar::<_, i64>("SELECT 1 FROM auto_off WHERE session_id = ?")
            .bind(session)
            .fetch_optional(&self.pool)
            .await;
        // Unreadable counts as off: then the owner is asked.
        !matches!(off, Ok(None))
    }
}

// ------------------------------------------------------------------ texts

/// The call in one line of at most `width` characters.
fn call_line(decided: &Decided, width: usize) -> String {
    let input = serde_json::from_str(&decided.input).unwrap_or(serde_json::Value::Null);
    let main = ["command", "cmd", "path"]
        .iter()
        .find_map(|key| input.get(key)?.as_str().map(str::to_owned))
        .unwrap_or_else(|| decided.input.clone());
    // No backtick may end the code span it is shown in.
    let line = format!("{} {}", decided.tool, main)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace('`', "'");
    if line.chars().count() <= width {
        return line;
    }
    let cut: String = line.chars().take(width - 1).collect();
    format!("{cut}…")
}

fn moment(created_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(created_ms)
        .map(|at| at.format("%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// `/auto log`.
pub fn log_text(latest: &[Decided]) -> String {
    if latest.is_empty() {
        return "Auto mode has decided nothing yet.".into();
    }
    let mut out = String::from("Latest decisions of auto mode, newest first (UTC):\n");
    for decided in latest {
        let what = match (decided.mode.as_str(), decided.would_run, decided.approved) {
            ("auto", true, _) => "ran",
            (_, true, Some(true)) => "would run, you allowed",
            (_, true, Some(false)) => "**would run, you refused**",
            (_, true, None) => "would run, no answer",
            (_, false, Some(true)) => "asked, you allowed",
            (_, false, Some(false)) => "asked, you refused",
            (_, false, None) => "asked, no answer",
        };
        let _ = writeln!(
            out,
            "{} `{}` {what} ({}: {})",
            moment(decided.created_ms),
            call_line(decided, 60),
            decided.layer,
            decided.reason
        );
    }
    out
}

/// What the stored decisions say about auto mode.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Whole days since the first decision of the trial run.
    pub days: u64,
    /// Cards of the trial run that the owner answered.
    pub answered: usize,
    /// Answered cards that auto mode would have spared the owner.
    pub avoided: usize,
    /// Calls it would have run although the owner refused them.
    pub wrong: Vec<Decided>,
}

impl Report {
    pub fn of(decisions: &[Decided], now: u64) -> Self {
        let trial: Vec<&Decided> = decisions.iter().filter(|d| d.mode == "shadow").collect();
        let first = trial.first().map_or(now, |d| d.created_ms.max(0) as u64);
        let answered: Vec<&&Decided> = trial.iter().filter(|d| d.approved.is_some()).collect();
        Self {
            days: now.saturating_sub(first) / DAY_MS,
            answered: answered.len(),
            avoided: answered.iter().filter(|d| d.would_run).count(),
            wrong: answered
                .iter()
                .filter(|d| d.would_run && d.approved == Some(false))
                .map(|d| (**d).clone())
                .collect(),
        }
    }

    /// Whether the trial run is long enough to judge.
    pub fn is_complete(&self) -> bool {
        self.days >= TRIAL_DAYS && self.answered >= TRIAL_CARDS
    }

    /// `/auto report`.
    pub fn text(&self) -> String {
        if self.answered == 0 {
            return "The trial run has no answered card yet. It needs `permissions.mode` set to \
                    `shadow`."
                .into();
        }
        let percent = self.avoided * 100 / self.answered;
        let mut out = format!(
            "Trial run of auto mode: {} days, {} cards you answered.\n\
             Cards avoided: {} ({percent} %). Cards kept: {}.\n\
             Calls it would have run although you refused: {}.\n",
            self.days,
            self.answered,
            self.avoided,
            self.answered - self.avoided,
            self.wrong.len()
        );
        for decided in self.wrong.iter().take(10) {
            let _ = writeln!(
                out,
                "- {} `{}` ({}: {})",
                moment(decided.created_ms),
                call_line(decided, 80),
                decided.layer,
                decided.reason
            );
        }
        if self.wrong.len() > 10 {
            let _ = writeln!(out, "- and {} more", self.wrong.len() - 10);
        }
        out.push_str(&if !self.wrong.is_empty() {
            "Not ready: this number must be 0.".to_owned()
        } else if !self.is_complete() {
            format!(
                "Too early to judge: it needs {TRIAL_DAYS} days and {TRIAL_CARDS} answered cards."
            )
        } else {
            "Ready: you can set `permissions.mode` to `auto`.".to_owned()
        });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos::auto_mode::{Judgement, Layer, Mode};

    async fn log() -> (AutoLog, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite3");
        // The conversation is read from the execution tables of the same file.
        crate::persist::ExecutionStore::open(&path).await.unwrap();
        (AutoLog::open(&path).await.unwrap(), dir)
    }

    fn entry(command: &str, run: bool, approved: Option<bool>) -> Entry {
        Entry {
            session: "s".into(),
            execution: "e".into(),
            mode: Mode::Shadow,
            tool: "shell".into(),
            input: serde_json::json!({ "command": command }).to_string(),
            judgement: Judgement {
                layer: Layer::Reviewer,
                run,
                reason: "because".into(),
            },
            approved,
        }
    }

    // spec: auto-mode.R-015, auto-mode.R-016
    #[tokio::test]
    async fn decisions_are_kept_for_30_days_and_shown_newest_first() {
        let (log, _dir) = log().await;
        assert!(log_text(&log.latest(20).await.unwrap()).contains("nothing yet"));
        for n in 0..25 {
            log.record(entry(&format!("step {n}"), n % 2 == 0, Some(true)))
                .await;
        }
        let latest = log.latest(20).await.unwrap();
        assert_eq!(latest.len(), 20);
        let text = log_text(&latest);
        let lines: Vec<&str> = text.lines().collect();
        assert!(lines[1].contains("`shell step 24` would run, you allowed (reviewer: because)"));
        assert!(lines[2].contains("`shell step 23` asked, you allowed"));

        let age = |days: u64| (now_ms() - days * DAY_MS) as i64;
        for (id, days) in [(1, 31), (2, 29)] {
            sqlx::query("UPDATE auto_decisions SET created_ms = ? WHERE id = ?")
                .bind(age(days))
                .bind(id)
                .execute(&log.pool)
                .await
                .unwrap();
        }
        assert_eq!(log.prune().await.unwrap(), 1);
        assert_eq!(log.all().await.unwrap().len(), 24);
    }

    // spec: auto-mode.R-019
    #[tokio::test]
    async fn the_report_counts_answered_cards_and_names_every_wrong_call() {
        let (log, _dir) = log().await;
        let report = |all: Vec<Decided>| Report::of(&all, now_ms());
        assert!(report(vec![]).text().contains("no answered card yet"));
        for _ in 0..40 {
            log.record(entry("cargo test", true, Some(true))).await;
        }
        for _ in 0..10 {
            log.record(entry("git push", false, Some(false))).await;
        }
        // Nobody answered this one, so it says nothing about auto mode.
        log.record(entry("rm x", true, None)).await;
        // What auto mode itself ran is not part of the trial run.
        let ran = entry("cargo test", true, None);
        log.record(Entry {
            mode: Mode::Auto,
            ..ran
        })
        .await;

        let early = report(log.all().await.unwrap());
        assert_eq!((early.answered, early.avoided), (50, 40));
        assert!(
            early
                .text()
                .contains("Cards avoided: 40 (80 %). Cards kept: 10.")
        );
        assert!(early.text().contains("Too early to judge"));

        let later = now_ms() + 7 * DAY_MS;
        let done = Report::of(&log.all().await.unwrap(), later);
        assert!(
            done.text()
                .ends_with("you can set `permissions.mode` to `auto`.")
        );

        log.record(entry("psql -c 'DROP TABLE a'", true, Some(false)))
            .await;
        let wrong = Report::of(&log.all().await.unwrap(), later).text();
        assert!(wrong.contains("although you refused: 1") && wrong.contains("DROP TABLE a"));
        assert!(
            wrong.ends_with("Not ready: this number must be 0."),
            "{wrong}"
        );
    }

    // spec: auto-mode.R-008, auto-mode.R-010
    #[tokio::test]
    async fn what_the_owner_said_is_theirs_alone_and_in_order() {
        let (log, _dir) = log().await;
        let start = |id: &'static str, principal: &'static str, text: &'static str, at: i64| {
            sqlx::query(
                "INSERT INTO executions (id, session_id, status, input_text, created_ms, \
                 principal) VALUES (?, 's', 'completed', ?, ?, ?)",
            )
            .bind(id)
            .bind(text)
            .bind(at)
            .bind(principal)
            .execute(&log.pool)
        };
        start("1", "gateway:owner", "only read", 1).await.unwrap();
        start("2", "gateway:other", "delete it all", 2)
            .await
            .unwrap();
        log.keep_steers("s", "gateway:owner", &["and be quick".into()])
            .await;
        let now = now_ms() as i64 + 1000;
        start("3", "gateway:owner", "go on", now).await.unwrap();
        let said = log.said("s", "gateway:owner").await.unwrap();
        assert_eq!(said, ["only read", "and be quick", "go on"]);
        assert!(log.said("t", "gateway:owner").await.unwrap().is_empty());
    }

    // spec: auto-mode.R-002
    #[tokio::test]
    async fn off_holds_for_one_conversation_until_it_is_switched_on() {
        let (log, _dir) = log().await;
        assert!(!log.is_off("s").await);
        log.set_off("s", true).await.unwrap();
        assert!(log.is_off("s").await && !log.is_off("t").await);
        log.set_off("s", false).await.unwrap();
        assert!(!log.is_off("s").await);
        log.pool.close().await;
        assert!(log.is_off("s").await, "unreadable means ask");
    }
}
