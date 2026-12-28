//! The two sides: how each program is started and what its output means.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::Command;

use super::Tokens;
use super::program::Program;
use crate::EvalError;

/// The tools Claude Code may use without asking: read, search and change files
/// and run commands. Its permission checks stay on.
const CLAUDE_TOOLS: &str = "Read,Edit,Write,Glob,Grep,Bash,BashOutput,KillShell,TodoWrite,Task";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Side {
    Agentos,
    ClaudeCode,
}

/// Where the programs are.
#[derive(Debug, Clone)]
pub struct Programs {
    pub agentos: PathBuf,
    pub claude: PathBuf,
}

pub(super) struct Task<'a> {
    pub(super) programs: &'a Programs,
    pub(super) workspace: &'a Path,
    pub(super) model: &'a str,
    /// What the person says, one after the other in one conversation.
    pub(super) messages: &'a [String],
    pub(super) limit: Duration,
    pub(super) trace: &'a Path,
}

/// Why a run did not end well.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Problem {
    /// The harness's own failure, a time limit included.
    Harness(String),
    /// The service failed. Another try can go well.
    Service(String),
    /// The plan's limit or the login. Another try now cannot.
    Account(String),
}

impl Problem {
    pub(super) fn text(&self) -> &str {
        match self {
            Self::Harness(text) | Self::Service(text) | Self::Account(text) => text,
        }
    }

    pub(super) fn counts(&self) -> bool {
        matches!(self, Self::Harness(_))
    }

    pub(super) fn stops(&self) -> bool {
        matches!(self, Self::Account(_))
    }
}

#[derive(Debug, Default)]
pub(super) struct Played {
    pub(super) answer: String,
    pub(super) tokens: Tokens,
    pub(super) tool_calls: u32,
    pub(super) failed_tool_calls: u32,
    pub(super) duration: Duration,
    pub(super) problem: Option<Problem>,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agentos => "agentos",
            Self::ClaudeCode => "claude-code",
        }
    }

    pub(super) async fn play(self, task: &Task<'_>) -> Result<Played, EvalError> {
        let failed = |e: std::io::Error| EvalError::Adapter(format!("{}: {e}", self.as_str()));
        let mut played = Played::default();
        let started = Instant::now();
        let playing = async {
            match self {
                Self::Agentos => play_agentos(task, &mut played).await,
                Self::ClaudeCode => play_claude(task, &mut played).await,
            }
        };
        // Leaving the future drops the program, which ends all it started.
        match tokio::time::timeout(task.limit, playing).await {
            Ok(done) => done.map_err(failed)?,
            Err(_) => {
                let limit = task.limit.as_secs();
                played.problem = Some(Problem::Harness(format!("time limit of {limit} s")));
            }
        }
        played.duration = started.elapsed();
        Ok(played)
    }
}

/// The environment both sides get: what a program needs to run and to find
/// the login, and nothing that selects another account or other settings.
fn environment() -> impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)> {
    let build_tools = ["CARGO_HOME", "RUSTUP_HOME"];
    std::env::vars_os().filter(move |(name, value)| {
        let Some(name) = name.to_str() else {
            return false;
        };
        !value.is_empty()
            && (agentos_provider::claude_code::PASSED_ENV.contains(&name)
                || name.starts_with("LC_")
                || build_tools.contains(&name))
    })
}

fn trace_file(path: &Path) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
}

fn number(value: &Value, key: &str) -> u64 {
    value[key].as_u64().unwrap_or(0)
}

// ---------------------------------------------------------------- AgentOS

/// `agentos run` with the coding profile it has by default, allowed to change
/// files and run commands. The configuration is in the state folder, where its
/// own tools do not look.
async fn play_agentos(task: &Task<'_>, played: &mut Played) -> std::io::Result<()> {
    let state = tempfile::tempdir()?;
    let config = json!({
        "model": format!("claude/{}", task.model),
        "providers": { "claude": { "type": "claude-code" } },
        "permissions": {
            "default": "ask",
            "tools": {
                "shell": "allow", "write_file": "allow", "edit_file": "allow",
                "git_commit": "allow",
            },
        },
        "sessions": { "db": state.path().join("sessions.sqlite3") },
        "skills": { "global": false },
    });
    let folder = task.workspace.join(".agentos");
    std::fs::create_dir_all(&folder)?;
    std::fs::write(folder.join("agentos.jsonc"), config.to_string())?;

    let mut session: Option<String> = None;
    for message in task.messages {
        let mut command = Command::new(&task.programs.agentos);
        command
            .args(["run", "--output-format", "json", "--workspace"])
            .arg(task.workspace)
            .current_dir(task.workspace)
            .env_clear()
            .envs(environment())
            // Not the settings of whoever runs the comparison.
            .env("AGENTOS_USER_CONFIG", "")
            .env("RUST_LOG", "error");
        if let Some(session) = &session {
            command.args(["--session", session]);
        }
        command.arg("--").arg(message);
        let mut program = Program::start(command, trace_file(task.trace)?)?;
        program.done_talking();
        let mut end = None;
        while let Some(event) = program.next().await? {
            match event["type"].as_str() {
                Some("tool_call_requested") => played.tool_calls += 1,
                Some("tool_execution_failed") => played.failed_tool_calls += 1,
                Some("result") => end = Some(event),
                _ => {}
            }
        }
        let stderr = program.end().await;
        let Some(end) = end else {
            played.problem = Some(Problem::Harness(format!(
                "ended without a result: {stderr}"
            )));
            return Ok(());
        };
        let usage = &end["usage"];
        let cached = number(usage, "cached_input_tokens");
        played.tokens.cached_input += cached;
        played.tokens.new_input += number(usage, "input_tokens").saturating_sub(cached);
        played.tokens.output += number(usage, "output_tokens");
        if let Some(error) = end["error"].as_str() {
            let error = error.to_owned();
            played.problem = Some(match end["error_kind"].as_str() {
                Some("account") => Problem::Account(error),
                Some("service") => Problem::Service(error),
                _ => Problem::Harness(error),
            });
            return Ok(());
        }
        end["text"]
            .as_str()
            .unwrap_or_default()
            .clone_into(&mut played.answer);
        session = end["session_id"].as_str().map(str::to_owned);
    }
    Ok(())
}

