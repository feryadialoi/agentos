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

    async fn watching(&self) -> Result<Vec<(String, String, String, String, i64)>, String> {
        sqlx::query_as(
            "SELECT job, user_id, bot, conversation, seen_ms FROM coding_watches \
             WHERE state = 'watching' ORDER BY created_ms LIMIT 50",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(|e| e.to_string())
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

    /// One watcher pass: returns `(job, bot, conversation, message)` for
    /// every watched job that ended (or was lost); the caller posts them
    /// through that bot and confirms with [`CodingRouter::delivered`].
    pub async fn finished(&self) -> Vec<(String, String, String, Value)> {
        let mut out = Vec::new();
        let rows = match self.watching().await {
            Ok(rows) => rows,
            Err(error) => {
                tracing::warn!(%error, "coding watch read failed");
                return out;
            }
        };
        for (job, user, bot, conversation, seen_ms) in rows {
            let Some((worker_name, id)) = job.split_once(':') else {
                let _ = self.set_watch(&job, Some("lost")).await;
                continue;
            };
            let Ok(worker) = self.worker(worker_name) else {
                let _ = self.set_watch(&job, Some("lost")).await;
                continue;
            };
            let text = match self
                .call(worker, "coding_status", json!({ "job": id }))
                .await
            {
                Ok(reply) => {
                    let state = reply
                        .structured
                        .as_ref()
                        .and_then(|s| s.get("state"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    match state.as_deref() {
                        Some("running") => {
                            let _ = self.set_watch(&job, None).await;
                            continue;
                        }
                        Some(state) => {
                            let branch = reply
                                .structured
                                .as_ref()
                                .and_then(|s| s.get("branch"))
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned();
                            let mark = if state == "succeeded" {
                                "✅"
                            } else {
                                "⚠️"
                            };
                            format!(
                                "{mark} <@{user}> coding job `{job}` {}: branch `{branch}`. \
                                 Ask me for its result or diff.",
                                state.replace('_', " ")
                            )
                        }
                        None if reply.is_error && reply.text.starts_with("no job") => format!(
                            "⚠️ <@{user}> coding job `{job}` is gone: worker {worker_name} \
                             no longer knows it."
                        ),
                        None => {
                            let _ = self.set_watch(&job, None).await;
                            continue;
                        }
                    }
                }
                Err(error) => {
                    if now_ms() - seen_ms < GIVE_UP_MS {
                        tracing::debug!(%error, %job, "coding worker unreachable; retrying later");
                        continue;
                    }
                    format!(
                        "⚠️ <@{user}> lost track of coding job `{job}`: worker {worker_name} \
                         has been unreachable for hours ({error})."
                    )
                }
            };
            out.push((
                job,
                bot,
                conversation,
                json!({ "content": text, "allowed_mentions": { "users": [user] } }),
            ));
        }
        out
    }

    pub async fn delivered(&self, job: &str) {
        if let Err(error) = self.set_watch(job, Some("notified")).await {
            tracing::warn!(%error, %job, "coding watch update failed");
        }
    }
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
        for (job, bot, conversation, payload) in router.finished().await {
            if post(bot, conversation, payload).await {
                router.delivered(&job).await;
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
                "State of a coding job and the last lines of its output."
            }
            Kind::Forward("coding_result") => {
                "Final output of a finished coding job, its branch and changed files."
            }
            Kind::Forward(_) => "The patch a finished coding job made, capped at 60 KB.",
            Kind::List => "Lists recent coding jobs on every online worker.",
        }
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        match self.kind {
            Kind::Start => SideEffect::ExternalProcess,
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
                let caller = ctx.caller.as_ref();
                let watched = match (
                    caller.and_then(|c| c.user_id.as_deref()),
                    caller.and_then(|c| c.conversation.as_deref()),
                ) {
                    (Some(user), Some(conversation)) => {
                        let bot = caller.map(|c| c.installation_id.as_str()).unwrap_or("");
                        router.watch(&job, user, bot, conversation).await.is_ok()
                    }
                    _ => false,
                };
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
                Ok(ToolOutput::text(out))
            }
        }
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
        use axum::Json;
        let app = axum::Router::new().route(
            "/mcp",
            axum::routing::post(move |Json(request): Json<Value>| async move {
                let method = request["method"].as_str().unwrap_or_default().to_owned();
                let result = match method.as_str() {
                    "tools/list" => json!({ "tools": [{ "name": "coding_start",
                        "inputSchema": { "properties": { "repo": { "enum": ["demo", "scratch"] } } } }] }),
                    "tools/call" => match request["params"]["name"].as_str() {
                        Some("coding_start") => json!({
                            "content": [{ "type": "text", "text": "Started job j1" }],
                            "structuredContent": { "job": "j1", "state": "running", "branch": "agentos/j1" }
                        }),
                        _ => json!({
                            "content": [{ "type": "text", "text": "job j1" }],
                            "structuredContent": { "job": "j1", "state": state, "branch": "agentos/j1" }
                        }),
                    },
                    _ => json!({}),
                };
                Json(json!({ "jsonrpc": "2.0", "id": 1, "result": result }))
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
        };
        let out = start
            .execute(&json!({ "repo": "demo", "task": "do it" }), &ctx)
            .await
            .unwrap();
        assert!(out.content.contains("server:j1"), "{}", out.content);

        let finished = router.finished().await;
        assert_eq!(finished.len(), 1);
        let (job, bot, conversation, payload) = &finished[0];
        assert_eq!(job, "server:j1");
        assert_eq!(bot, "zorp", "the bot that started the job reports it");
        assert_eq!(conversation, "chan");
        assert!(payload["content"].as_str().unwrap().contains("<@42>"));
        router.delivered(job).await;
        assert!(router.finished().await.is_empty(), "a notice is sent once");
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
