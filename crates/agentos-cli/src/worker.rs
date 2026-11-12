//! `agentos worker`: hands coding tasks to an installed coding agent
//! (Claude Code or opencode) on this machine, exposed as a small MCP
//! server over HTTP.
//!
//! A deployed AgentOS lists workers under `coding.workers` in its config
//! and routes `coding_start`, `coding_status`, `coding_result`,
//! `coding_diff` and `coding_list` to them. Each job runs in a fresh git
//! worktree of an allowlisted repository on its own branch, so the coding
//! agent never edits the checkout you work in. When the agent finishes,
//! the worker commits whatever it changed to that branch; nothing is
//! merged or pushed, and the result names the branch for a person to
//! review. The `scratch` repository is always available: an empty
//! repository per job, for work that does not belong to a project.
//!
//! Security: every request needs the bearer token; only repositories named
//! with `--repo` (and `scratch`) can be used; the worker binds to loopback
//! unless told otherwise, so reaching it from another machine goes through
//! a tunnel.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

/// Output kept per job; older bytes are dropped from the front.
const OUTPUT_CAP: usize = 64 * 1024;
/// Output returned by `coding_status`.
const STATUS_TAIL: usize = 2 * 1024;
/// Largest patch `coding_diff` returns.
const DIFF_CAP: usize = 60 * 1024;
/// The repository name that gives each job an empty repository.
const SCRATCH: &str = "scratch";
/// Author of the commit that records a job's changes.
const COMMIT_IDENTITY: [&str; 4] = [
    "-c",
    "user.name=AgentOS worker",
    "-c",
    "user.email=worker@agentos.invalid",
];

#[derive(Debug, clap::Args)]
pub struct WorkerArgs {
    /// Address to listen on. Loopback by default: reach it from another
    /// machine through an SSH or Tailscale tunnel.
    #[arg(long, default_value = "127.0.0.1:4097")]
    listen: String,
    /// A repository jobs may use, as `name=/absolute/path` (repeatable).
    /// `scratch` is always available as well.
    #[arg(long = "repo", value_parser = parse_repo)]
    repos: Vec<(String, PathBuf)>,
    /// Environment variable holding the bearer token clients must send.
    #[arg(long, default_value = "AGENTOS_WORKER_TOKEN")]
    token_env: String,
    /// Where worktrees, job records and logs live.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Longest a job may run before it is stopped.
    #[arg(long, default_value_t = 60)]
    max_minutes: u64,
    /// Jobs that may run at the same time.
    #[arg(long, default_value_t = 2)]
    max_jobs: usize,
    /// Agent used when a job names none: `claude` or `opencode`.
    #[arg(long, default_value = "claude", value_parser = ["claude", "opencode"])]
    default_agent: String,
    /// Fetch `origin`'s HEAD before each job and start from it unless the
    /// job names a base. For servers whose clones nobody updates.
    #[arg(long)]
    fetch: bool,
    /// Command line for Claude Code; the task is appended as the last
    /// argument. The default lets it edit files in its worktree without
    /// asking, and still refuses shell commands it was not granted.
    #[arg(
        long,
        default_value = "claude -p --permission-mode acceptEdits --output-format text"
    )]
    claude_cmd: String,
    /// Command line for opencode; the task is appended as the last argument.
    #[arg(long, default_value = "opencode run")]
    opencode_cmd: String,
}

fn parse_repo(value: &str) -> Result<(String, PathBuf), String> {
    let (name, path) = value
        .split_once('=')
        .ok_or_else(|| "expected name=/absolute/path".to_owned())?;
    let path = PathBuf::from(path);
    if name.is_empty() || !path.is_absolute() {
        return Err("expected name=/absolute/path".into());
    }
    if name == SCRATCH {
        return Err(format!(
            "{SCRATCH} is reserved for empty per-job repositories"
        ));
    }
    Ok((name.to_owned(), path))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum JobState {
    Running,
    Succeeded,
    Failed,
    TimedOut,
}

impl JobState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    id: String,
    repo: String,
    agent: String,
    task: String,
    branch: String,
    worktree: PathBuf,
    base: String,
    started_ms: u64,
    finished_ms: Option<u64>,
    state: JobState,
    exit_code: Option<i32>,
    /// Whether the worker committed changes to the job's branch.
    committed: bool,
    output: String,
}

