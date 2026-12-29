//! Coding handoff: the agent sends coding tasks to one of several
//! `agentos worker` endpoints (for example one next to the server and one
//! on a laptop reached through a tunnel), and the server tells the person
//! in chat when a job they started has finished.
//!
//! Job ids the agent sees are `<worker>:<id>`, so status, result and diff
//! calls go back to the worker that runs the job. A task that names no
//! worker goes to the first listed worker that answers and has the
//! repository.

use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePool, SqlitePoolOptions};

/// How often the watcher asks workers about jobs people are waiting on.
const TICK: Duration = Duration::from_secs(30);
/// A job whose worker stays unreachable this long is reported lost.
const GIVE_UP_MS: i64 = 6 * 3_600_000;
/// How often a job reported lost is checked again, so its real outcome is
/// announced when its worker returns.
const LOST_RECHECK_MS: i64 = 10 * 60_000;
/// Failed deliveries of one notice before it is given up as `dead`.
const MAX_ATTEMPTS: i64 = 8;
/// Longest wait between two delivery attempts of one notice.
const MAX_BACKOFF_MS: i64 = 3_600_000;
/// Status calls the watcher makes at the same time.
const POLL_CONCURRENCY: usize = 8;
/// Longest notice posted to chat (Discord accepts 2000 characters).
const NOTICE_CAP: usize = 1900;
const PING_TIMEOUT: Duration = Duration::from_secs(4);
const CALL_TIMEOUT: Duration = Duration::from_secs(90);

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS coding_watches (
    job TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    conversation TEXT NOT NULL,
    state TEXT NOT NULL,
    created_ms INTEGER NOT NULL,
    seen_ms INTEGER NOT NULL
);
";

/// Added after the first release: the bot that started the job posts its
/// outcome. Empty means the main bot (rows written before the column).
const ADD_BOT: &str = "ALTER TABLE coding_watches ADD COLUMN bot TEXT NOT NULL DEFAULT ''";
/// Failed deliveries of the current notice, and when the row is next due.
const ADD_ATTEMPTS: &str =
    "ALTER TABLE coding_watches ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0";
const ADD_NEXT: &str = "ALTER TABLE coding_watches ADD COLUMN next_ms INTEGER NOT NULL DEFAULT 0";

/// A finished-job message for the person who started the job.
#[derive(Debug, Clone)]
pub struct Notice {
    pub job: String,
    pub bot: String,
    pub conversation: String,
    pub payload: Value,
    /// The notice says the job was lost; it keeps being checked afterwards.
    lost: bool,
}

/// A watched job as the watcher reads it.
struct Watch {
    job: String,
    user: String,
    bot: String,
    conversation: String,
    seen_ms: i64,
    state: String,
}

/// One configured worker endpoint.
#[derive(Debug, Clone)]
pub struct CodingWorker {
    pub name: String,
    pub url: String,
    /// `None` when the configured environment variable is unset; calls to
    /// this worker then fail with that explanation.
    pub token: Option<String>,
    pub token_env: String,
}

/// Routes coding tool calls to workers and remembers who waits on which job.
pub struct CodingRouter {
    workers: Vec<CodingWorker>,
    client: reqwest::Client,
    pool: SqlitePool,
}

/// A tool result from a worker.
#[derive(Debug, Clone)]
pub struct WorkerReply {
    pub text: String,
    pub is_error: bool,
    pub structured: Option<Value>,
}

