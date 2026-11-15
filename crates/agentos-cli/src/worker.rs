//! `agentos worker`: hands coding tasks to an installed coding agent
//! (Claude Code or opencode) on this machine, exposed as a small MCP
//! server over HTTP.
//!
//! A deployed AgentOS lists workers under `coding.workers` in its config
//! and routes `coding_start`, `coding_status`, `coding_result`,
//! `coding_diff`, `coding_list`, `coding_reply` and `coding_cancel` to
//! them. Each job runs in a fresh git worktree of an allowlisted repository
//! on its own branch, so the coding agent never edits the checkout you work
//! in. When the agent finishes, the worker commits whatever it changed to
//! that branch; nothing is merged or pushed, and the result names the
//! branch for a person to review. `coding_reply` continues the same agent
//! session in the same worktree, so a person can answer the agent's
//! questions or ask for changes. The `scratch` repository is always
//! available: an empty repository per job, for work that does not belong
//! to a project.
//!
//! Security: every request needs the bearer token; only repositories named
//! with `--repo` (and `scratch`) can be used; the worker binds to loopback
//! unless told otherwise, so reaching it from another machine goes through
//! a tunnel. The coding agent gets an allowlisted environment (never the
//! worker token) and runs in its own process group, which is killed when
//! the job ends, times out or is cancelled.

use std::collections::{BTreeMap, HashMap};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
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
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio_util::sync::CancellationToken;

/// Output kept per job; older bytes are dropped from the front.
const OUTPUT_CAP: usize = 64 * 1024;
/// Output returned by `coding_status`.
const STATUS_TAIL: usize = 2 * 1024;
/// Largest patch `coding_diff` returns.
const DIFF_CAP: usize = 60 * 1024;
/// The agent's final text returned with the status of a finished job.
const FINAL_CAP: usize = 1500;
/// Longest single output line read at once; a longer one is split.
const LINE_CAP: u64 = 1024 * 1024;
/// The repository name that gives each job an empty repository.
const SCRATCH: &str = "scratch";
/// Author of the commit that records a job's changes.
const COMMIT_IDENTITY: [&str; 4] = [
    "-c",
    "user.name=AgentOS worker",
    "-c",
    "user.email=worker@agentos.invalid",
];
/// Time a stopped agent gets between SIGTERM and SIGKILL.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// Time the output pipes may stay open after the agent exited. A background
/// process the agent left behind can hold them; it is killed afterwards.
const DRAIN_DEADLINE: Duration = Duration::from_secs(3);
/// Longest wait for `git fetch` before a job starts.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// How often finished jobs are checked for worktree cleanup.
const CLEANUP_EVERY: Duration = Duration::from_secs(3600);

/// Shell commands Claude Code may run without asking: builds, tests and
/// local git. `git push` is deliberately absent.
const CLAUDE_ALLOWED_TOOLS: &str = "Bash(cargo *),Bash(rustc *),Bash(rustfmt *),\
Bash(npm *),Bash(pnpm *),Bash(yarn *),Bash(node *),Bash(make *),Bash(go *),Bash(gofmt *),\
Bash(pytest *),Bash(python *),Bash(python3 *),Bash(git status *),Bash(git diff *),\
Bash(git add *),Bash(git commit *),Bash(git log *),Bash(git show *),Bash(ls *),Bash(cat *),\
Bash(head *),Bash(tail *),Bash(wc *),Bash(rg *),Bash(grep *),Bash(pwd)";

/// Environment every coding agent gets from the worker's own environment.
const BASE_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "TERM",
    "TMPDIR",
    "SHELL",
    // Where both agents keep their configuration and login.
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
];
/// Model credentials and settings Claude Code needs.
const CLAUDE_ENV: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "DISABLE_AUTOUPDATER",
];
/// Model credentials and settings opencode needs.
const OPENCODE_ENV: &[&str] = &[
    "OPENCODE_CONFIG",
    "AGENTOS_OPENCODE_GO_API_KEY",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_GENERATIVE_AI_API_KEY",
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
    /// job names a base, even when that HEAD is a detached commit. Without
    /// it, a job that names no base starts from `origin/<default branch>`
    /// after a fetch, or from HEAD when the repository has no `origin`.
    #[arg(long)]
    fetch: bool,
    /// Command line for Claude Code. The worker appends `--resume <session>`
    /// for a reply, `--allowedTools` with the allowlist, `--` and the task.
    /// It must print `stream-json` so the session id can be read.
    #[arg(
        long,
        default_value = "claude -p --permission-mode acceptEdits --output-format stream-json --verbose"
    )]
    claude_cmd: String,
    /// Tools Claude Code may use without asking, comma separated (Claude
    /// Code permission rules such as `Bash(cargo *)`). Empty passes none.
    #[arg(long, value_delimiter = ',', default_value = CLAUDE_ALLOWED_TOOLS)]
    claude_allowed_tools: Vec<String>,
    /// Command line for opencode. The worker appends `--session <id>` for a
    /// reply, `--` and the task. It must print `--format json` so the
    /// session id can be read.
    #[arg(long, default_value = "opencode run --format json")]
    opencode_cmd: String,
    /// Another environment variable the coding agent may see (repeatable).
    /// The agent otherwise gets only PATH, HOME, USER, LANG, LC_*, TERM,
    /// TMPDIR, SHELL, XDG_* and its own model credentials.
    #[arg(long = "pass-env")]
    pass_env: Vec<String>,
    /// Pass SSH_AUTH_SOCK to the coding agent, so it can use the SSH agent.
    #[arg(long)]
    pass_ssh_agent: bool,
    /// Days a finished job's worktree is kept (and can take `coding_reply`)
    /// before it is removed. A branch with commits is kept.
    #[arg(long, default_value_t = 7)]
    retention_days: u64,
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
    Cancelled,
}

impl JobState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Cancelled => "cancelled",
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
    /// What the base was taken from, such as `origin/main` or `HEAD`.
    #[serde(default)]
    base_ref: String,
    started_ms: u64,
    finished_ms: Option<u64>,
    state: JobState,
    exit_code: Option<i32>,
    /// Whether the worker committed changes to the job's branch at the end
    /// of the latest turn.
    committed: bool,
    output: String,
    /// The agent's session, which `coding_reply` continues.
    #[serde(default)]
    session_id: Option<String>,
    /// The agent's final answer in the latest turn.
    #[serde(default)]
    result: Option<String>,
    /// Tool calls the agent was refused in the latest turn.
    #[serde(default)]
    denied: Vec<String>,
    /// 1 for the first run, one more for every reply.
    #[serde(default)]
    turns: u32,
    #[serde(default)]
    turn_started_ms: u64,
    /// Process group of the running agent, killed if the worker restarts.
    #[serde(default)]
    pgid: Option<i32>,
    /// The agent's program, to recognize its process group after a restart.
    #[serde(default)]
    program: Option<String>,
    /// The worktree was removed after the retention period.
    #[serde(default)]
    cleaned: bool,
    #[serde(skip)]
    cancel: Option<CancellationToken>,
}

