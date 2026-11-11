//! `agentos worker`: hands coding tasks to an installed coding agent
//! (Claude Code or opencode) on this machine, exposed as a small MCP
//! server over HTTP.
//!
//! A deployed AgentOS (for example the VPS container) adds this worker as
//! an MCP server and gets four tools: `coding_start`, `coding_status`,
//! `coding_result` and `coding_list`. Each job runs in a fresh git
//! worktree of an allowlisted repository on its own branch, so the coding
//! agent never edits the checkout you work in, and nothing is merged or
//! pushed: the result names the branch for a person to review.
//!
//! Security: every request needs the bearer token; only repositories named
//! with `--repo` can be used; the worker binds to loopback unless told
//! otherwise, so reaching it from another machine goes through a tunnel.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

/// Output kept per job; older bytes are dropped from the front.
const OUTPUT_CAP: usize = 64 * 1024;
/// Output returned by `coding_status`.
const STATUS_TAIL: usize = 2 * 1024;

#[derive(Debug, clap::Args)]
pub struct WorkerArgs {
    /// Address to listen on. Loopback by default: reach it from another
    /// machine through an SSH or Tailscale tunnel.
    #[arg(long, default_value = "127.0.0.1:4097")]
    listen: String,
    /// A repository jobs may use, as `name=/absolute/path` (repeatable).
    #[arg(long = "repo", value_parser = parse_repo, required = true)]
    repos: Vec<(String, PathBuf)>,
    /// Environment variable holding the bearer token clients must send.
    #[arg(long, default_value = "AGENTOS_WORKER_TOKEN")]
    token_env: String,
    /// Where worktrees and job logs live.
    #[arg(long)]
    data_dir: Option<PathBuf>,
    /// Longest a job may run before it is stopped.
    #[arg(long, default_value_t = 60)]
    max_minutes: u64,
    /// Jobs that may run at the same time.
    #[arg(long, default_value_t = 2)]
    max_jobs: usize,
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
    Ok((name.to_owned(), path))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

struct Job {
    id: String,
    repo: String,
    agent: String,
    task: String,
    branch: String,
    worktree: PathBuf,
    base: String,
    started: Instant,
    finished: Option<Instant>,
    state: JobState,
    exit_code: Option<i32>,
    output: String,
}

struct Worker {
    repos: BTreeMap<String, PathBuf>,
    token: String,
    data_dir: PathBuf,
    max_runtime: Duration,
    max_jobs: usize,
    commands: HashMap<&'static str, Vec<String>>,
    jobs: Mutex<BTreeMap<String, Job>>,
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
    let split = |cmd: &str| {
        cmd.split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let worker = Arc::new(Worker {
        repos,
        token,
        data_dir,
        max_runtime: Duration::from_secs(args.max_minutes.max(1) * 60),
        max_jobs: args.max_jobs.max(1),
        commands: HashMap::from([
            ("claude", split(&args.claude_cmd)),
            ("opencode", split(&args.opencode_cmd)),
        ]),
        jobs: Mutex::new(BTreeMap::new()),
    });

    let app = axum::Router::new()
        .route("/mcp", axum::routing::post(handle))
        .with_state(worker.clone());
    let listener = tokio::net::TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("binding {}", args.listen))?;
    eprintln!(
        "agentos worker listening on http://{}/mcp with repos: {}",
        listener.local_addr()?,
        worker.repos.keys().cloned().collect::<Vec<_>>().join(", ")
    );
    axum::serve(listener, app).await?;
    Ok(())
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
    let repos: Vec<&String> = worker.repos.keys().collect();
    json!([
        {
            "name": "coding_start",
            "description": "Starts a coding task with a coding agent (Claude Code or opencode) in a fresh git worktree of one repository, on its own branch. Returns a job id at once; the job runs in the background. Write the task as a complete brief: goal, constraints, and how to verify.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "repo": { "type": "string", "enum": repos },
                    "task": { "type": "string" },
                    "agent": { "type": "string", "enum": ["claude", "opencode"], "default": "claude" },
                    "base": { "type": "string", "description": "Branch or commit to start from; default HEAD." }
                },
                "required": ["repo", "task"]
            }
        },
        {
            "name": "coding_status",
            "description": "State of a coding job (running, succeeded, failed, timed_out), elapsed time and the last lines of its output.",
            "inputSchema": { "type": "object", "properties": { "job": { "type": "string" } }, "required": ["job"] }
        },
        {
            "name": "coding_result",
            "description": "Final output of a finished coding job, its branch and the change summary (git diff --stat against the base). Nothing is merged or pushed.",
            "inputSchema": { "type": "object", "properties": { "job": { "type": "string" } }, "required": ["job"] }
        },
        {
            "name": "coding_list",
            "description": "Lists coding jobs with their state.",
            "inputSchema": { "type": "object", "properties": {} }
        }
    ])
}

fn text_result(text: String, is_error: bool) -> Value {
    json!({ "content": [{ "type": "text", "text": text }], "isError": is_error })
}

async fn call_tool(worker: &Arc<Worker>, params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let arg = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
    let outcome = match name {
        "coding_start" => {
            start_job(worker, arg("repo"), arg("task"), arg("agent"), arg("base")).await
        }
        "coding_status" => job_view(worker, arg("job"), false),
        "coding_result" => job_view(worker, arg("job"), true),
        "coding_list" => Ok(list_jobs(worker)),
        other => Err(format!("unknown tool {other}")),
    };
    match outcome {
        Ok(text) => text_result(text, false),
        Err(text) => text_result(text, true),
    }
}