struct Worker {
    repos: BTreeMap<String, PathBuf>,
    token: String,
    data_dir: PathBuf,
    max_runtime: Duration,
    max_jobs: usize,
    default_agent: String,
    fetch: bool,
    commands: HashMap<&'static str, Vec<String>>,
    jobs: Mutex<BTreeMap<String, Job>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub async fn run(args: WorkerArgs) -> Result<()> {
    let token = std::env::var(&args.token_env)
        .ok()
        .filter(|t| t.len() >= 16)
        .with_context(|| {
            format!(
                "set {} to a random token of at least 16 characters",
                args.token_env
            )
        })?;
    let mut repos = BTreeMap::new();
    for (name, path) in args.repos {
        let path = path
            .canonicalize()
            .with_context(|| format!("repo {name}: {}", path.display()))?;
        if !path.join(".git").exists() {
            bail!("repo {name}: {} is not a git checkout", path.display());
        }
        repos.insert(name, path);
    }
    let data_dir = match args.data_dir {
        Some(dir) => dir,
        None => PathBuf::from(std::env::var("HOME").context("HOME")?).join(".agentos-worker"),
    };
    std::fs::create_dir_all(data_dir.join("worktrees"))?;
    std::fs::create_dir_all(data_dir.join("jobs"))?;
    let split = |cmd: &str| {
        cmd.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let worker = Arc::new(Worker {
        repos,
        token,
        jobs: Mutex::new(load_jobs(&data_dir)),
        data_dir,
        max_runtime: Duration::from_secs(args.max_minutes.max(1) * 60),
        max_jobs: args.max_jobs.max(1),
        default_agent: args.default_agent,
        fetch: args.fetch,
        commands: HashMap::from([
            ("claude", split(&args.claude_cmd)),
            ("opencode", split(&args.opencode_cmd)),
        ]),
    });

    let app = axum::Router::new()
        .route("/mcp", axum::routing::post(handle))
        .route("/health", axum::routing::get(|| async { "ok" }))
        .with_state(worker.clone());
    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    eprintln!(
        "agentos worker listening on http://{}/mcp with repos: {}",
        listener.local_addr()?,
        worker.repo_names().join(", ")
    );
    axum::serve(listener, app).await?;
    Ok(())
}

/// Job records from earlier runs. A job still marked running was cut off
/// by a restart: its agent process is gone, so it is reported as failed.
fn load_jobs(data_dir: &Path) -> BTreeMap<String, Job> {
    let mut jobs = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(data_dir.join("jobs")) else {
        return jobs;
    };
    for entry in entries.flatten() {
        let Ok(text) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        let Ok(mut job) = serde_json::from_str::<Job>(&text) else {
            continue;
        };
        if job.state == JobState::Running {
            job.state = JobState::Failed;
            job.finished_ms = Some(now_ms());
            job.output
                .push_str("\n[the worker restarted while this job was running]");
            save_job(data_dir, &job);
        }
        jobs.insert(job.id.clone(), job);
    }
    jobs
}

fn save_job(data_dir: &Path, job: &Job) {
    let path = data_dir.join("jobs").join(format!("{}.json", job.id));
    match serde_json::to_vec_pretty(job) {
        Ok(bytes) => {
            if let Err(error) = std::fs::write(&path, bytes) {
                eprintln!("could not record job {}: {error}", job.id);
            }
        }
        Err(error) => eprintln!("could not record job {}: {error}", job.id),
    }
}

impl Worker {
    fn repo_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.repos.keys().cloned().collect();
        names.push(SCRATCH.to_owned());
        names
    }

    fn agents(&self) -> Vec<&'static str> {
        let mut agents: Vec<&'static str> = self
            .commands
            .iter()
            .filter(|(_, command)| !command.is_empty())
            .map(|(name, _)| *name)
            .collect();
        agents.sort_unstable();
        agents
    }
}