struct Worker {
    repos: BTreeMap<String, PathBuf>,
    token: String,
    token_env: String,
    data_dir: PathBuf,
    max_runtime: Duration,
    max_jobs: usize,
    default_agent: String,
    fetch: bool,
    commands: HashMap<&'static str, Vec<String>>,
    claude_allowed_tools: Vec<String>,
    pass_env: Vec<String>,
    pass_ssh_agent: bool,
    retention: Duration,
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
        token_env: args.token_env,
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
        claude_allowed_tools: args
            .claude_allowed_tools
            .into_iter()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .collect(),
        pass_env: args.pass_env,
        pass_ssh_agent: args.pass_ssh_agent,
        retention: Duration::from_secs(args.retention_days * 24 * 3600),
    });

    let cleaner = worker.clone();
    tokio::spawn(async move {
        loop {
            cleanup(&cleaner, now_ms()).await;
            tokio::time::sleep(CLEANUP_EVERY).await;
        }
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
/// by a restart: its agent's process group is killed if it is still alive,
/// and the job is reported as failed.
fn load_jobs(data_dir: &Path) -> BTreeMap<String, Job> {
    let mut jobs = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(data_dir.join("jobs")) else {
        return jobs;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_record = path.extension().is_some_and(|e| e == "json")
            && !path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'));
        if !is_record {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(mut job) = serde_json::from_str::<Job>(&text) else {
            continue;
        };
        if job.state == JobState::Running {
            let killed = kill_stale_group(&job);
            job.state = JobState::Failed;
            job.finished_ms = Some(now_ms());
            job.pgid = None;
            job.output
                .push_str("\n[the worker restarted while this job was running]");
            if killed {
                job.output
                    .push_str("\n[its leftover agent processes were stopped]");
            }
            save_job(data_dir, &job);
        }
        jobs.insert(job.id.clone(), job);
    }
    jobs
}

/// Kills the process group a job recorded, but only when the group's
/// leader still looks like the job's agent: after a reboot the number may
/// belong to something else.
fn kill_stale_group(job: &Job) -> bool {
    let (Some(pgid), Some(program)) = (job.pgid, job.program.as_deref()) else {
        return false;
    };
    if pgid <= 1 || !group_alive(pgid) {
        return false;
    }
    let name = Path::new(program)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| program.to_owned());
    match process_command(pgid) {
        Some(command) if command.contains(&name) => {
            signal_group(pgid, libc::SIGKILL);
            true
        }
        _ => false,
    }
}

fn group_alive(pgid: i32) -> bool {
    // SAFETY: signal 0 only checks that the group exists.
    unsafe { libc::killpg(pgid, 0) == 0 }
}

fn signal_group(pgid: i32, signal: i32) {
    // SAFETY: killpg has no memory effects; a missing group returns ESRCH.
    let _ = unsafe { libc::killpg(pgid, signal) };
}

/// The command line of a process, from /proc on Linux or `ps` elsewhere.
fn process_command(pid: i32) -> Option<String> {
    if let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        let text: Vec<u8> = bytes
            .into_iter()
            .map(|b| if b == 0 { b' ' } else { b })
            .collect();
        return Some(String::from_utf8_lossy(&text).into_owned());
    }
    let out = std::process::Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

/// Writes a job record atomically: a temporary file renamed over the old
/// one, so a crash never leaves half a record.
fn save_job(data_dir: &Path, job: &Job) {
    let dir = data_dir.join("jobs");
    let path = dir.join(format!("{}.json", job.id));
    let temp = dir.join(format!(".{}.json.tmp", job.id));
    let written = serde_json::to_vec_pretty(job)
        .map_err(std::io::Error::other)
        .and_then(|bytes| std::fs::write(&temp, bytes))
        .and_then(|()| std::fs::rename(&temp, &path));
    if let Err(error) = written {
        eprintln!("could not record job {}: {error}", job.id);
    }
}

fn log_path(data_dir: &Path, id: &str) -> PathBuf {
    data_dir.join("jobs").join(format!("{id}.log"))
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

    /// The agent's command line up to the prompt: the configured command,
    /// the session to resume, the tool allowlist and `--`, so a prompt that
    /// starts with `-` is never read as a flag.
    fn agent_args(&self, agent: &str, resume: Option<&str>) -> Vec<String> {
        let mut args = self.commands.get(agent).cloned().unwrap_or_default();
        if let Some(session) = resume {
            let flag = if agent == "claude" {
                "--resume"
            } else {
                "--session"
            };
            args.extend([flag.to_owned(), session.to_owned()]);
        }
        // `--allowedTools` takes several values, so it goes last.
        if agent == "claude" && !self.claude_allowed_tools.is_empty() {
            args.push("--allowedTools".into());
            args.extend(self.claude_allowed_tools.iter().cloned());
        }
        args.push("--".into());
        args
    }

    fn agent_env(&self, agent: &str) -> Vec<(String, String)> {
        agent_env(
            agent,
            &self.pass_env,
            self.pass_ssh_agent,
            &self.token_env,
            std::env::vars(),
        )
    }
}

/// The environment a coding agent runs with: an allowlist taken from
/// `source`. The worker's token never passes, even when named.
fn agent_env(
    agent: &str,
    extra: &[String],
    ssh_agent: bool,
    token_env: &str,
    source: impl Iterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    let credentials = if agent == "claude" {
        CLAUDE_ENV
    } else {
        OPENCODE_ENV
    };
    let allowed = |name: &str| {
        BASE_ENV.contains(&name)
            || name.starts_with("LC_")
            || credentials.contains(&name)
            || extra.iter().any(|e| e == name)
            || (ssh_agent && name == "SSH_AUTH_SOCK")
    };
    source
        .filter(|(name, _)| name != token_env && name != "AGENTOS_WORKER_TOKEN" && allowed(name))
        .collect()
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
                    "base": { "type": "string", "description": "Branch or commit to start from; default origin's default branch after a fetch (HEAD when there is no origin)." }
                },
                "required": ["repo", "task"]
            }
        },
        {
            "name": "coding_status",
            "description": "State of a coding job (running, succeeded, failed, timed_out, cancelled), elapsed time and the last lines of its output, also while it runs.",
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
        },
        {
            "name": "coding_reply",
            "description": "Sends a follow-up message to the agent of a job that is not running, continuing the same agent session in the same worktree and branch. Use it to answer the agent's questions or ask for changes. The job runs again; its changes are committed when it ends.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "job": { "type": "string" },
                    "message": { "type": "string" }
                },
                "required": ["job", "message"]
            }
        },
        {
            "name": "coding_cancel",
            "description": "Stops a running coding job and its processes. Nothing is committed; the worktree keeps what the agent changed, and coding_reply can continue the session.",
            "inputSchema": job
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
        "coding_reply" => reply_job(worker, arg("job"), arg("message")).await,
        "coding_cancel" => cancel_job(worker, arg("job")).await,
        other => Err(format!("unknown tool {other}")),
    };
    match outcome {
        Ok((text, structured)) => text_result(text, false, structured),
        Err(text) => text_result(text, true, None),
    }
}

fn job_summary(job: &Job) -> Value {
    let elapsed = job
        .finished_ms
        .unwrap_or_else(now_ms)
        .saturating_sub(turn_start(job));
    json!({
        "job": job.id,
        "state": job.state.as_str(),
        "repo": job.repo,
        "agent": job.agent,
        "branch": job.branch,
        "base": job.base_ref,
        "committed": job.committed,
        "exit_code": job.exit_code,
        "turn": job.turns.max(1),
        "elapsed_s": elapsed / 1000,
        "denied": job.denied.len(),
    })
}

fn turn_start(job: &Job) -> u64 {
    if job.turn_started_ms > 0 {
        job.turn_started_ms
    } else {
        job.started_ms
    }
}