impl CodingRouter {
    pub async fn open(workers: Vec<CodingWorker>, db: &Path) -> Result<Self, String> {
        if let Some(parent) = db.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| format!("creating {}: {e}", parent.display()))?;
        }
        let options = SqliteConnectOptions::from_str(&format!("sqlite://{}", db.display()))
            .map_err(|e| e.to_string())?
            .journal_mode(SqliteJournalMode::Wal)
            .create_if_missing(true)
            .busy_timeout(Duration::from_secs(5));
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .map_err(|e| e.to_string())?;
        sqlx::raw_sql(SCHEMA)
            .execute(&pool)
            .await
            .map_err(|e| e.to_string())?;
        crate::reminders::add_column(&pool, ADD_BOT).await?;
        crate::reminders::add_column(&pool, ADD_ATTEMPTS).await?;
        crate::reminders::add_column(&pool, ADD_NEXT).await?;
        Ok(Self {
            workers,
            client: reqwest::Client::new(),
            pool,
        })
    }

    pub fn workers(&self) -> &[CodingWorker] {
        &self.workers
    }

    fn worker(&self, name: &str) -> Result<&CodingWorker, String> {
        self.workers.iter().find(|w| w.name == name).ok_or_else(|| {
            format!(
                "no coding worker named {name:?}; configured: {}",
                self.names()
            )
        })
    }

    fn names(&self) -> String {
        self.workers
            .iter()
            .map(|w| w.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    async fn rpc(
        &self,
        worker: &CodingWorker,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        let token = worker.token.as_deref().ok_or_else(|| {
            format!(
                "worker {} has no token: set {} for the server",
                worker.name, worker.token_env
            )
        })?;
        let response = self
            .client
            .post(&worker.url)
            .bearer_auth(token)
            .timeout(timeout)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .send()
            .await
            .map_err(|e| {
                if e.is_connect() || e.is_timeout() {
                    format!("worker {} is offline", worker.name)
                } else {
                    format!("worker {}: {e}", worker.name)
                }
            })?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(format!(
                "worker {} refused the token in {}",
                worker.name, worker.token_env
            ));
        }
        if !response.status().is_success() {
            return Err(format!(
                "worker {} answered HTTP {}",
                worker.name,
                response.status()
            ));
        }
        let body: Value = response
            .json()
            .await
            .map_err(|e| format!("worker {}: {e}", worker.name))?;
        if let Some(error) = body.get("error") {
            return Err(format!("worker {}: {error}", worker.name));
        }
        Ok(body.get("result").cloned().unwrap_or(Value::Null))
    }

    /// Whether the worker answers a ping right now.
    pub async fn online(&self, worker: &CodingWorker) -> bool {
        self.rpc(worker, "ping", json!({}), PING_TIMEOUT)
            .await
            .is_ok()
    }

    /// Repository names a worker accepts, read from its tool schema.
    async fn repos(&self, worker: &CodingWorker) -> Result<Vec<String>, String> {
        let listed = self
            .rpc(worker, "tools/list", json!({}), PING_TIMEOUT)
            .await?;
        Ok(listed
            .get("tools")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some("coding_start"))
            .and_then(|tool| tool.pointer("/inputSchema/properties/repo/enum"))
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default())
    }

    pub async fn call(
        &self,
        worker: &CodingWorker,
        tool: &str,
        arguments: Value,
    ) -> Result<WorkerReply, String> {
        let result = self
            .rpc(
                worker,
                "tools/call",
                json!({ "name": tool, "arguments": arguments }),
                CALL_TIMEOUT,
            )
            .await?;
        let text = result
            .get("content")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|block| block.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        Ok(WorkerReply {
            text,
            is_error: result
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            structured: result.get("structuredContent").cloned(),
        })
    }

    /// Picks the worker for a new job: the named one, or the first listed
    /// worker that answers and has the repository.
    async fn pick(&self, named: Option<&str>, repo: &str) -> Result<&CodingWorker, String> {
        if let Some(name) = named {
            return self.worker(name);
        }
        let mut tried = Vec::new();
        for worker in &self.workers {
            match self.repos(worker).await {
                Ok(repos) if repos.iter().any(|r| r == repo) => return Ok(worker),
                Ok(_) => tried.push(format!("{} has no repo {repo:?}", worker.name)),
                Err(error) => tried.push(error),
            }
        }
        Err(format!("no worker can take this job: {}", tried.join("; ")))
    }

    async fn watch(
        &self,
        job: &str,
        user: &str,
        bot: &str,
        conversation: &str,
    ) -> Result<(), String> {
        let now = now_ms();
        sqlx::query(
            "INSERT OR REPLACE INTO coding_watches \
             (job, user_id, bot, conversation, state, created_ms, seen_ms) \
             VALUES (?, ?, ?, ?, 'watching', ?, ?)",
        )
        .bind(job)
        .bind(user)
        .bind(bot)
        .bind(conversation)
        .bind(now)
        .bind(now)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Watches due now: jobs still watched and jobs reported lost, minus
    /// those waiting out a delivery backoff, so undeliverable rows cannot
    /// crowd out newer jobs.
    async fn watching(&self) -> Result<Vec<Watch>, String> {
        let rows: Vec<(String, String, String, String, i64, String)> = sqlx::query_as(
            "SELECT job, user_id, bot, conversation, seen_ms, state FROM coding_watches \
             WHERE state IN ('watching', 'lost') AND next_ms <= ? \
             ORDER BY next_ms, created_ms LIMIT 50",
        )
        .bind(now_ms())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(rows
            .into_iter()
            .map(|(job, user, bot, conversation, seen_ms, state)| Watch {
                job,
                user,
                bot,
                conversation,
                seen_ms,
                state,
            })
            .collect())
    }

    async fn set_watch(&self, job: &str, state: Option<&str>) -> Result<(), String> {
        let query = match state {
            Some(state) => sqlx::query("UPDATE coding_watches SET state = ? WHERE job = ?")
                .bind(state)
                .bind(job),
            None => sqlx::query("UPDATE coding_watches SET seen_ms = ? WHERE job = ?")
                .bind(now_ms())
                .bind(job),
        };
        query.execute(&self.pool).await.map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Watches a job again after a reply, keeping who started it.
    async fn rearm(&self, job: &str) -> Result<bool, String> {
        let done = sqlx::query(
            "UPDATE coding_watches SET state = 'watching', attempts = 0, next_ms = 0, \
             seen_ms = ? WHERE job = ?",
        )
        .bind(now_ms())
        .bind(job)
        .execute(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(done.rows_affected() > 0)
    }

    async fn delay(&self, job: &str, until_ms: i64) {
        let _ = sqlx::query("UPDATE coding_watches SET next_ms = ? WHERE job = ?")
            .bind(until_ms)
            .bind(job)
            .execute(&self.pool)
            .await;
    }

    /// Jobs whose notice could not be delivered and was given up.
    async fn dead(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT job FROM coding_watches WHERE state = 'dead' ORDER BY created_ms DESC LIMIT 20",
        )
        .fetch_all(&self.pool)
        .await
        .unwrap_or_default()
    }

    /// One watcher pass: a notice for every watched job that ended (or was
    /// lost). Workers are asked concurrently. The caller posts each notice
    /// through its bot and reports back with [`CodingRouter::delivered`] or
    /// [`CodingRouter::undelivered`].
    pub async fn finished(&self) -> Vec<Notice> {
        use futures::StreamExt as _;
        let rows = match self.watching().await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "coding watch read failed");
                return Vec::new();
            }
        };
        futures::stream::iter(rows)
            .map(|row| self.check(row))
            .buffer_unordered(POLL_CONCURRENCY)
            .filter_map(|notice| async move { notice })
            .collect()
            .await
    }

    /// Asks a watched job's worker about it; a notice when there is news.
    async fn check(&self, row: Watch) -> Option<Notice> {
        let Watch {
            job,
            user,
            bot,
            conversation,
            seen_ms,
            state: watch_state,
        } = row;
        let was_lost = watch_state == "lost";
        let Some(worker) = job
            .split_once(':')
            .and_then(|(name, _)| self.worker(name).ok())
        else {
            let _ = self.set_watch(&job, Some("gone")).await;
            return None;
        };
        let id = job.split_once(':').map(|(_, id)| id).unwrap_or_default();
        let mut lost = false;
        let text = match self
            .call(worker, "coding_status", json!({ "job": id }))
            .await
        {
            Ok(reply) => {
                let structured = reply.structured.clone().unwrap_or(Value::Null);
                match structured.get("state").and_then(Value::as_str) {
                    Some("running") => {
                        let _ = self.set_watch(&job, None).await;
                        if was_lost {
                            // Back from being lost: tell the person when it ends.
                            let _ = self.rearm(&job).await;
                        }
                        return None;
                    }
                    Some(_) => outcome_notice(&user, &job, &structured, was_lost),
                    None if reply.is_error && reply.text.starts_with("no job") => format!(
                        "⚠️ <@{user}> coding job `{job}` is gone: worker {} no longer knows it.",
                        worker.name
                    ),
                    None => {
                        let _ = self.set_watch(&job, None).await;
                        return None;
                    }
                }
            }
            Err(error) => {
                if was_lost {
                    self.delay(&job, now_ms() + LOST_RECHECK_MS).await;
                    return None;
                }
                if now_ms() - seen_ms < GIVE_UP_MS {
                    tracing::debug!(%error, %job, "coding worker unreachable; retrying later");
                    return None;
                }
                lost = true;
                format!(
                    "⚠️ <@{user}> lost track of coding job `{job}`: worker {} has been \
                     unreachable for hours ({error}). I will say here if it comes back.",
                    worker.name
                )
            }
        };
        Some(Notice {
            job,
            bot,
            conversation,
            payload: json!({ "content": text, "allowed_mentions": { "users": [user] } }),
            lost,
        })
    }

    /// The notice reached the person. A lost-job notice keeps the job
    /// checked, so its real outcome is announced if the worker returns.
    pub async fn delivered(&self, notice: &Notice) {
        let (state, next) = if notice.lost {
            ("lost", now_ms() + LOST_RECHECK_MS)
        } else {
            ("notified", 0)
        };
        let done = sqlx::query(
            "UPDATE coding_watches SET state = ?, attempts = 0, next_ms = ? WHERE job = ?",
        )
        .bind(state)
        .bind(next)
        .bind(&notice.job)
        .execute(&self.pool)
        .await;
        if let Err(error) = done {
            tracing::warn!(%error, job = %notice.job, "coding watch update failed");
        }
    }

    /// The notice could not be posted: try again later with a growing
    /// delay, and give up into the `dead` state after [`MAX_ATTEMPTS`].
    pub async fn undelivered(&self, notice: &Notice) {
        let attempts: i64 = sqlx::query_scalar(
            "UPDATE coding_watches SET attempts = attempts + 1 WHERE job = ? RETURNING attempts",
        )
        .bind(&notice.job)
        .fetch_one(&self.pool)
        .await
        .unwrap_or(MAX_ATTEMPTS);
        if attempts >= MAX_ATTEMPTS {
            tracing::warn!(job = %notice.job, attempts, "coding notice undeliverable; giving up");
            let _ = self.set_watch(&notice.job, Some("dead")).await;
            return;
        }
        let backoff = (TICK.as_millis() as i64)
            .saturating_mul(1 << attempts.min(16))
            .min(MAX_BACKOFF_MS);
        self.delay(&notice.job, now_ms() + backoff).await;
    }
}