// ------------------------------------------------------------- Claude Code

fn claude_message(text: &str) -> Value {
    json!({
        "type": "user",
        "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
    })
}

/// `claude -p` with its own tools and prompts, and only the project's rules.
async fn play_claude(task: &Task<'_>, played: &mut Played) -> std::io::Result<()> {
    let mut command = Command::new(&task.programs.claude);
    command
        .args(["-p", "--model", task.model, "--verbose"])
        .args(["--input-format", "stream-json"])
        .args(["--output-format", "stream-json"])
        .args(["--setting-sources", "project"])
        .args(["--strict-mcp-config", "--no-session-persistence"])
        .args(["--allowedTools", CLAUDE_TOOLS])
        .current_dir(task.workspace)
        .env_clear()
        .envs(environment())
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1")
        .env("DISABLE_AUTOUPDATER", "1");
    let mut program = Program::start(command, trace_file(task.trace)?)?;
    let mut messages = task.messages.iter();
    let mut left = messages.len();
    if let Some(first) = messages.next() {
        program.say(&claude_message(first)).await?;
    }
    let mut limited = None;
    while let Some(event) = program.next().await? {
        match event["type"].as_str() {
            Some("system") if event["subtype"] == "init" => {
                // Something of the person's own would make this another harness.
                // What comes with the program is a part of it.
                let own: Vec<&str> = ["mcp_servers", "plugins"]
                    .iter()
                    .filter_map(|kind| event[*kind].as_array())
                    .flatten()
                    .filter(|one| one["path"] != "builtin")
                    .map(|one| one["name"].as_str().unwrap_or("?"))
                    .collect();
                if !own.is_empty() {
                    played.problem = Some(Problem::Account(format!(
                        "claude loaded plugins or MCP servers of this machine: {}",
                        own.join(", ")
                    )));
                    return Ok(());
                }
            }
            Some(kind @ ("assistant" | "user")) => {
                let blocks = event["message"]["content"].as_array();
                for block in blocks.into_iter().flatten() {
                    if kind == "assistant" && block["type"] == "tool_use" {
                        played.tool_calls += 1;
                    } else if block["type"] == "tool_result" && block["is_error"] == true {
                        played.failed_tool_calls += 1;
                    }
                }
            }
            Some("rate_limit_event") if event["rate_limit_info"]["status"] == "rejected" => {
                limited = Some("the plan's limit is reached".to_owned());
            }
            Some("result") => {
                left -= 1;
                // Of the whole conversation so far, over all models it used.
                played.tokens = Tokens::default();
                for usage in event["modelUsage"]
                    .as_object()
                    .into_iter()
                    .flat_map(|m| m.values())
                {
                    played.tokens.new_input +=
                        number(usage, "inputTokens") + number(usage, "cacheCreationInputTokens");
                    played.tokens.cached_input += number(usage, "cacheReadInputTokens");
                    played.tokens.output += number(usage, "outputTokens");
                }
                let text = event["result"].as_str().unwrap_or_default().to_owned();
                if event["is_error"] == true || event["subtype"] != "success" {
                    let status = event["api_error_status"].as_u64();
                    let text = if text.is_empty() {
                        event["subtype"].to_string()
                    } else {
                        text
                    };
                    played.problem = Some(match (limited.take(), status) {
                        (Some(limit), _) => Problem::Account(limit),
                        (None, Some(401 | 402 | 403 | 429)) => Problem::Account(text),
                        (None, Some(_)) => Problem::Service(text),
                        (None, None) if text.contains("/login") => Problem::Account(text),
                        (None, None) => Problem::Harness(text),
                    });
                    return Ok(());
                }
                played.answer = text;
                match messages.next() {
                    Some(next) => program.say(&claude_message(next)).await?,
                    None => program.done_talking(),
                }
            }
            _ => {}
        }
    }
    let stderr = program.end().await;
    if left > 0 {
        played.problem = Some(Problem::Harness(format!(
            "ended without a result: {stderr}"
        )));
    }
    Ok(())
}