/// Counts running jobs and, when under the limit, runs `reserve` while the
/// same lock is held, so two concurrent requests cannot both take the last
/// slot.
fn with_free_slot<T>(
    worker: &Worker,
    reserve: impl FnOnce(&mut BTreeMap<String, Job>) -> Result<T, String>,
) -> Result<T, String> {
    let mut jobs = worker.jobs.lock().expect("jobs");
    let running = jobs
        .values()
        .filter(|j| j.state == JobState::Running)
        .count();
    if running >= worker.max_jobs {
        return Err(format!(
            "{running} jobs are already running; try again later"
        ));
    }
    reserve(&mut jobs)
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
    if !worker
        .commands
        .get(agent.as_str())
        .is_some_and(|c| !c.is_empty())
    {
        return Err(format!(
            "unknown agent {agent:?}; use one of {:?}",
            worker.agents()
        ));
    }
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
    if repo_path.is_none() && base.is_some() {
        return Err("`base` does not apply to scratch jobs".into());
    }

    let id = uuid::Uuid::now_v7().simple().to_string()[..12].to_owned();
    let branch = format!("agentos/{id}");
    let worktree = worker.data_dir.join("worktrees").join(&id);
    let cancel = CancellationToken::new();
    let now = now_ms();
    // The slot is taken before any git command runs.
    with_free_slot(worker, |jobs| {
        jobs.insert(
            id.clone(),
            Job {
                id: id.clone(),
                repo: repo.clone(),
                agent: agent.clone(),
                task: task.clone(),
                branch: branch.clone(),
                worktree: worktree.clone(),
                base: String::new(),
                base_ref: String::new(),
                started_ms: now,
                finished_ms: None,
                state: JobState::Running,
                exit_code: None,
                committed: false,
                output: String::new(),
                session_id: None,
                result: None,
                denied: Vec::new(),
                turns: 1,
                turn_started_ms: now,
                pgid: None,
                program: None,
                cleaned: false,
                cancel: Some(cancel.clone()),
            },
        );
        Ok(())
    })?;

    let prepared = prepare_worktree(worker, repo_path.as_deref(), base, &branch, &worktree).await;
    let (base_ref, note) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            worker.jobs.lock().expect("jobs").remove(&id);
            return Err(error);
        }
    };
    let base_commit = git_out(&worktree, &["rev-parse", "HEAD"])
        .await
        .unwrap_or_default();

    let summary = {
        let mut jobs = worker.jobs.lock().expect("jobs");
        let job = jobs.get_mut(&id).expect("reserved job");
        job.base = base_commit.trim().to_owned();
        job.base_ref = base_ref.clone();
        save_job(&worker.data_dir, job);
        job_summary(job)
    };
    spawn_turn(worker.clone(), id.clone(), task, None, cancel);
    let short = base_commit.get(..12).unwrap_or(base_commit.trim());
    Ok((
        format!(
            "Started job {id}: {agent} on {repo} from {base_ref} ({short}), branch {branch}. \
             Check it with coding_status.{}",
            note.map(|n| format!(" Note: {n}")).unwrap_or_default()
        ),
        Some(summary),
    ))
}

/// Creates the job's worktree and returns what its base was taken from,
/// plus a note when the fetch failed and an older state was used.
async fn prepare_worktree(
    worker: &Worker,
    repo_path: Option<&Path>,
    base: Option<String>,
    branch: &str,
    worktree: &Path,
) -> Result<(String, Option<String>), String> {
    let Some(repo_path) = repo_path else {
        std::fs::create_dir_all(worktree).map_err(|e| format!("creating scratch: {e}"))?;
        git_ok(worktree, &["init", "-q", "-b", branch]).await?;
        let mut commit = COMMIT_IDENTITY.to_vec();
        commit.extend(["commit", "-q", "--allow-empty", "-m", "scratch"]);
        git_ok(worktree, &commit).await?;
        return Ok((SCRATCH.to_owned(), None));
    };
    let (start, label, note) = match base {
        Some(base) => (base.clone(), base, None),
        None if worker.fetch => {
            // Whatever origin's HEAD is now: its default branch, or the
            // commit a deploy checkout is detached at.
            git_timed(repo_path, &["fetch", "--quiet", "origin", "HEAD"]).await?;
            let sha = git_out(repo_path, &["rev-parse", "FETCH_HEAD"])
                .await
                .map(|sha| sha.trim().to_owned())
                .filter(|sha| !sha.is_empty())
                .ok_or("could not read the fetched origin HEAD")?;
            (sha, "origin HEAD".to_owned(), None)
        }
        None => default_base(repo_path).await,
    };
    let target = worktree.to_string_lossy().into_owned();
    git_ok(
        repo_path,
        &["worktree", "add", "-b", branch, &target, &start],
    )
    .await?;
    Ok((label, note))
}