async fn start_job(
    worker: &Arc<Worker>,
    repo: Option<String>,
    task: Option<String>,
    agent: Option<String>,
    base: Option<String>,
) -> Result<String, String> {
    let repo = repo.ok_or("`repo` is required")?;
    let task = task
        .filter(|t| !t.trim().is_empty())
        .ok_or("`task` is required")?;
    let agent = agent.unwrap_or_else(|| "claude".into());
    let repo_path = worker
        .repos
        .get(&repo)
        .ok_or_else(|| format!("unknown repo {repo:?}; allowed: {:?}", worker.repos.keys()))?
        .clone();
    let command = worker
        .commands
        .get(agent.as_str())
        .filter(|c| !c.is_empty())
        .ok_or_else(|| format!("unknown agent {agent:?}; use claude or opencode"))?
        .clone();
    let base = base.unwrap_or_else(|| "HEAD".into());
    if base.starts_with('-') {
        return Err("`base` must be a branch or commit".into());
    }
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
    let added = tokio::process::Command::new("git")
        .arg("-C")
        .arg(&repo_path)
        .args(["worktree", "add", "-b", &branch])
        .arg(&worktree)
        .arg(&base)
        .output()
        .await
        .map_err(|e| format!("git worktree add: {e}"))?;
    if !added.status.success() {
        return Err(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&added.stderr).trim()
        ));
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
        started: Instant::now(),
        finished: None,
        state: JobState::Running,
        exit_code: None,
        output: String::new(),
    };
    worker.jobs.lock().expect("jobs").insert(id.clone(), job);

    let worker = worker.clone();
    let job_id = id.clone();
    tokio::spawn(async move {
        let (state, code, output) = run_agent(&command, &task, &worktree, worker.max_runtime).await;
        let mut jobs = worker.jobs.lock().expect("jobs");
        if let Some(job) = jobs.get_mut(&job_id) {
            job.state = state;
            job.exit_code = code;
            job.output = output;
            job.finished = Some(Instant::now());
        }
    });
    Ok(format!(
        "Started job {id}: {agent} on {repo}, branch {branch}. Check it with coding_status."
    ))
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

fn job_view(worker: &Worker, job: Option<String>, full: bool) -> Result<String, String> {
    let id = job.ok_or("`job` is required")?;
    let jobs = worker.jobs.lock().expect("jobs");
    let job = jobs.get(&id).ok_or_else(|| format!("no job {id}"))?;
    let elapsed = job.finished.unwrap_or_else(Instant::now) - job.started;
    let mut text = format!(
        "job {} ({} on {}): {} after {}s, branch {}",
        job.id,
        job.agent,
        job.repo,
        job.state.as_str(),
        elapsed.as_secs(),
        job.branch
    );
    if let Some(code) = job.exit_code {
        text.push_str(&format!(", exit code {code}"));
    }
    if full {
        if job.state == JobState::Running {
            return Err(format!("{text}\nStill running; use coding_status."));
        }
        // The diff is read synchronously from the worktree: the job has
        // finished, so nothing else writes there.
        let stat = std::process::Command::new("git")
            .arg("-C")
            .arg(&job.worktree)
            .args(["diff", "--stat", &job.base])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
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
    } else if !job.output.is_empty() {
        let tail = keep_tail(job.output.clone(), STATUS_TAIL);
        text.push_str(&format!("\nlast output:\n{tail}"));
    }
    Ok(text)
}

fn list_jobs(worker: &Worker) -> String {
    let jobs = worker.jobs.lock().expect("jobs");
    if jobs.is_empty() {
        return "No jobs.".into();
    }
    jobs.values()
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
    }

    #[test]
    fn output_keeps_the_tail_on_a_char_boundary() {
        let text = "é".repeat(10);
        let kept = keep_tail(text, 5);
        assert!(kept.starts_with("[earlier output dropped]"));
        assert!(kept.ends_with('é'));
    }

    #[tokio::test]
    async fn a_job_runs_in_its_own_worktree_and_reports_its_branch() {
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
        let worker = Arc::new(Worker {
            repos: BTreeMap::from([("demo".to_owned(), repo.path().canonicalize().unwrap())]),
            token: "x".repeat(16),
            data_dir: data.path().to_path_buf(),
            max_runtime: Duration::from_secs(30),
            max_jobs: 1,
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
        });
        std::fs::create_dir_all(data.path().join("worktrees")).unwrap();

        let started = start_job(
            &worker,
            Some("demo".into()),
            Some("add a file".into()),
            None,
            None,
        )
        .await
        .unwrap();
        let id = started
            .split_whitespace()
            .nth(2)
            .unwrap()
            .trim_end_matches(':')
            .to_owned();
        assert!(
            start_job(&worker, Some("nope".into()), Some("x".into()), None, None)
                .await
                .is_err(),
            "unlisted repos are refused"
        );

        for _ in 0..100 {
            if !job_view(&worker, Some(id.clone()), false)
                .unwrap()
                .contains("running")
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let result = job_view(&worker, Some(id.clone()), true).unwrap();
        assert!(result.contains("succeeded"), "{result}");
        assert!(result.contains(&format!("agentos/{id}")), "{result}");
        assert!(result.contains("finished"), "{result}");
        let written = data.path().join("worktrees").join(&id).join("done.txt");
        assert_eq!(
            std::fs::read_to_string(written).unwrap().trim(),
            "add a file"
        );
        assert!(
            !repo.path().join("done.txt").exists(),
            "the main checkout is untouched"
        );
    }
}