/// The message for a job that ended: its state and exit status, what was
/// committed (the branch only when it holds commits), the change summary
/// and the agent's last words.
fn outcome_notice(user: &str, job: &str, status: &Value, update: bool) -> String {
    let state = status
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("ended");
    let mark = if state == "succeeded" {
        "✅"
    } else {
        "⚠️"
    };
    let prefix = if update { "update: " } else { "" };
    let mut text = format!(
        "{mark} <@{user}> {prefix}coding job `{job}` {}",
        state.replace('_', " ")
    );
    if let Some(code) = status.get("exit_code").and_then(Value::as_i64) {
        text.push_str(&format!(" (exit {code})"));
    }
    let branch = status
        .get("branch")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Workers before `commits` existed report only whether they committed.
    let commits = status.get("commits").and_then(Value::as_u64).unwrap_or(
        if status.get("committed").and_then(Value::as_bool) == Some(true) {
            1
        } else {
            0
        },
    );
    if commits > 0 {
        text.push_str(&format!(
            ": {commits} commit{} on branch `{branch}`.",
            if commits == 1 { "" } else { "s" }
        ));
    } else {
        text.push_str(": nothing was committed.");
    }
    if let Some(denied) = status
        .get("denied")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0)
    {
        text.push_str(&format!(" The agent was refused {denied} tool call(s)."));
    }
    let stat = status
        .get("diff_stat")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_end();
    if commits > 0 && !stat.is_empty() {
        text.push_str(&format!("\n```\n{}\n```", cap_end(stat, 600)));
    }
    if let Some(last) = status
        .get("final")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let quoted = cap_end(last, 700)
            .lines()
            .map(|line| format!("> {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        text.push('\n');
        text.push_str(&quoted);
    }
    text.push_str("\nAsk me for its result or diff, or tell me what to reply to the agent.");
    cap_start(&text, NOTICE_CAP)
}