/// `origin/<default branch>` after a fetch, or HEAD when the repository
/// has no `origin` or its default branch is unknown.
async fn default_base(repo: &Path) -> (String, String, Option<String>) {
    if git_out(repo, &["remote", "get-url", "origin"])
        .await
        .is_none()
    {
        return ("HEAD".into(), "HEAD".into(), None);
    }
    let note = git_timed(repo, &["fetch", "--quiet", "origin"])
        .await
        .err()
        .map(|e| format!("{e}; started from the last fetched state"));
    let symbolic = git_out(
        repo,
        &[
            "symbolic-ref",
            "--quiet",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
    )
    .await
    .map(|s| s.trim().to_owned())
    .filter(|s| !s.is_empty());
    let mut candidates: Vec<String> = symbolic.into_iter().collect();
    candidates.extend(["origin/main".to_owned(), "origin/master".to_owned()]);
    for candidate in candidates {
        let commit = format!("{candidate}^{{commit}}");
        if git_out(repo, &["rev-parse", "--verify", "--quiet", &commit])
            .await
            .is_some()
        {
            return (candidate.clone(), candidate, note);
        }
    }
    ("HEAD".into(), "HEAD".into(), note)
}

/// Continues a finished job's agent session with a new message.
async fn reply_job(
    worker: &Arc<Worker>,
    job: Option<String>,
    message: Option<String>,
) -> Result<(String, Option<Value>), String> {
    let id = job.ok_or("`job` is required")?;
    let message = message
        .filter(|m| !m.trim().is_empty())
        .ok_or("`message` is required")?;
    let cancel = CancellationToken::new();
    let (turn, session, summary) = {
        // Checked before the slot, so the error names the real problem.
        let jobs = worker.jobs.lock().expect("jobs");
        let job = jobs.get(&id).ok_or_else(|| format!("no job {id}"))?;
        if job.state == JobState::Running {
            return Err(format!(
                "job {id} is still running; wait for it to end or cancel it"
            ));
        }
        if job.cleaned || !job.worktree.exists() {
            return Err(format!(
                "job {id}'s worktree was removed after the retention period; start a new job \
                 with base {}",
                job.branch
            ));
        }
        if job.session_id.is_none() {
            return Err(format!(
                "job {id} recorded no agent session, so it cannot be continued; start a new job \
                 with base {}",
                job.branch
            ));
        }
        drop(jobs);
        with_free_slot(worker, |jobs| {
            let job = jobs.get_mut(&id).ok_or_else(|| format!("no job {id}"))?;
            if job.state == JobState::Running {
                return Err(format!("job {id} is already running"));
            }
            let session = job.session_id.clone().unwrap_or_default();
            job.state = JobState::Running;
            job.finished_ms = None;
            job.exit_code = None;
            job.committed = false;
            job.result = None;
            job.denied.clear();
            job.turns = job.turns.max(1) + 1;
            job.turn_started_ms = now_ms();
            job.cancel = Some(cancel.clone());
            save_job(&worker.data_dir, job);
            Ok((job.turns, session, job_summary(job)))
        })?
    };
    spawn_turn(worker.clone(), id.clone(), message, Some(session), cancel);
    Ok((
        format!(
            "Job {id} continues (turn {turn}) in the same agent session and worktree. Check it \
             with coding_status."
        ),
        Some(summary),
    ))
}

/// Stops a running job and waits briefly until it is recorded as cancelled.
async fn cancel_job(
    worker: &Arc<Worker>,
    job: Option<String>,
) -> Result<(String, Option<Value>), String> {
    let id = job.ok_or("`job` is required")?;
    let token = {
        let jobs = worker.jobs.lock().expect("jobs");
        let job = jobs.get(&id).ok_or_else(|| format!("no job {id}"))?;
        if job.state != JobState::Running {
            return Err(format!("job {id} is not running ({})", job.state.as_str()));
        }
        job.cancel
            .clone()
            .ok_or_else(|| format!("job {id} is already finishing"))?
    };
    token.cancel();
    let deadline =
        tokio::time::Instant::now() + KILL_GRACE + DRAIN_DEADLINE + Duration::from_secs(5);
    loop {
        let state = worker.jobs.lock().expect("jobs").get(&id).map(|j| j.state);
        if state != Some(JobState::Running) || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (text, summary) = job_view(worker, Some(id), View::Status).await?;
    Ok((
        format!(
            "{text}\nNothing was committed for this turn. The worktree keeps what the agent \
             changed; coding_reply can continue the session."
        ),
        summary,
    ))
}

/// Runs one turn of a job in the background: the first task, or a reply
/// that resumes `session`.
fn spawn_turn(
    worker: Arc<Worker>,
    id: String,
    prompt: String,
    session: Option<String>,
    cancel: CancellationToken,
) {
    tokio::spawn(async move {
        let Some((agent, worktree, turn)) = worker
            .jobs
            .lock()
            .expect("jobs")
            .get(&id)
            .map(|j| (j.agent.clone(), j.worktree.clone(), j.turns.max(1)))
        else {
            return;
        };
        let args = worker.agent_args(&agent, session.as_deref());
        let env = worker.agent_env(&agent);
        let log = log_path(&worker.data_dir, &id);
        append_log(
            &log,
            &format!(
                "=== turn {turn}: {} ===",
                prompt.lines().next().unwrap_or_default()
            ),
        );
        let on_spawn = |pgid: i32| {
            let mut jobs = worker.jobs.lock().expect("jobs");
            if let Some(job) = jobs.get_mut(&id) {
                job.pgid = Some(pgid);
                job.program = args.first().cloned();
                save_job(&worker.data_dir, job);
            }
        };
        let outcome = run_agent(
            &args,
            &prompt,
            &worktree,
            &env,
            worker.max_runtime,
            &cancel,
            &log,
            on_spawn,
        )
        .await;
        let committed = if outcome.state == JobState::Cancelled {
            false
        } else {
            let title = if turn > 1 {
                format!("reply {turn}: {prompt}")
            } else {
                prompt.clone()
            };
            commit_changes(&worktree, &id, &title).await
        };
        let mut jobs = worker.jobs.lock().expect("jobs");
        if let Some(job) = jobs.get_mut(&id) {
            job.state = outcome.state;
            job.exit_code = outcome.code;
            job.output = outcome.output;
            job.result = outcome.result;
            job.denied = outcome.denied;
            if outcome.session_id.is_some() {
                job.session_id = outcome.session_id;
            }
            job.committed = committed;
            job.finished_ms = Some(now_ms());
            job.pgid = None;
            job.cancel = None;
            save_job(&worker.data_dir, job);
        }
    });
}

fn append_log(path: &Path, line: &str) {
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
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

/// What one agent run produced.
struct Outcome {
    state: JobState,
    code: Option<i32>,
    output: String,
    session_id: Option<String>,
    result: Option<String>,
    denied: Vec<String>,
}

/// The last [`OUTPUT_CAP`] bytes of a run's readable output, with the
/// session id and final answer read from the agent's JSON events.
struct Progress {
    tail: String,
    dropped: bool,
    log: Option<std::fs::File>,
    session_id: Option<String>,
    result: Option<String>,
    last_text: Option<String>,
    is_error: bool,
    denied: Vec<String>,
}

impl Progress {
    fn new(log: &Path) -> Self {
        Self {
            tail: String::new(),
            dropped: false,
            log: std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log)
                .ok(),
            session_id: None,
            result: None,
            last_text: None,
            is_error: false,
            denied: Vec::new(),
        }
    }

    fn record(&mut self, line: &str, stderr: bool) {
        let rendered = if stderr {
            Some(format!("[stderr] {line}"))
        } else {
            self.parse(line)
        };
        if let Some(text) = rendered {
            self.write(&text);
        }
    }

    fn write(&mut self, text: &str) {
        if let Some(log) = self.log.as_mut() {
            let _ = writeln!(log, "{text}");
        }
        self.tail.push_str(text);
        self.tail.push('\n');
        // Trimmed in batches, so each line does not shift the buffer.
        if self.tail.len() > OUTPUT_CAP * 2 {
            let mut start = self.tail.len() - OUTPUT_CAP;
            while !self.tail.is_char_boundary(start) {
                start += 1;
            }
            self.tail.drain(..start);
            self.dropped = true;
        }
    }

    /// Reads one stdout line: a Claude Code `stream-json` or opencode
    /// `--format json` event, or plain text, which is kept as it is.
    fn parse(&mut self, line: &str) -> Option<String> {
        let event = match serde_json::from_str::<Value>(line) {
            Ok(event) if event.is_object() => event,
            _ => return (!line.trim().is_empty()).then(|| line.to_owned()),
        };
        if let Some(id) = event
            .get("session_id")
            .or_else(|| event.get("sessionID"))
            .and_then(Value::as_str)
        {
            self.session_id = Some(id.to_owned());
        }
        match event.get("type").and_then(Value::as_str) {
            // Claude Code: one assistant message with text and tool calls.
            Some("assistant") => {
                let mut lines = Vec::new();
                for block in event
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    match block.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                self.last_text = Some(text.to_owned());
                                lines.push(text.to_owned());
                            }
                        }
                        Some("tool_use") => lines.push(format!(
                            "[tool] {} {}",
                            block.get("name").and_then(Value::as_str).unwrap_or("?"),
                            tool_brief(block.get("input"))
                        )),
                        _ => {}
                    }
                }
                (!lines.is_empty()).then(|| lines.join("\n"))
            }
            // Claude Code: the run's final answer and refused tool calls.
            Some("result") => {
                self.result = event
                    .get("result")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                self.is_error = event
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                for denial in event
                    .get("permission_denials")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    self.denied.push(format!(
                        "{} {}",
                        denial
                            .get("tool_name")
                            .and_then(Value::as_str)
                            .unwrap_or("?"),
                        tool_brief(denial.get("tool_input"))
                    ));
                }
                let mut lines = Vec::new();
                if self.is_error {
                    lines.push(format!(
                        "[error] {}",
                        event
                            .get("subtype")
                            .and_then(Value::as_str)
                            .unwrap_or("the agent reported an error")
                    ));
                }
                lines.extend(self.denied.iter().map(|d| format!("[denied] {d}")));
                (!lines.is_empty()).then(|| lines.join("\n"))
            }
            // opencode: text parts, tool parts and errors.
            Some("text") => {
                let text = event
                    .pointer("/part/text")
                    .and_then(Value::as_str)?
                    .to_owned();
                self.last_text = Some(text.clone());
                Some(text)
            }
            Some("tool_use") => Some(format!(
                "[tool] {} {}",
                event
                    .pointer("/part/tool")
                    .and_then(Value::as_str)
                    .unwrap_or("?"),
                tool_brief(event.pointer("/part/state/input"))
            )),
            Some("error") => {
                self.is_error = true;
                let message = event
                    .pointer("/error/message")
                    .or_else(|| event.pointer("/error/data/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("the agent reported an error");
                Some(format!("[error] {message}"))
            }
            _ => None,
        }
    }
}

/// A short description of a tool call's input: its command or path.
fn tool_brief(input: Option<&Value>) -> String {
    let Some(input) = input else {
        return String::new();
    };
    let text = ["command", "file_path", "filePath", "path", "pattern", "url"]
        .iter()
        .find_map(|key| input.get(key).and_then(Value::as_str))
        .map(str::to_owned)
        .unwrap_or_default();
    let mut brief: String = text.chars().take(200).collect();
    if brief.len() < text.len() {
        brief.push_str("...");
    }
    brief
}

async fn read_stream<R: AsyncRead + Unpin>(
    reader: Option<R>,
    progress: Arc<Mutex<Progress>>,
    stderr: bool,
) {
    let Some(reader) = reader else {
        return;
    };
    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    loop {
        line.clear();
        match (&mut reader)
            .take(LINE_CAP)
            .read_until(b'\n', &mut line)
            .await
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let text = String::from_utf8_lossy(&line);
        progress
            .lock()
            .expect("progress")
            .record(text.trim_end_matches(['\n', '\r']), stderr);
    }
}