async fn handle(
    State(worker): State<Arc<Worker>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let authorized = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|token| constant_time_eq(token.as_bytes(), worker.token.as_bytes()));
    if !authorized {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    // Notifications carry no id and get no body.
    let Some(id) = id else {
        return StatusCode::ACCEPTED.into_response();
    };
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": params
                .get("protocolVersion")
                .cloned()
                .unwrap_or_else(|| json!("2025-06-18")),
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "agentos-worker", "version": env!("CARGO_PKG_VERSION") },
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_list(&worker) })),
        "tools/call" => Ok(call_tool(&worker, &params).await),
        other => Err(json!({ "code": -32601, "message": format!("unknown method {other}") })),
    };
    let body = match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(error) => json!({ "jsonrpc": "2.0", "id": id, "error": error }),
    };
    Json(body).into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn tool_list(worker: &Worker) -> Value {
    let job = json!({ "type": "object", "properties": { "job": { "type": "string" } }, "required": ["job"] });
    json!([
        {
            "name": "coding_start",
            "description": "Starts a coding task with a coding agent (Claude Code or opencode) in a fresh git worktree of one repository, on its own branch. `scratch` is an empty repository for work outside any project. Returns a job id at once; the job runs in the background and its changes are committed to the branch when it ends. Write the task as a complete brief: goal, constraints, and how to verify.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "enum": worker.repo_names() },
                    "task": { "type": "string" },
                    "agent": { "type": "string", "enum": worker.agents(), "default": worker.default_agent },
                    "base": { "type": "string", "description": "Branch or commit to start from; default the repository's current HEAD." }
                },
                "required": ["repo", "task"]
            }
        },
        {
            "name": "coding_status",
            "description": "State of a coding job (running, succeeded, failed, timed_out), elapsed time and the last lines of its output.",
            "inputSchema": job
        },
        {
            "name": "coding_result",
            "description": "Final output of a finished coding job, its branch and the change summary (git diff --stat against the base). Nothing is merged or pushed.",
            "inputSchema": job
        },
        {
            "name": "coding_diff",
            "description": "The full patch of a finished coding job against its base, capped at 60 KB.",
            "inputSchema": job
        },
        {
            "name": "coding_list",
            "description": "Lists coding jobs with their state, newest first.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn text_result(text: String, is_error: bool, structured: Option<Value>) -> Value {
    let mut result = json!({ "content": [{ "type": "text", "text": text }], "isError": is_error });
    if let Some(structured) = structured {
        result["structuredContent"] = structured;
    }
    result
}

async fn call_tool(worker: &Arc<Worker>, params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let arg = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
    let outcome = match name {
        "coding_start" => {
            start_job(worker, arg("repo"), arg("task"), arg("agent"), arg("base")).await
        }
        "coding_status" => job_view(worker, arg("job"), View::Status).await,
        "coding_result" => job_view(worker, arg("job"), View::Result).await,
        "coding_diff" => job_view(worker, arg("job"), View::Diff).await,
        "coding_list" => Ok((list_jobs(worker), None)),
        other => Err(format!("unknown tool {other}")),
    };
    match outcome {
        Ok((text, structured)) => text_result(text, false, structured),
        Err(text) => text_result(text, true, None),
    }
}

fn job_summary(job: &Job) -> Value {
    json!({
        "job": job.id,
        "state": job.state.as_str(),
        "repo": job.repo,
        "agent": job.agent,
        "branch": job.branch,
        "committed": job.committed,
    })
}

async fn start_job(
    worker: &Arc<Worker>,
    repo: Option<String>,
    task: Option<String>,
    agent: Option<String>,
    base: Option<String>,
) -> Result<(String, Option<Value>), String> {
    let repo = repo.ok_or("`repo` is required")?;
    let task = task
        .filter(|t| !t.trim().is_empty())
        .ok_or("`task` is required")?;
    let agent = agent.unwrap_or_else(|| worker.default_agent.clone());
    let command = worker
        .commands
        .get(agent.as_str())
        .filter(|c| !c.is_empty())
        .ok_or_else(|| format!("unknown agent {agent:?}; use one of {:?}", worker.agents()))?
        .clone();
    if base.as_deref().is_some_and(|b| b.starts_with('-')) {
        return Err("`base` must be a branch or commit".into());
    }
    let repo_path = match worker.repos.get(&repo) {
        Some(path) => Some(path.clone()),
        None if repo == SCRATCH => None,
        None => {
            return Err(format!(
                "unknown repo {repo:?}; allowed: {:?}",
                worker.repo_names()
            ));
        }
    };
    {
        let jobs = worker.jobs.lock().expect("jobs");
        let running = jobs
            .values()
            .filter(|j| j.state == JobState::Running)
            .count();
        if running >= worker.max_jobs {
            return Err(format!(
                "{running} jobs are already running; try again later"
            ));
        }
    }

    let id = uuid::Uuid::now_v7().simple().to_string()[..12].to_owned();
    let branch = format!("agentos/{id}");
    let worktree = worker.data_dir.join("worktrees").join(&id);
    match &repo_path {
        Some(repo_path) => {
            let base = match base {
                Some(base) => base,
                None if worker.fetch => {
                    // Whatever origin's HEAD is now: its default branch, or the
                    // commit a deploy checkout is detached at.
                    git_ok(repo_path, &["fetch", "--quiet", "origin", "HEAD"]).await?;
                    git_out(repo_path, &["rev-parse", "FETCH_HEAD"])
                        .await
                        .map(|sha| sha.trim().to_owned())
                        .filter(|sha| !sha.is_empty())
                        .ok_or("could not read the fetched origin HEAD")?
                }
                None => "HEAD".into(),
            };
            let target = worktree.to_string_lossy().into_owned();
            git_ok(
                repo_path,
                &["worktree", "add", "-b", &branch, &target, &base],
            )
            .await?;
        }
        None => {
            if base.is_some() {
                return Err("`base` does not apply to scratch jobs".into());
            }
            std::fs::create_dir_all(&worktree).map_err(|e| format!("creating scratch: {e}"))?;
            git_ok(&worktree, &["init", "-q", "-b", &branch]).await?;
            let mut commit = COMMIT_IDENTITY.to_vec();
            commit.extend(["commit", "-q", "--allow-empty", "-m", "scratch"]);
            git_ok(&worktree, &commit).await?;
        }
    }
    let base_commit = git_out(&worktree, &["rev-parse", "HEAD"])
        .await
        .unwrap_or_default();

    let job = Job {
        id: id.clone(),
        repo: repo.clone(),
        agent: agent.clone(),
        task: task.clone(),
        branch: branch.clone(),
        worktree: worktree.clone(),
        base: base_commit.trim().to_owned(),
        started_ms: now_ms(),
        finished_ms: None,
        state: JobState::Running,
        exit_code: None,
        committed: false,
        output: String::new(),
    };
    save_job(&worker.data_dir, &job);
    let summary = job_summary(&job);
    worker.jobs.lock().expect("jobs").insert(id.clone(), job);

    let worker = worker.clone();
    let job_id = id.clone();
    tokio::spawn(async move {
        let (state, code, output) = run_agent(&command, &task, &worktree, worker.max_runtime).await;
        let committed = commit_changes(&worktree, &job_id, &task).await;
        let mut jobs = worker.jobs.lock().expect("jobs");
        if let Some(job) = jobs.get_mut(&job_id) {
            job.state = state;
            job.exit_code = code;
            job.output = output;
            job.committed = committed;
            job.finished_ms = Some(now_ms());
            save_job(&worker.data_dir, job);
        }
    });
    Ok((
        format!(
            "Started job {id}: {agent} on {repo}, branch {branch}. Check it with coding_status."
        ),
        Some(summary),
    ))
}

/// Commits everything the agent left in its worktree to the job branch,
/// so the work survives the worktree and shows up in `coding_diff`.
async fn commit_changes(worktree: &Path, id: &str, task: &str) -> bool {
    let dirty = git_out(worktree, &["status", "--porcelain"])
        .await
        .is_some_and(|s| !s.trim().is_empty());
    if !dirty || git_ok(worktree, &["add", "-A"]).await.is_err() {
        return false;
    }
    let title: String = task
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(60)
        .collect();
    let message = format!("agentos job {id}: {title}");
    let mut commit = COMMIT_IDENTITY.to_vec();
    commit.extend(["commit", "-q", "--no-verify", "-m", &message]);
    git_ok(worktree, &commit).await.is_ok()
}

/// Runs the agent to completion (or the time limit) and returns its state,
/// exit code and combined output, capped to the last [`OUTPUT_CAP`] bytes.
async fn run_agent(
    command: &[String],
    task: &str,
    worktree: &Path,
    limit: Duration,
) -> (JobState, Option<i32>, String) {
    let mut child = match tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .arg(task)
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            return (
                JobState::Failed,
                None,
                format!("could not start {}: {error}", command[0]),
            );
        }
    };
    let mut stdout = child.stdout.take().expect("stdout");
    let mut stderr = child.stderr.take().expect("stderr");
    let collect = async {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let _ = tokio::join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err));
        let status = child.wait().await;
        (status, out, err)
    };
    match tokio::time::timeout(limit, collect).await {
        Ok((status, out, err)) => {
            let mut text = String::from_utf8_lossy(&out).into_owned();
            if !err.is_empty() {
                text.push_str("\n[stderr]\n");
                text.push_str(&String::from_utf8_lossy(&err));
            }
            let code = status.as_ref().ok().and_then(|s| s.code());
            let state = if status.is_ok_and(|s| s.success()) {
                JobState::Succeeded
            } else {
                JobState::Failed
            };
            (state, code, keep_tail(text, OUTPUT_CAP))
        }
        Err(_) => (
            JobState::TimedOut,
            None,
            format!("stopped after {} minutes", limit.as_secs() / 60),
        ),
    }
}