/// The last `cap` characters of `text`.
fn cap_end(text: &str, cap: usize) -> String {
    let count = text.chars().count();
    if count <= cap {
        return text.to_owned();
    }
    let tail: String = text.chars().skip(count - cap).collect();
    format!("...{tail}")
}

/// The first `cap` characters of `text`.
fn cap_start(text: &str, cap: usize) -> String {
    if text.chars().count() <= cap {
        return text.to_owned();
    }
    let head: String = text.chars().take(cap).collect();
    format!("{head}...")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

/// Posts finished-job notices until shutdown. `post(bot, conversation,
/// payload)` delivers one message through the bot that started the job and
/// reports whether the platform accepted it.
pub async fn run_watcher<F, Fut>(
    router: Arc<CodingRouter>,
    shutdown: tokio_util::sync::CancellationToken,
    post: F,
) where
    F: Fn(String, String, Value) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    loop {
        for notice in router.finished().await {
            let posted = post(
                notice.bot.clone(),
                notice.conversation.clone(),
                notice.payload.clone(),
            )
            .await;
            if posted {
                router.delivered(&notice).await;
            } else {
                router.undelivered(&notice).await;
            }
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

/// Splits `<worker>:<id>`.
fn split_job(input: &Value) -> Result<(String, String), ToolError> {
    let job = input
        .get("job")
        .and_then(Value::as_str)
        .ok_or_else(|| ToolError::InvalidInput("`job` is required".into()))?;
    job.split_once(':')
        .map(|(w, id)| (w.to_owned(), id.to_owned()))
        .ok_or_else(|| {
            ToolError::InvalidInput(format!(
                "job ids look like worker:id (for example server:{job})"
            ))
        })
}

fn reply_output(reply: WorkerReply) -> Result<ToolOutput, ToolError> {
    if reply.is_error {
        Err(ToolError::Execution(reply.text))
    } else {
        Ok(ToolOutput {
            content: reply.text,
            metadata: reply.structured,
        })
    }
}

/// The coding tools over one router.
pub fn coding_tools(router: Arc<CodingRouter>) -> Vec<Arc<dyn Tool>> {
    let job = json!({
        "type": "object",
        "properties": { "job": { "type": "string", "description": "Job id as worker:id." } },
        "required": ["job"],
        "additionalProperties": false
    });
    let names: Vec<String> = router.workers.iter().map(|w| w.name.clone()).collect();
    vec![
        Arc::new(CodingTool {
            router: router.clone(),
            kind: Kind::Workers,
            schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }),
        Arc::new(CodingTool {
            router: router.clone(),
            kind: Kind::Start,
            schema: json!({
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "description": "Repository name from coding_workers, or `scratch` for an empty one." },
                    "task": { "type": "string", "description": "A complete brief: goal, constraints, and how to verify." },
                    "worker": { "type": "string", "enum": names, "description": "Where to run it. Default: the first listed worker that is online and has the repo." },
                    "agent": { "type": "string", "enum": ["claude", "opencode"], "description": "Default: the worker's own default." },
                    "base": { "type": "string", "description": "Branch or commit to start from." }
                },
                "required": ["repo", "task"],
                "additionalProperties": false
            }),
        }),
        Arc::new(CodingTool {
            router: router.clone(),
            kind: Kind::Forward("coding_status"),
            schema: job.clone(),
        }),
        Arc::new(CodingTool {
            router: router.clone(),
            kind: Kind::Forward("coding_result"),
            schema: job.clone(),
        }),
        Arc::new(CodingTool {
            router: router.clone(),
            kind: Kind::Forward("coding_diff"),
            schema: job.clone(),
        }),
        Arc::new(CodingTool {
            router: router.clone(),
            kind: Kind::Reply,
            schema: json!({
                "type": "object",
                "properties": {
                    "job": { "type": "string", "description": "Job id as worker:id." },
                    "message": { "type": "string", "description": "The person's answer or follow-up for the coding agent, complete enough to act on." }
                },
                "required": ["job", "message"],
                "additionalProperties": false
            }),
        }),
        Arc::new(CodingTool {
            router: router.clone(),
            kind: Kind::Forward("coding_cancel"),
            schema: job,
        }),
        Arc::new(CodingTool {
            router,
            kind: Kind::List,
            schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        }),
    ]
}

#[derive(Clone, Copy)]
enum Kind {
    Workers,
    Start,
    Forward(&'static str),
    Reply,
    List,
}

struct CodingTool {
    router: Arc<CodingRouter>,
    kind: Kind,
    schema: Value,
}

#[async_trait]
impl Tool for CodingTool {
    fn name(&self) -> &str {
        match self.kind {
            Kind::Workers => "coding_workers",
            Kind::Start => "coding_start",
            Kind::Forward(name) => name,
            Kind::Reply => "coding_reply",
            Kind::List => "coding_list",
        }
    }

    fn description(&self) -> &str {
        match self.kind {
            Kind::Workers => {
                "Lists the coding workers (machines that run Claude Code or opencode), whether \
                 each is online, and the repositories each can work on."
            }
            Kind::Start => {
                "Hands a coding task to a coding agent on a worker. It runs in the background on \
                 its own git branch; the person is told in this conversation when it ends. \
                 Returns the job id (worker:id)."
            }
            Kind::Forward("coding_status") => {
                "State of a coding job, how long it has run and the last lines of its output, \
                 also while it is still running."
            }
            Kind::Forward("coding_result") => {
                "Final output of a finished coding job, its branch and changed files."
            }
            Kind::Forward("coding_cancel") => {
                "Stops a running coding job. Nothing is committed; the agent's session stays \
                 and coding_reply can continue it."
            }
            Kind::Forward(_) => "The patch a finished coding job made, capped at 60 KB.",
            Kind::Reply => {
                "Sends the person's answer or follow-up to the coding agent of a job that is not \
                 running. The agent continues the same session on the same branch; the person \
                 is told here when it ends."
            }
            Kind::List => "Lists recent coding jobs on every online worker.",
        }
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        match self.kind {
            Kind::Start | Kind::Reply | Kind::Forward("coding_cancel") => {
                SideEffect::ExternalProcess
            }
            _ => SideEffect::ReadOnly,
        }
    }

    fn timeout(&self) -> Duration {
        CALL_TIMEOUT + Duration::from_secs(30)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let router = &self.router;
        match self.kind {
            Kind::Workers => {
                let mut out = String::new();
                for worker in &router.workers {
                    match router.repos(worker).await {
                        Ok(repos) => out.push_str(&format!(
                            "{}: online, repos: {}\n",
                            worker.name,
                            repos.join(", ")
                        )),
                        Err(error) => out.push_str(&format!("{}: {error}\n", worker.name)),
                    }
                }
                Ok(ToolOutput::text(out))
            }
            Kind::Start => {
                let repo = input
                    .get("repo")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ToolError::InvalidInput("`repo` is required".into()))?;
                let worker = router
                    .pick(input.get("worker").and_then(Value::as_str), repo)
                    .await
                    .map_err(ToolError::Execution)?;
                let mut arguments = input.clone();
                if let Some(map) = arguments.as_object_mut() {
                    map.remove("worker");
                }
                let reply = router
                    .call(worker, "coding_start", arguments)
                    .await
                    .map_err(ToolError::Execution)?;
                if reply.is_error {
                    return Err(ToolError::Execution(reply.text));
                }
                let id = reply
                    .structured
                    .as_ref()
                    .and_then(|s| s.get("job"))
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ToolError::Execution(format!(
                            "worker {} did not return a job id: {}",
                            worker.name, reply.text
                        ))
                    })?;
                let job = format!("{}:{id}", worker.name);
                let watched = watch_caller(router, &job, ctx).await;
                Ok(ToolOutput {
                    content: format!(
                        "Started coding job {job} on worker {}. {}{}",
                        worker.name,
                        reply.text,
                        if watched {
                            " The person will be told here when it ends."
                        } else {
                            ""
                        }
                    ),
                    metadata: reply.structured,
                })
            }
            Kind::Forward(tool) => {
                let (worker, id) = split_job(input)?;
                let worker = router.worker(&worker).map_err(ToolError::Execution)?;
                let reply = router
                    .call(worker, tool, json!({ "job": id }))
                    .await
                    .map_err(ToolError::Execution)?;
                reply_output(reply)
            }
            Kind::Reply => {
                let (worker_name, id) = split_job(input)?;
                let message = input
                    .get("message")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ToolError::InvalidInput("`message` is required".into()))?;
                let worker = router.worker(&worker_name).map_err(ToolError::Execution)?;
                let reply = router
                    .call(
                        worker,
                        "coding_reply",
                        json!({ "job": id, "message": message }),
                    )
                    .await
                    .map_err(ToolError::Execution)?;
                if reply.is_error {
                    return Err(ToolError::Execution(reply.text));
                }
                // Watch it again, so the person hears when the follow-up ends.
                let job = format!("{worker_name}:{id}");
                let watched = watch_caller(router, &job, ctx).await
                    || router.rearm(&job).await.unwrap_or(false);
                Ok(ToolOutput {
                    content: format!(
                        "{}{}",
                        reply.text,
                        if watched {
                            " The person will be told here when it ends."
                        } else {
                            ""
                        }
                    ),
                    metadata: reply.structured,
                })
            }
            Kind::List => {
                let mut out = String::new();
                for worker in &router.workers {
                    match router.call(worker, "coding_list", json!({})).await {
                        Ok(reply) => {
                            out.push_str(&format!("[{}]\n", worker.name));
                            for line in reply.text.lines() {
                                // Prefix ids so they can be passed back as worker:id.
                                out.push_str(&format!("{}:{line}\n", worker.name));
                            }
                        }
                        Err(error) => out.push_str(&format!("[{}] {error}\n", worker.name)),
                    }
                }
                let dead = router.dead().await;
                if !dead.is_empty() {
                    out.push_str(&format!(
                        "Finished-job notices that could not be posted: {}\n",
                        dead.join(", ")
                    ));
                }
                Ok(ToolOutput::text(out))
            }
        }
    }
}