/// Runs the agent to completion, the time limit or cancellation. The agent
/// gets its own process group and only `env`; output streams into `log` and
/// a bounded tail. Once the agent exits, its pipes get [`DRAIN_DEADLINE`]
/// and then whatever is left of its process group is killed.
#[allow(clippy::too_many_arguments)]
async fn run_agent(
    args: &[String],
    prompt: &str,
    worktree: &Path,
    env: &[(String, String)],
    limit: Duration,
    cancel: &CancellationToken,
    log: &Path,
    on_spawn: impl FnOnce(i32),
) -> Outcome {
    let failed = |output: String| Outcome {
        state: JobState::Failed,
        code: None,
        output,
        session_id: None,
        result: None,
        denied: Vec::new(),
    };
    let Some(program) = args.first() else {
        return failed("no agent command configured".into());
    };
    let mut command = tokio::process::Command::new(program);
    command
        .args(&args[1..])
        .arg(prompt)
        .current_dir(worktree)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let message = format!("could not start {program}: {error}");
            append_log(log, &message);
            return failed(message);
        }
    };
    let pgid = child.id().map(|pid| pid as i32);
    if let Some(pgid) = pgid {
        on_spawn(pgid);
    }
    let progress = Arc::new(Mutex::new(Progress::new(log)));
    let mut readers = [
        tokio::spawn(read_stream(child.stdout.take(), progress.clone(), false)),
        tokio::spawn(read_stream(child.stderr.take(), progress.clone(), true)),
    ];

    let ended = tokio::select! {
        status = child.wait() => Ok(status.ok()),
        _ = tokio::time::sleep(limit) => Err(JobState::TimedOut),
        _ = cancel.cancelled() => Err(JobState::Cancelled),
    };
    let (stopped, status) = match ended {
        Ok(status) => (None, status),
        Err(state) => (Some(state), stop(&mut child, pgid).await),
    };
    let drain = async {
        for reader in readers.iter_mut() {
            let _ = reader.await;
        }
    };
    let _ = tokio::time::timeout(DRAIN_DEADLINE, drain).await;
    for reader in &readers {
        reader.abort();
    }
    // The job is over: nothing it started may keep running.
    if let Some(pgid) = pgid {
        signal_group(pgid, libc::SIGKILL);
    }

    let mut progress = progress.lock().expect("progress");
    match stopped {
        Some(JobState::TimedOut) => {
            let line = format!("[stopped after {} minutes]", limit.as_secs() / 60);
            progress.write(&line);
        }
        Some(_) => progress.write("[cancelled]"),
        None => {}
    }
    let code = status.and_then(|s| s.code());
    let state = match stopped {
        Some(state) => state,
        None if status.is_some_and(|s| s.success()) && !progress.is_error => JobState::Succeeded,
        None => JobState::Failed,
    };
    let output = if progress.dropped {
        format!("[earlier output dropped]\n{}", progress.tail)
    } else {
        progress.tail.clone()
    };
    Outcome {
        state,
        code,
        output: keep_tail(output, OUTPUT_CAP),
        session_id: progress.session_id.clone(),
        result: progress
            .result
            .clone()
            .or_else(|| progress.last_text.clone()),
        denied: std::mem::take(&mut progress.denied),
    }
}