fn keep_tail(text: String, cap: usize) -> String {
    if text.len() <= cap {
        return text;
    }
    let mut start = text.len() - cap;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("[earlier output dropped]\n{}", &text[start..])
}

fn keep_head(text: String, cap: usize) -> String {
    if text.len() <= cap {
        return text;
    }
    let mut end = cap;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[patch cut at {} KB]", &text[..end], cap / 1024)
}

async fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .await
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

async fn git_ok(dir: &Path, args: &[&str]) -> Result<(), String> {
    let out = tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .await
        .map_err(|e| format!("git {}: {e}", args.first().unwrap_or(&"")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Status,
    Result,
    Diff,
}

async fn job_view(
    worker: &Worker,
    job: Option<String>,
    view: View,
) -> Result<(String, Option<Value>), String> {
    let id = job.ok_or("`job` is required")?;
    let job = worker
        .jobs
        .lock()
        .expect("jobs")
        .get(&id)
        .cloned()
        .ok_or_else(|| format!("no job {id}"))?;
    let elapsed = job.finished_ms.unwrap_or_else(now_ms) - job.started_ms;
    let mut text = format!(
        "job {} ({} on {}): {} after {}s, branch {}",
        job.id,
        job.agent,
        job.repo,
        job.state.as_str(),
        elapsed / 1000,
        job.branch
    );
    if let Some(code) = job.exit_code {
        text.push_str(&format!(", exit code {code}"));
    }
    let summary = Some(job_summary(&job));
    if view != View::Status && job.state == JobState::Running {
        return Err(format!("{text}\nStill running; use coding_status."));
    }
    match view {
        View::Status => {
            if !job.output.is_empty() {
                let tail = keep_tail(job.output.clone(), STATUS_TAIL);
                text.push_str(&format!("\nlast output:\n{tail}"));
            }
        }
        View::Result => {
            let stat = git_out(&job.worktree, &["diff", "--stat", &job.base])
                .await
                .unwrap_or_default();
            text.push_str(&format!(
                "\nworktree: {}\ntask: {}\nchanges against {}:\n{}\noutput:\n{}",
                job.worktree.display(),
                job.task,
                job.base.get(..12).unwrap_or(&job.base),
                if stat.trim().is_empty() {
                    "(none)"
                } else {
                    stat.trim_end()
                },
                job.output
            ));
        }
        View::Diff => {
            let patch = git_out(&job.worktree, &["diff", &job.base])
                .await
                .unwrap_or_default();
            if patch.trim().is_empty() {
                text.push_str("\n(no changes)");
            } else {
                text.push('\n');
                text.push_str(&keep_head(patch, DIFF_CAP));
            }
        }
    }
    Ok((text, summary))
}

fn list_jobs(worker: &Worker) -> String {
    let jobs = worker.jobs.lock().expect("jobs");
    if jobs.is_empty() {
        return "No jobs.".into();
    }
    // Ids are UUIDv7 prefixes, so reverse key order is newest first.
    jobs.values()
        .rev()
        .take(30)
        .map(|job| {
            format!(
                "{}: {} {} on {}, branch {}",
                job.id,
                job.state.as_str(),
                job.agent,
                job.repo,
                job.branch
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repos_must_be_named_absolute_paths() {
        assert!(parse_repo("agentos=/Users/x/agentos").is_ok());
        assert!(parse_repo("agentos=relative/path").is_err());
        assert!(parse_repo("/Users/x/agentos").is_err());
        assert!(parse_repo("=/Users/x").is_err());
        assert!(parse_repo("scratch=/Users/x").is_err());
    }

    #[test]
    fn output_keeps_the_tail_on_a_char_boundary() {
        let text = "é".repeat(10);
        let kept = keep_tail(text, 5);
        assert!(kept.starts_with("[earlier output dropped]"));
        assert!(kept.ends_with('é'));
        let head = keep_head("é".repeat(10), 5);
        assert!(head.starts_with("éé"));
    }

    fn stand_in_worker(repos: BTreeMap<String, PathBuf>, data: &Path) -> Arc<Worker> {
        std::fs::create_dir_all(data.join("worktrees")).unwrap();
        std::fs::create_dir_all(data.join("jobs")).unwrap();
        Arc::new(Worker {
            repos,
            token: "x".repeat(16),
            data_dir: data.to_path_buf(),
            max_runtime: Duration::from_secs(30),
            max_jobs: 1,
            default_agent: "claude".into(),
            fetch: false,
            // A stand-in agent: writes the task into a file.
            commands: HashMap::from([(
                "claude",
                vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "echo \"$0\" > done.txt; echo finished".to_owned(),
                ],
            )]),
            jobs: Mutex::new(BTreeMap::new()),
        })
    }

    async fn wait_for(worker: &Worker, id: &str) {
        for _ in 0..100 {
            let (text, _) = job_view(worker, Some(id.to_owned()), View::Status)
                .await
                .unwrap();
            if !text.contains("running") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("job {id} did not finish");
    }

    #[tokio::test]
    async fn a_job_runs_in_its_own_worktree_and_commits_to_its_branch() {
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "init",
        ]);
        let data = tempfile::tempdir().unwrap();
        let worker = stand_in_worker(
            BTreeMap::from([("demo".to_owned(), repo.path().canonicalize().unwrap())]),
            data.path(),
        );

        let (started, summary) = start_job(
            &worker,
            Some("demo".into()),
            Some("add a file".into()),
            None,
            None,
        )
        .await
        .unwrap();
        let id = summary.unwrap()["job"].as_str().unwrap().to_owned();
        assert!(started.contains(&id));
        assert!(
            start_job(&worker, Some("nope".into()), Some("x".into()), None, None)
                .await
                .is_err(),
            "unlisted repos are refused"
        );

        wait_for(&worker, &id).await;
        let (result, structured) = job_view(&worker, Some(id.clone()), View::Result)
            .await
            .unwrap();
        assert!(result.contains("succeeded"), "{result}");
        assert!(result.contains(&format!("agentos/{id}")), "{result}");
        assert!(result.contains("finished"), "{result}");
        let structured = structured.unwrap();
        assert_eq!(structured["state"], "succeeded");
        assert_eq!(structured["committed"], true);
        let (diff, _) = job_view(&worker, Some(id.clone()), View::Diff)
            .await
            .unwrap();
        assert!(diff.contains("+add a file"), "{diff}");
        let log = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["log", "--format=%s", &format!("agentos/{id}")])
            .output()
            .unwrap();
        assert!(
            String::from_utf8_lossy(&log.stdout).contains(&format!("agentos job {id}")),
            "the change is committed on the job branch"
        );
        assert!(
            !repo.path().join("done.txt").exists(),
            "the main checkout is untouched"
        );

        // A restarted worker still knows the finished job.
        let reloaded = load_jobs(data.path());
        assert_eq!(reloaded[&id].state, JobState::Succeeded);
    }

    #[tokio::test]
    async fn fetching_workers_start_from_origins_current_head() {
        let origin = tempfile::tempdir().unwrap();
        let run = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        run(origin.path(), &["init", "-q", "-b", "main"]);
        run(
            origin.path(),
            &["commit", "-q", "--allow-empty", "-m", "one"],
        );
        let clones = tempfile::tempdir().unwrap();
        let clone = clones.path().join("clone");
        run(
            clones.path(),
            &["clone", "-q", origin.path().to_str().unwrap(), "clone"],
        );
        // origin moves on after the clone was made.
        run(
            origin.path(),
            &["commit", "-q", "--allow-empty", "-m", "two"],
        );
        let head = run(origin.path(), &["rev-parse", "HEAD"]);

        let data = tempfile::tempdir().unwrap();
        let worker = stand_in_worker(
            BTreeMap::from([("demo".to_owned(), clone.canonicalize().unwrap())]),
            data.path(),
        );
        let worker = Arc::new(Worker {
            fetch: true,
            repos: worker.repos.clone(),
            token: worker.token.clone(),
            data_dir: worker.data_dir.clone(),
            max_runtime: worker.max_runtime,
            max_jobs: worker.max_jobs,
            default_agent: worker.default_agent.clone(),
            commands: worker.commands.clone(),
            jobs: Mutex::new(BTreeMap::new()),
        });
        let (_, summary) = start_job(&worker, Some("demo".into()), Some("x".into()), None, None)
            .await
            .unwrap();
        let id = summary.unwrap()["job"].as_str().unwrap().to_owned();
        wait_for(&worker, &id).await;
        let job = worker.jobs.lock().unwrap()[&id].clone();
        assert_eq!(job.base, head, "the job starts from origin's new head");
    }

    #[tokio::test]
    async fn scratch_jobs_get_an_empty_repository() {
        let data = tempfile::tempdir().unwrap();
        let worker = stand_in_worker(BTreeMap::new(), data.path());
        let (_, summary) = start_job(
            &worker,
            Some(SCRATCH.into()),
            Some("note".into()),
            None,
            None,
        )
        .await
        .unwrap();
        let id = summary.unwrap()["job"].as_str().unwrap().to_owned();
        wait_for(&worker, &id).await;
        let (diff, _) = job_view(&worker, Some(id.clone()), View::Diff)
            .await
            .unwrap();
        assert!(diff.contains("+note"), "{diff}");
    }

    #[test]
    fn interrupted_jobs_are_reported_failed_after_a_restart() {
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data.path().join("jobs")).unwrap();
        let job = Job {
            id: "abc".into(),
            repo: "demo".into(),
            agent: "claude".into(),
            task: "t".into(),
            branch: "agentos/abc".into(),
            worktree: data.path().join("w"),
            base: String::new(),
            started_ms: 1,
            finished_ms: None,
            state: JobState::Running,
            exit_code: None,
            committed: false,
            output: String::new(),
        };
        save_job(data.path(), &job);
        let jobs = load_jobs(data.path());
        assert_eq!(jobs["abc"].state, JobState::Failed);
        assert!(jobs["abc"].output.contains("restarted"));
    }
}