/// Watches `job` for the person who called the tool, when the call came
/// from a conversation; reports whether it is watched.
async fn watch_caller(router: &CodingRouter, job: &str, ctx: &ToolContext) -> bool {
    let caller = ctx.caller.as_ref();
    match (
        caller.and_then(|c| c.user_id.as_deref()),
        caller.and_then(|c| c.conversation.as_deref()),
    ) {
        (Some(user), Some(conversation)) => {
            let bot = caller.map(|c| c.installation_id.as_str()).unwrap_or("");
            router.watch(job, user, bot, conversation).await.is_ok()
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_ids_name_their_worker() {
        assert_eq!(
            split_job(&json!({ "job": "mac:abc123" })).unwrap(),
            ("mac".to_owned(), "abc123".to_owned())
        );
        assert!(split_job(&json!({ "job": "abc123" })).is_err());
        assert!(split_job(&json!({})).is_err());
    }

    /// A worker stand-in answering ping, tools/list and coding_status.
    async fn fake_worker(state: &'static str) -> String {
        fake_worker_with(state, Default::default()).await
    }

    /// A worker stand-in that answers HTTP 503 while `down` is set.
    async fn fake_worker_with(
        state: &'static str,
        down: Arc<std::sync::atomic::AtomicBool>,
    ) -> String {
        use axum::Json;
        use axum::response::IntoResponse as _;
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::post(move |Json(request): Json<Value>| async move {
                if down.load(std::sync::atomic::Ordering::SeqCst) {
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let result = match method.as_str() {
                    "tools/list" => json!({ "tools": [{ "name": "coding_start",
                        "inputSchema": { "properties": { "repo": { "enum": ["demo", "scratch"] } } } }] }),
                    "tools/call" => match request["params"]["name"].as_str() {
                        Some("coding_start") => json!({
                            "content": [{ "type": "text", "text": "Started job j1" }],
                            "structuredContent": { "job": "j1", "state": "running", "branch": "agentos/j1" }
                        }),
                        Some("coding_reply") => json!({
                            "content": [{ "type": "text", "text": "Job j1 continues (turn 2)" }],
                            "structuredContent": { "job": "j1", "state": "running", "branch": "agentos/j1" }
                        }),
                        _ => json!({
                            "content": [{ "type": "text", "text": "job j1" }],
                            "structuredContent": { "job": "j1", "state": state, "branch": "agentos/j1" }
                        }),
                    },
                    _ => json!({}),
                };
                Json(json!({ "jsonrpc": "2.0", "id": 1, "result": result })).into_response()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}/mcp")
    }

    fn worker(name: &str, url: String) -> CodingWorker {
        CodingWorker {
            name: name.into(),
            url,
            token: Some("t".repeat(16)),
            token_env: "T".into(),
        }
    }

    #[tokio::test]
    async fn jobs_go_to_the_first_online_worker_and_finish_with_a_notice() {
        let dir = tempfile::tempdir().unwrap();
        let router = Arc::new(
            CodingRouter::open(
                vec![
                    // Listed first but nothing listens there.
                    worker("mac", "http://127.0.0.1:9/mcp".into()),
                    worker("server", fake_worker("succeeded").await),
                ],
                &dir.path().join("coding.sqlite3"),
            )
            .await
            .unwrap(),
        );
        let tools = coding_tools(router.clone());
        let start = tools.iter().find(|t| t.name() == "coding_start").unwrap();
        let ctx = ToolContext {
            workspace: dir.path().to_path_buf(),
            cancellation: Default::default(),
            approval: None,
            caller: Some(agentos_core::tool::ToolCaller {
                installation_id: "zorp".into(),
                principal_id: "operator".into(),
                guild_id: None,
                user_id: Some("42".into()),
                conversation: Some("chan".into()),
            }),
            owner: false,
        };
        let out = start
            .execute(&json!({ "repo": "demo", "task": "do it" }), &ctx)
            .await
            .unwrap();
        assert!(out.content.contains("server:j1"), "{}", out.content);

        let finished = router.finished().await;
        assert_eq!(finished.len(), 1);
        let notice = &finished[0];
        assert_eq!(notice.job, "server:j1");
        assert_eq!(
            notice.bot, "zorp",
            "the bot that started the job reports it"
        );
        assert_eq!(notice.conversation, "chan");
        assert!(
            notice.payload["content"]
                .as_str()
                .unwrap()
                .contains("<@42>")
        );
        router.delivered(notice).await;
        assert!(router.finished().await.is_empty(), "a notice is sent once");

        // A follow-up re-arms the watch, so its end is announced too.
        let reply = tools.iter().find(|t| t.name() == "coding_reply").unwrap();
        let out = reply
            .execute(&json!({ "job": "server:j1", "message": "use blue" }), &ctx)
            .await
            .unwrap();
        assert!(out.content.contains("told here"), "{}", out.content);
        assert_eq!(router.finished().await.len(), 1);
    }

    #[test]
    fn notices_say_what_was_committed_and_what_the_agent_said() {
        let committed = outcome_notice(
            "42",
            "server:j1",
            &json!({
                "state": "succeeded", "exit_code": 0, "branch": "agentos/j1", "commits": 2,
                "diff_stat": " a.rs | 3 ++-\n 1 file changed", "final": "Done. Tests pass.",
                "denied": 1
            }),
            false,
        );
        assert!(committed.contains("succeeded (exit 0): 2 commits on branch `agentos/j1`"));
        assert!(committed.contains("a.rs | 3"), "{committed}");
        assert!(committed.contains("> Done. Tests pass."), "{committed}");
        assert!(committed.contains("refused 1 tool call"), "{committed}");

        let empty = outcome_notice(
            "42",
            "server:j1",
            &json!({ "state": "failed", "exit_code": 1, "branch": "agentos/j1", "commits": 0,
                     "final": "x".repeat(5000) }),
            false,
        );
        assert!(empty.contains("failed (exit 1): nothing was committed."));
        assert!(
            !empty.contains("agentos/j1"),
            "no branch without commits: {empty}"
        );
        assert!(
            empty.chars().count() <= NOTICE_CAP + 3,
            "fits a Discord message"
        );
    }

    #[tokio::test]
    async fn undeliverable_notices_back_off_give_up_and_do_not_starve_newer_jobs() {
        let dir = tempfile::tempdir().unwrap();
        let router = CodingRouter::open(
            vec![worker("server", fake_worker("succeeded").await)],
            &dir.path().join("coding.sqlite3"),
        )
        .await
        .unwrap();
        for n in 0..50 {
            router
                .watch(&format!("server:old{n}"), "42", "", "chan")
                .await
                .unwrap();
        }
        let notices = router.finished().await;
        assert_eq!(notices.len(), 50);
        for notice in &notices {
            router.undelivered(notice).await;
        }
        router.watch("server:new", "42", "", "chan").await.unwrap();
        let notices = router.finished().await;
        assert_eq!(notices.len(), 1, "rows waiting out a backoff step aside");
        assert_eq!(notices[0].job, "server:new");

        let old = notices[0].clone();
        for _ in 0..MAX_ATTEMPTS {
            router.undelivered(&old).await;
        }
        assert_eq!(router.dead().await, ["server:new"]);
    }

    #[tokio::test]
    async fn a_lost_job_is_announced_again_when_its_worker_returns() {
        let dir = tempfile::tempdir().unwrap();
        let down = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let router = CodingRouter::open(
            vec![worker(
                "mac",
                fake_worker_with("succeeded", down.clone()).await,
            )],
            &dir.path().join("coding.sqlite3"),
        )
        .await
        .unwrap();
        router.watch("mac:j1", "42", "", "chan").await.unwrap();
        assert!(
            router.finished().await.is_empty(),
            "unreachable for a while"
        );
        sqlx::query("UPDATE coding_watches SET seen_ms = 0")
            .execute(&router.pool)
            .await
            .unwrap();
        let lost = router.finished().await;
        assert!(
            lost[0].payload["content"]
                .as_str()
                .unwrap()
                .contains("lost track")
        );
        router.delivered(&lost[0]).await;

        down.store(false, std::sync::atomic::Ordering::SeqCst);
        assert!(
            router.finished().await.is_empty(),
            "rechecked after a pause"
        );
        sqlx::query("UPDATE coding_watches SET next_ms = 0")
            .execute(&router.pool)
            .await
            .unwrap();
        let back = router.finished().await;
        let text = back[0].payload["content"].as_str().unwrap();
        assert!(
            text.contains("update:") && text.contains("succeeded"),
            "{text}"
        );
        router.delivered(&back[0]).await;
        assert!(router.finished().await.is_empty());
    }

    #[tokio::test]
    async fn running_jobs_stay_watched() {
        let dir = tempfile::tempdir().unwrap();
        let router = CodingRouter::open(
            vec![worker("server", fake_worker("running").await)],
            &dir.path().join("coding.sqlite3"),
        )
        .await
        .unwrap();
        router.watch("server:j1", "42", "", "chan").await.unwrap();
        assert!(router.finished().await.is_empty());
        assert_eq!(router.watching().await.unwrap().len(), 1);
    }
}