/// SIGTERM to the agent's group, then SIGKILL after [`KILL_GRACE`].
async fn stop(
    child: &mut tokio::process::Child,
    pgid: Option<i32>,
) -> Option<std::process::ExitStatus> {
    let Some(pgid) = pgid else {
        let _ = child.kill().await;
        return child.wait().await.ok();
    };
    signal_group(pgid, libc::SIGTERM);
    if let Ok(status) = tokio::time::timeout(KILL_GRACE, child.wait()).await {
        return status.ok();
    }
    signal_group(pgid, libc::SIGKILL);
    child.wait().await.ok()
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

/// The last `cap` bytes of a job's log.
fn read_log_tail(path: &Path, cap: usize) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(cap as u64);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    Some(if start > 0 {
        format!("[earlier output dropped]\n{text}")
    } else {
        text
    })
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

/// A git command that talks to a remote: never prompts, and is stopped
/// after [`FETCH_TIMEOUT`].
async fn git_timed(dir: &Path, args: &[&str]) -> Result<(), String> {
    let run = tokio::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let name = args.first().unwrap_or(&"");
    match tokio::time::timeout(FETCH_TIMEOUT, run).await {
        Err(_) => Err(format!(
            "git {name} gave no answer in {}s",
            FETCH_TIMEOUT.as_secs()
        )),
        Ok(Err(error)) => Err(format!("git {name}: {error}")),
        Ok(Ok(out)) if out.status.success() => Ok(()),
        Ok(Ok(out)) => Err(format!(
            "git {name} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

/// Where to read a job's changes: its worktree, or the repository once the
/// worktree was cleaned up. The second value is the revision to compare
/// with the base (`None` compares the working tree).
fn change_source<'a>(worker: &'a Worker, job: &'a Job) -> Option<(&'a Path, Option<&'a str>)> {
    if job.worktree.exists() {
        return Some((job.worktree.as_path(), None));
    }
    worker
        .repos
        .get(&job.repo)
        .map(|repo| (repo.as_path(), Some(job.branch.as_str())))
}

async fn git_changes(worker: &Worker, job: &Job, stat: bool) -> Option<String> {
    let (dir, rev) = change_source(worker, job)?;
    let mut args = vec!["diff"];
    if stat {
        args.push("--stat");
    }
    args.push(&job.base);
    args.extend(rev);
    git_out(dir, &args).await
}

/// Commits on the job's branch since its base.
async fn commit_count(worker: &Worker, job: &Job) -> Option<u64> {
    if job.base.is_empty() {
        return None;
    }
    let (dir, rev) = change_source(worker, job)?;
    let range = format!("{}..{}", job.base, rev.unwrap_or("HEAD"));
    git_out(dir, &["rev-list", "--count", &range])
        .await
        .and_then(|n| n.trim().parse().ok())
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
    let elapsed = job
        .finished_ms
        .unwrap_or_else(now_ms)
        .saturating_sub(turn_start(&job));
    let mut text = format!(
        "job {} ({} on {}): {} after {}s, turn {}, branch {}",
        job.id,
        job.agent,
        job.repo,
        job.state.as_str(),
        elapsed / 1000,
        job.turns.max(1),
        job.branch
    );
    if let Some(code) = job.exit_code {
        text.push_str(&format!(", exit code {code}"));
    }
    let mut summary = job_summary(&job);
    if view != View::Status && job.state == JobState::Running {
        return Err(format!("{text}\nStill running; use coding_status."));
    }
    if !job.denied.is_empty() {
        text.push_str(&format!(
            "\nthe agent was refused {} tool call(s): {}",
            job.denied.len(),
            job.denied.join("; ")
        ));
    }
    match view {
        View::Status => {
            if job.state != JobState::Running {
                // What a completion notice needs, in one call.
                let commits = commit_count(worker, &job).await;
                let stat = git_changes(worker, &job, true).await.unwrap_or_default();
                let last = job
                    .result
                    .clone()
                    .filter(|r| !r.trim().is_empty())
                    .unwrap_or_else(|| keep_tail(job.output.clone(), FINAL_CAP));
                summary["commits"] = json!(commits);
                summary["diff_stat"] = json!(stat.trim_end());
                summary["final"] = json!(keep_tail(last, FINAL_CAP));
                if let Some(result) = job.result.as_deref().filter(|r| !r.trim().is_empty()) {
                    text.push_str(&format!(
                        "\nagent's answer:\n{}",
                        keep_tail(result.to_owned(), FINAL_CAP)
                    ));
                }
            }
            let tail = read_log_tail(&log_path(&worker.data_dir, &job.id), STATUS_TAIL)
                .filter(|t| !t.trim().is_empty())
                .or_else(|| {
                    (!job.output.is_empty()).then(|| keep_tail(job.output.clone(), STATUS_TAIL))
                });
            if let Some(tail) = tail {
                text.push_str(&format!("\nlast output:\n{tail}"));
            }
        }
        View::Result => {
            let stat = git_changes(worker, &job, true).await.unwrap_or_default();
            text.push_str(&format!(
                "\nbase: {}\nworktree: {}\ntask: {}\nchanges against {}:\n{}",
                if job.base_ref.is_empty() {
                    "HEAD"
                } else {
                    &job.base_ref
                },
                if job.cleaned {
                    "(removed after the retention period)".to_owned()
                } else {
                    job.worktree.display().to_string()
                },
                job.task,
                job.base.get(..12).unwrap_or(&job.base),
                if stat.trim().is_empty() {
                    "(none)"
                } else {
                    stat.trim_end()
                },
            ));
            if let Some(result) = job.result.as_deref() {
                text.push_str(&format!("\nagent's answer:\n{result}"));
            }
            text.push_str(&format!("\noutput:\n{}", job.output));
        }
        View::Diff => {
            let patch = git_changes(worker, &job, false).await.unwrap_or_default();
            if patch.trim().is_empty() {
                text.push_str("\n(no changes)");
            } else {
                text.push('\n');
                text.push_str(&keep_head(patch, DIFF_CAP));
            }
        }
    }
    Ok((text, Some(summary)))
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

/// Removes the worktrees of jobs that finished more than the retention
/// period ago. A branch with commits is kept (scratch repositories with
/// commits are kept whole, since the directory is the only copy); a branch
/// without commits is deleted. Running jobs and jobs inside the retention
/// period, which can still take `coding_reply`, are never touched.
async fn cleanup(worker: &Worker, now: u64) {
    let retention = worker.retention.as_millis() as u64;
    let due: Vec<Job> = {
        let mut jobs = worker.jobs.lock().expect("jobs");
        let mut due = Vec::new();
        for job in jobs.values_mut() {
            let expired = job.state != JobState::Running
                && !job.cleaned
                && job
                    .finished_ms
                    .is_some_and(|f| now.saturating_sub(f) >= retention);
            if expired {
                // Marked first, so a reply cannot start while it is removed.
                job.cleaned = true;
                save_job(&worker.data_dir, job);
                due.push(job.clone());
            }
        }
        due
    };
    for job in &due {
        let commits = commit_count(worker, job).await;
        match worker.repos.get(&job.repo) {
            Some(repo) => {
                if job.worktree.exists() {
                    let target = job.worktree.to_string_lossy().into_owned();
                    if let Err(error) =
                        git_ok(repo, &["worktree", "remove", "--force", &target]).await
                    {
                        eprintln!("cleanup of job {}: {error}", job.id);
                        let _ = std::fs::remove_dir_all(&job.worktree);
                    }
                }
                if commits == Some(0) {
                    let _ = git_ok(repo, &["branch", "-D", &job.branch]).await;
                }
            }
            None if job.repo == SCRATCH && commits == Some(0) => {
                let _ = std::fs::remove_dir_all(&job.worktree);
            }
            None => {}
        }
    }
    if !due.is_empty() {
        for repo in worker.repos.values() {
            let _ = git_ok(repo, &["worktree", "prune"]).await;
        }
    }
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

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        worker: WorkerArgs,
    }

    #[test]
    fn claude_runs_with_a_build_and_test_allowlist_without_git_push() {
        use clap::Parser as _;
        let cli = Cli::parse_from(["agentos"]);
        let tools = &cli.worker.claude_allowed_tools;
        assert!(tools.iter().any(|t| t == "Bash(cargo *)"), "{tools:?}");
        assert!(tools.iter().any(|t| t == "Bash(git commit *)"), "{tools:?}");
        assert!(!tools.iter().any(|t| t.contains("push")), "{tools:?}");
        assert!(cli.worker.claude_cmd.contains("stream-json"));
        assert!(cli.worker.claude_cmd.contains("acceptEdits"));

        let data = tempfile::tempdir().unwrap();
        let mut worker = test_worker(BTreeMap::new(), data.path(), vec!["claude".into()]);
        worker.claude_allowed_tools = tools.clone();
        let args = worker.agent_args("claude", Some("s1"));
        let at = args.iter().position(|a| a == "--allowedTools").unwrap();
        assert_eq!(&args[1..3], ["--resume", "s1"]);
        assert!(at > 2, "the variadic allowlist comes after --resume");
        assert_eq!(args.last().unwrap(), "--", "the prompt follows --");
    }

    #[test]
    fn the_agent_environment_is_an_allowlist_without_the_worker_token() {
        let source = [
            ("PATH", "/bin"),
            ("HOME", "/h"),
            ("LC_ALL", "C"),
            ("AGENTOS_WORKER_TOKEN", "secret"),
            ("MY_TOKEN", "secret"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
            ("ANTHROPIC_API_KEY", "k"),
            ("AGENTOS_OPENCODE_GO_API_KEY", "g"),
            ("SSH_AUTH_SOCK", "/s"),
            ("EXTRA", "x"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        let names = |agent: &str, extra: &[String], ssh: bool| {
            let mut names: Vec<String> =
                agent_env(agent, extra, ssh, "MY_TOKEN", source.clone().into_iter())
                    .into_iter()
                    .map(|(k, _)| k)
                    .collect();
            names.sort();
            names
        };
        assert_eq!(
            names("claude", &[], false),
            ["ANTHROPIC_API_KEY", "HOME", "LC_ALL", "PATH"]
        );
        assert_eq!(
            names("opencode", &["EXTRA".into(), "MY_TOKEN".into()], true),
            [
                "AGENTOS_OPENCODE_GO_API_KEY",
                "ANTHROPIC_API_KEY",
                "EXTRA",
                "HOME",
                "LC_ALL",
                "PATH",
                "SSH_AUTH_SOCK"
            ]
        );
    }

    fn test_worker(repos: BTreeMap<String, PathBuf>, data: &Path, agent: Vec<String>) -> Worker {
        std::fs::create_dir_all(data.join("worktrees")).unwrap();
        std::fs::create_dir_all(data.join("jobs")).unwrap();
        Worker {
            repos,
            token: "x".repeat(16),
            token_env: "AGENTOS_WORKER_TOKEN".into(),
            data_dir: data.to_path_buf(),
            max_runtime: Duration::from_secs(30),
            max_jobs: 1,
            default_agent: "claude".into(),
            fetch: false,
            commands: HashMap::from([("claude", agent)]),
            claude_allowed_tools: Vec::new(),
            pass_env: Vec::new(),
            pass_ssh_agent: false,
            retention: Duration::from_secs(7 * 24 * 3600),
            jobs: Mutex::new(BTreeMap::new()),
        }
    }

    /// A stand-in agent: writes the prompt (its last argument) into a file.
    fn stand_in_worker(repos: BTreeMap<String, PathBuf>, data: &Path) -> Arc<Worker> {
        Arc::new(test_worker(
            repos,
            data,
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "for a in \"$@\"; do last=\"$a\"; done; echo \"$last\" > done.txt; echo finished"
                    .to_owned(),
                "agent".to_owned(),
            ],
        ))
    }

    /// Writes an executable fake agent script and returns its command.
    fn script(dir: &Path, name: &str, body: &str) -> Vec<String> {
        use std::os::unix::fs::PermissionsExt as _;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        vec![path.to_string_lossy().into_owned()]
    }

    fn git_repo() -> tempfile::TempDir {
        let repo = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q", "-b", "main"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(repo.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        }
        repo
    }

    fn state_of(worker: &Worker, id: &str) -> JobState {
        worker.jobs.lock().unwrap()[id].state
    }

    async fn wait_for(worker: &Worker, id: &str) {
        for _ in 0..400 {
            if state_of(worker, id) != JobState::Running {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("job {id} did not finish");
    }

    async fn start(worker: &Arc<Worker>, repo: &str, task: &str) -> String {
        let (_, summary) = start_job(worker, Some(repo.into()), Some(task.into()), None, None)
            .await
            .unwrap();
        summary.unwrap()["job"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn a_job_runs_in_its_own_worktree_and_commits_to_its_branch() {
        let repo = git_repo();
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
            started.contains("from HEAD"),
            "a repo without origin starts from HEAD: {started}"
        );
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
        assert!(
            !std::fs::read_dir(data.path().join("jobs"))
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".tmp")),
            "records are renamed into place"
        );
    }

    #[tokio::test]
    async fn a_task_that_looks_like_a_flag_reaches_the_agent_as_the_prompt() {
        let repo = git_repo();
        let data = tempfile::tempdir().unwrap();
        let worker = stand_in_worker(
            BTreeMap::from([("demo".to_owned(), repo.path().canonicalize().unwrap())]),
            data.path(),
        );
        let id = start(&worker, "demo", "--help me").await;
        wait_for(&worker, &id).await;
        let job = worker.jobs.lock().unwrap()[&id].clone();
        let written = std::fs::read_to_string(job.worktree.join("done.txt")).unwrap();
        assert_eq!(written.trim(), "--help me");
        let args = worker.agent_args("claude", None);
        assert_eq!(args.last().unwrap(), "--");
    }

    fn clone_with_moving_origin() -> (tempfile::TempDir, tempfile::TempDir, PathBuf, String) {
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
        let clone = clone.canonicalize().unwrap();
        (origin, clones, clone, head)
    }

    #[tokio::test]
    async fn fetching_workers_start_from_origins_current_head() {
        let (_origin, _clones, clone, head) = clone_with_moving_origin();
        let data = tempfile::tempdir().unwrap();
        let mut worker = test_worker(
            BTreeMap::from([("demo".to_owned(), clone)]),
            data.path(),
            vec!["true".into()],
        );
        worker.fetch = true;
        let worker = Arc::new(worker);
        let id = start(&worker, "demo", "x").await;
        wait_for(&worker, &id).await;
        let job = worker.jobs.lock().unwrap()[&id].clone();
        assert_eq!(job.base, head, "the job starts from origin's new head");
    }

    #[tokio::test]
    async fn jobs_start_from_origins_default_branch_without_the_fetch_flag() {
        let (_origin, _clones, clone, head) = clone_with_moving_origin();
        let data = tempfile::tempdir().unwrap();
        let worker = Arc::new(test_worker(
            BTreeMap::from([("demo".to_owned(), clone)]),
            data.path(),
            vec!["true".into()],
        ));
        let (started, summary) =
            start_job(&worker, Some("demo".into()), Some("x".into()), None, None)
                .await
                .unwrap();
        assert!(started.contains("from origin/main"), "{started}");
        assert_eq!(summary.unwrap()["base"], "origin/main");
        let id = worker.jobs.lock().unwrap().keys().next().unwrap().clone();
        wait_for(&worker, &id).await;
        assert_eq!(worker.jobs.lock().unwrap()[&id].base, head);
    }

    #[tokio::test]
    async fn scratch_jobs_get_an_empty_repository() {
        let data = tempfile::tempdir().unwrap();
        let worker = stand_in_worker(BTreeMap::new(), data.path());
        let id = start(&worker, SCRATCH, "note").await;
        wait_for(&worker, &id).await;
        let (diff, _) = job_view(&worker, Some(id.clone()), View::Diff)
            .await
            .unwrap();
        assert!(diff.contains("+note"), "{diff}");
    }

    #[test]
    fn interrupted_jobs_are_reported_failed_after_a_restart() {
        use std::os::unix::process::CommandExt as _;
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data.path().join("jobs")).unwrap();
        // A process group left behind by the cut-off job.
        let mut leftover = std::process::Command::new("sh")
            .args(["-c", "sleep 300; true"])
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = leftover.id() as i32;
        let job = Job {
            id: "abc".into(),
            repo: "demo".into(),
            agent: "claude".into(),
            task: "t".into(),
            branch: "agentos/abc".into(),
            worktree: data.path().join("w"),
            base: String::new(),
            base_ref: String::new(),
            started_ms: 1,
            finished_ms: None,
            state: JobState::Running,
            exit_code: None,
            committed: false,
            output: String::new(),
            session_id: None,
            result: None,
            denied: Vec::new(),
            turns: 1,
            turn_started_ms: 1,
            pgid: Some(pgid),
            program: Some("/bin/sh".into()),
            cleaned: false,
            cancel: None,
        };
        save_job(data.path(), &job);
        let jobs = load_jobs(data.path());
        assert_eq!(jobs["abc"].state, JobState::Failed);
        assert!(jobs["abc"].output.contains("restarted"));
        assert!(jobs["abc"].output.contains("stopped"));
        let status = leftover.wait().unwrap();
        assert!(!status.success(), "the leftover agent was killed");
    }

    #[tokio::test]
    async fn concurrent_starts_cannot_both_take_the_last_slot() {
        let repo = git_repo();
        let data = tempfile::tempdir().unwrap();
        let worker = Arc::new(test_worker(
            BTreeMap::from([("demo".to_owned(), repo.path().canonicalize().unwrap())]),
            data.path(),
            vec!["sleep".into(), "1".into()],
        ));
        // `sleep 1 -- task` fails fast on some systems; the slot is what matters.
        let (a, b) = tokio::join!(
            start_job(&worker, Some("demo".into()), Some("a".into()), None, None),
            start_job(&worker, Some("demo".into()), Some("b".into()), None, None),
        );
        assert_eq!(
            [a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(),
            1,
            "max_jobs is 1: {a:?} {b:?}"
        );
        let refused = a.err().or(b.err()).unwrap();
        assert!(refused.contains("already running"), "{refused}");
    }

    /// A fake Claude Code: prints stream-json with a session id, records the
    /// session it resumed, and writes the prompt into the worktree.
    const FAKE_CLAUDE: &str = r#"
prev=""; resume="new"
for a in "$@"; do
  [ "$prev" = "--resume" ] && resume="$a"
  prev="$a"; last="$a"
done
echo "not json at all"
echo '{"type":"system","subtype":"init","session_id":"sess-1"}'
echo '{"type":"assistant","message":{"content":[{"type":"text","text":"working"},{"type":"tool_use","name":"Bash","input":{"command":"ls"}}]},"session_id":"sess-1"}'
echo "$resume: $last" >> notes.txt
echo '{"type":"result","subtype":"success","is_error":false,"result":"all done","session_id":"sess-1","permission_denials":[{"tool_name":"Bash","tool_input":{"command":"git push"}}]}'
"#;

    #[tokio::test]
    async fn a_reply_continues_the_same_session_in_the_same_worktree() {
        let repo = git_repo();
        let data = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let worker = Arc::new(test_worker(
            BTreeMap::from([("demo".to_owned(), repo.path().canonicalize().unwrap())]),
            data.path(),
            script(bin.path(), "claude", FAKE_CLAUDE),
        ));
        let id = start(&worker, "demo", "first task").await;
        assert!(
            reply_job(&worker, Some(id.clone()), Some("x".into()))
                .await
                .is_err()
                || state_of(&worker, &id) != JobState::Running,
            "a running job takes no reply"
        );
        wait_for(&worker, &id).await;
        let job = worker.jobs.lock().unwrap()[&id].clone();
        assert_eq!(job.session_id.as_deref(), Some("sess-1"));
        assert_eq!(job.result.as_deref(), Some("all done"));
        assert_eq!(job.denied, ["Bash git push"]);
        let (status, structured) = job_view(&worker, Some(id.clone()), View::Status)
            .await
            .unwrap();
        assert!(status.contains("refused 1 tool call"), "{status}");
        let structured = structured.unwrap();
        assert_eq!(structured["final"], "all done");
        assert_eq!(structured["commits"], 1);
        assert!(
            structured["diff_stat"]
                .as_str()
                .unwrap()
                .contains("notes.txt"),
            "{structured}"
        );
        let log = std::fs::read_to_string(log_path(data.path(), &id)).unwrap();
        assert!(
            log.contains("not json at all"),
            "unparseable lines are kept"
        );
        assert!(log.contains("[tool] Bash ls"), "{log}");

        let (text, _) = reply_job(&worker, Some(id.clone()), Some("second message".into()))
            .await
            .unwrap();
        assert!(text.contains("turn 2"), "{text}");
        wait_for(&worker, &id).await;
        let job = worker.jobs.lock().unwrap()[&id].clone();
        assert_eq!(job.state, JobState::Succeeded);
        assert_eq!(job.turns, 2);
        let notes = std::fs::read_to_string(job.worktree.join("notes.txt")).unwrap();
        assert_eq!(notes, "new: first task\nsess-1: second message\n");
        let commits = std::process::Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["log", "--format=%s", &job.branch])
            .output()
            .unwrap();
        let commits = String::from_utf8_lossy(&commits.stdout).into_owned();
        assert!(commits.contains("reply 2: second message"), "{commits}");
        let (status, _) = job_view(&worker, Some(id.clone()), View::Status)
            .await
            .unwrap();
        assert!(status.contains("turn 2"), "{status}");
    }

    #[tokio::test]
    async fn a_background_process_cannot_hold_the_job_open() {
        let repo = git_repo();
        let data = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let worker = Arc::new(test_worker(
            BTreeMap::from([("demo".to_owned(), repo.path().canonicalize().unwrap())]),
            data.path(),
            script(bin.path(), "agent", "sleep 300 &\necho done"),
        ));
        let began = std::time::Instant::now();
        let id = start(&worker, "demo", "x").await;
        wait_for(&worker, &id).await;
        assert!(began.elapsed() < Duration::from_secs(15));
        let job = worker.jobs.lock().unwrap()[&id].clone();
        assert_eq!(job.state, JobState::Succeeded, "{}", job.output);
        assert!(job.output.contains("done"), "{}", job.output);
    }

    #[tokio::test]
    async fn a_timed_out_agent_that_ignores_sigterm_is_killed_and_keeps_its_output() {
        let repo = git_repo();
        let data = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let mut worker = test_worker(
            BTreeMap::from([("demo".to_owned(), repo.path().canonicalize().unwrap())]),
            data.path(),
            script(bin.path(), "agent", "trap '' TERM\necho partial\nsleep 300"),
        );
        worker.max_runtime = Duration::from_secs(1);
        let worker = Arc::new(worker);
        let began = std::time::Instant::now();
        let id = start(&worker, "demo", "x").await;
        wait_for(&worker, &id).await;
        assert!(began.elapsed() < Duration::from_secs(15));
        let job = worker.jobs.lock().unwrap()[&id].clone();
        assert_eq!(job.state, JobState::TimedOut);
        assert!(job.output.contains("partial"), "{}", job.output);
        assert!(job.output.contains("stopped after"), "{}", job.output);
    }

    #[tokio::test]
    async fn cancelling_stops_the_agent_and_commits_nothing() {
        let repo = git_repo();
        let data = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let worker = Arc::new(test_worker(
            BTreeMap::from([("demo".to_owned(), repo.path().canonicalize().unwrap())]),
            data.path(),
            script(
                bin.path(),
                "agent",
                "echo draft > draft.txt\necho started\nsleep 300",
            ),
        ));
        let id = start(&worker, "demo", "x").await;
        // Running output is visible while the job runs.
        let mut seen = String::new();
        for _ in 0..100 {
            seen = job_view(&worker, Some(id.clone()), View::Status)
                .await
                .unwrap()
                .0;
            if seen.contains("started") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            seen.contains("running") && seen.contains("started"),
            "{seen}"
        );
        let (text, _) = cancel_job(&worker, Some(id.clone())).await.unwrap();
        assert!(text.contains("cancelled"), "{text}");
        let job = worker.jobs.lock().unwrap()[&id].clone();
        assert_eq!(job.state, JobState::Cancelled);
        assert!(!job.committed);
        assert!(
            job.worktree.join("draft.txt").exists(),
            "the worktree is left as is"
        );
        assert!(
            cancel_job(&worker, Some(id)).await.is_err(),
            "only running jobs"
        );
    }

    #[tokio::test]
    async fn the_agent_never_sees_the_worker_token() {
        let repo = git_repo();
        let data = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let args = script(bin.path(), "agent", "env > env.txt");
        let worktree = repo.path().to_path_buf();
        let env = agent_env(
            "claude",
            &[],
            false,
            "AGENTOS_WORKER_TOKEN",
            [
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                ("AGENTOS_WORKER_TOKEN".to_owned(), "secret-token".to_owned()),
                ("DATABASE_PASSWORD".to_owned(), "hunter2".to_owned()),
            ]
            .into_iter(),
        );
        let outcome = run_agent(
            &args,
            "x",
            &worktree,
            &env,
            Duration::from_secs(10),
            &CancellationToken::new(),
            &data.path().join("x.log"),
            |_| {},
        )
        .await;
        assert_eq!(outcome.state, JobState::Succeeded, "{}", outcome.output);
        let seen = std::fs::read_to_string(worktree.join("env.txt")).unwrap();
        assert!(seen.contains("PATH=/usr/bin:/bin"), "{seen}");
        assert!(!seen.contains("secret-token"), "{seen}");
        assert!(!seen.contains("hunter2"), "{seen}");
        assert!(
            !seen.lines().any(|l| l.starts_with("CARGO_")),
            "the worker's own environment is not inherited: {seen}"
        );
    }

    #[tokio::test]
    async fn cleanup_removes_old_worktrees_and_keeps_branches_with_commits() {
        let repo = git_repo();
        let repo_path = repo.path().canonicalize().unwrap();
        let data = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        let mut worker = test_worker(
            BTreeMap::from([("demo".to_owned(), repo_path.clone())]),
            data.path(),
            script(
                bin.path(),
                "agent",
                "for a in \"$@\"; do last=\"$a\"; done\n[ \"$last\" = write ] && echo x > x.txt\ntrue",
            ),
        );
        worker.max_jobs = 3;
        let worker = Arc::new(worker);
        let wrote = start(&worker, "demo", "write").await;
        let idle = start(&worker, "demo", "nothing").await;
        let recent = start(&worker, "demo", "write").await;
        for id in [&wrote, &idle, &recent] {
            wait_for(&worker, id).await;
        }
        let now = now_ms();
        let old = now - 8 * 24 * 3_600_000;
        for id in [&wrote, &idle] {
            worker.jobs.lock().unwrap().get_mut(id).unwrap().finished_ms = Some(old);
        }
        cleanup(&worker, now).await;

        let job = |id: &str| worker.jobs.lock().unwrap()[id].clone();
        let branch_exists = |branch: &str| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&repo_path)
                .args(["rev-parse", "--verify", "--quiet", branch])
                .stdout(Stdio::null())
                .status()
                .unwrap()
                .success()
        };
        assert!(!job(&wrote).worktree.exists());
        assert!(
            branch_exists(&job(&wrote).branch),
            "a branch with commits stays"
        );
        assert!(!job(&idle).worktree.exists());
        assert!(!branch_exists(&job(&idle).branch), "an empty branch goes");
        assert!(
            job(&recent).worktree.exists(),
            "inside the retention period"
        );
        assert!(!job(&recent).cleaned);
        // The kept branch still answers diff and refuses replies.
        let (diff, _) = job_view(&worker, Some(wrote.clone()), View::Diff)
            .await
            .unwrap();
        assert!(diff.contains("x.txt"), "{diff}");
        let refused = reply_job(&worker, Some(wrote), Some("more".into()))
            .await
            .unwrap_err();
        assert!(refused.contains("removed"), "{refused}");
    }
}
