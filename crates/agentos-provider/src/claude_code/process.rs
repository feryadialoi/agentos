//! Starting, reading and ending the `claude` program.

use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agentos_core::model::Effort;
use agentos_core::plan_limits::{self, PlanLimits, PlanWindow};
use agentos_core::provider::ProviderError;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;

use crate::mcp_bridge::McpBridge;

/// Name of the bridge in the child's MCP configuration.
const SERVER: &str = "agentos";
/// What the child puts in front of the name of a tool of that server.
pub(super) const TOOL_PREFIX: &str = "mcp__agentos__";

/// Time a child gets to end after SIGTERM, before SIGKILL. Under the 5 s in
/// which nothing of a run may be left.
const EXIT_GRACE: Duration = Duration::from_secs(2);

/// Longest time to wait for the names of the plan and the models.
const NAMES_WITHIN: Duration = Duration::from_secs(10);

/// Bytes of the child's error output kept for error messages.
const STDERR_TAIL: u64 = 4 * 1024;

/// Events read before a turn takes them. With more the child has to wait.
const EVENTS_AHEAD: usize = 1024;

/// The variables the child gets. Everything else stays out, above all
/// `ANTHROPIC_API_KEY`: it takes precedence over the plan's login and would
/// bill the API without a word.
pub const PASSED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TERM",
    "TMPDIR",
    "SHELL",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "HTTPS_PROXY",
    "HTTP_PROXY",
    "NO_PROXY",
    "https_proxy",
    "http_proxy",
    "no_proxy",
    "SSL_CERT_FILE",
    "NODE_EXTRA_CA_CERTS",
    // Where the login is, and the long-lived login for a server.
    "CLAUDE_CONFIG_DIR",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

pub(super) fn child_env(
    source: impl Iterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<_> = source
        .filter(|(name, value)| {
            !value.is_empty()
                && name
                    .to_str()
                    .is_some_and(|name| PASSED_ENV.contains(&name) || name.starts_with("LC_"))
        })
        .collect();
    for (name, value) in [
        // A call may wait for a person as long as it takes.
        ("CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT", "0"),
        // Results are bounded by AgentOS's own tools.
        ("MAX_MCP_OUTPUT_TOKENS", "500000"),
        ("DISABLE_AUTOUPDATER", "1"),
    ] {
        env.push((name.into(), value.into()));
    }
    env
}

/// Runs the program with its first message from a file and the later ones
/// from AgentOS, and ends it when AgentOS is gone, however that happened: a
/// `claude` nobody listens to would go on using the owner's plan.
///
/// Standard input is a pipe on which AgentOS writes the later messages. The
/// system closes it when AgentOS ends, also after `kill -9` or Ctrl+C. The
/// watcher passes on what comes, and after the end of the pipe it ends the
/// process group: SIGTERM, and SIGKILL 2 s later. The
/// shell itself outlives SIGTERM (`trap :`) so that it ends after the
/// program and not before.
///
/// The program reads from a pipe of the shell, never from a named one. On
/// macOS `claude` (2.1.358) stops reading a named pipe for good once it was
/// full, so a later message of more than 8 KiB was never answered. The
/// watcher is in the background of its side of the pipe, so that the shell
/// waits for the program only.
const RUN_WITH_LIFELINE: &str = r#"
dir=$1; shift
trap : TERM
exec 3<&0
{ ( trap '' TERM; cat "$dir/first.json" - <&3; exec >/dev/null
    kill -TERM 0; rm -rf "$dir"; sleep 2; kill -KILL 0 ) 2>/dev/null & } |
  "$@" 3<&-
"#;

/// Where the program is. Looked up here because the shell that starts it
/// reports a missing one only as text.
fn find_program(command: &str) -> std::io::Result<PathBuf> {
    let found = if command.contains('/') {
        Some(PathBuf::from(command)).filter(|path| path.is_file())
    } else {
        std::env::var_os("PATH").and_then(|path| {
            std::env::split_paths(&path)
                .map(|dir| dir.join(command))
                .find(|path| path.is_file())
        })
    };
    // Absolute, because the program starts in a folder of its own.
    std::path::absolute(found.ok_or(std::io::ErrorKind::NotFound)?)
}

/// Why the program could not be started, with what to do about it.
pub(super) fn start_error(command: &str, error: &std::io::Error) -> ProviderError {
    if error.kind() == std::io::ErrorKind::NotFound {
        return ProviderError::Auth(format!(
            "the program `{command}` was not found; install Claude Code \
             (https://code.claude.com/docs/en/setup) or set `command` in the provider entry"
        ));
    }
    ProviderError::Network(format!("could not start `{command}`: {error}"))
}

/// A running `claude`. Dropping it ends the program and all it started.
pub(super) struct Process {
    events: mpsc::Receiver<std::io::Result<Value>>,
    stderr: Arc<Mutex<String>>,
    child: Option<tokio::process::Child>,
    /// Takes messages, and is open as long as AgentOS wants the program
    /// ([`RUN_WITH_LIFELINE`]).
    lifeline: Option<ChildStdin>,
    /// Holds the prompt and the bridge's token; removed with the child.
    files: Option<tempfile::TempDir>,
}

pub(super) struct Launch<'a> {
    pub(super) command: &'a str,
    pub(super) model: &'a str,
    pub(super) effort: Option<Effort>,
    pub(super) system: Option<&'a str>,
    pub(super) bridge: Option<&'a McpBridge>,
    /// Content blocks of the user message.
    pub(super) content: Vec<Value>,
}

impl Process {
    pub(super) fn start(launch: Launch<'_>) -> Result<Self, ProviderError> {
        let setup = |error: std::io::Error| {
            ProviderError::Network(format!("could not prepare the claude program: {error}"))
        };
        let program =
            find_program(launch.command).map_err(|error| start_error(launch.command, &error))?;
        // Only this user can read the folder, and nothing secret is on the
        // command line, which every user of the machine can see.
        let files = tempfile::Builder::new()
            .prefix("agentos-claude-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()
            .map_err(setup)?;
        let cwd = files.path().join("cwd");
        std::fs::create_dir(&cwd).map_err(setup)?;

        let first = user_line(&launch.content);
        private_file(&files.path().join("first.json"), &first).map_err(setup)?;
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", RUN_WITH_LIFELINE, "agentos-claude"])
            .arg(files.path())
            .arg(program)
            .args(["-p", "--model", launch.model])
            // Nothing of its own: no tools, settings, hooks, skills or stored
            // sessions. What it can do is what AgentOS offers it.
            .args([
                "--tools",
                "",
                "--setting-sources",
                "",
                "--strict-mcp-config",
            ])
            .args(["--disable-slash-commands", "--no-session-persistence"])
            .args(["--input-format", "stream-json"])
            .args(["--output-format", "stream-json"])
            // It repeats each message when it reads it.
            .arg("--replay-user-messages")
            .args(["--include-partial-messages", "--verbose"])
            // Else the thinking comes without its text.
            .args(["--settings", r#"{"showThinkingSummaries":true}"#]);
        if let Some(effort) = launch.effort {
            command.args(["--effort", effort.as_str()]);
        }
        let system = files.path().join("system.txt");
        private_file(&system, launch.system.unwrap_or_default()).map_err(setup)?;
        command.arg("--system-prompt-file").arg(&system);
        if let Some(bridge) = launch.bridge {
            let config = files.path().join("mcp.json");
            private_file(&config, &mcp_config(bridge).to_string()).map_err(setup)?;
            command.arg("--mcp-config").arg(&config);
            // Allowed here because AgentOS decides about every single call.
            command.args(["--allowedTools", &format!("mcp__{SERVER}")]);
        }
        let mut child = command
            .current_dir(&cwd)
            .env_clear()
            .envs(child_env(std::env::vars_os()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|error| start_error(launch.command, &error))?;

        let (lifeline, stderr) = (child.stdin.take(), child.stderr.take());
        let stdout = child.stdout.take().expect("stdout is piped");
        let tail = Arc::new(Mutex::new(String::new()));
        if let Some(mut stderr) = stderr {
            let tail = tail.clone();
            tokio::spawn(async move {
                let mut start = Vec::new();
                let _ = (&mut stderr)
                    .take(STDERR_TAIL)
                    .read_to_end(&mut start)
                    .await;
                *tail.lock().unwrap_or_else(|e| e.into_inner()) =
                    String::from_utf8_lossy(&start).trim().to_owned();
                // Keep reading, or a full pipe would stop the child.
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            });
        }
        Ok(Self {
            events: read(stdout),
            stderr: tail,
            child: Some(child),
            lifeline,
            files: Some(files),
        })
    }

    /// Gives the child another message of the person. One that works reads it
    /// after its current tool calls.
    pub(super) async fn say(&mut self, content: &[Value]) -> std::io::Result<()> {
        let Some(input) = &mut self.lifeline else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        input.write_all(user_line(content).as_bytes()).await?;
        input.flush().await
    }

    pub(super) fn has_ended(&mut self) -> bool {
        let Some(child) = &mut self.child else {
            return true;
        };
        !matches!(child.try_wait(), Ok(None))
    }

    /// The next event; `None` when the child has ended.
    pub(super) async fn next_event(&mut self) -> std::io::Result<Option<Value>> {
        self.events.recv().await.transpose()
    }

    pub(super) fn stderr(&self) -> String {
        self.stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Reads the child until it ends, also while no turn waits for it: the plan's
/// limits come after the end of an answer.
fn read(stdout: ChildStdout) -> mpsc::Receiver<std::io::Result<Value>> {
    let (tx, events) = mpsc::channel(EVENTS_AHEAD);
    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        loop {
            let event = match lines.next_line().await {
                Ok(Some(line)) => match serde_json::from_str(&line) {
                    Ok(event @ Value::Object(_)) => Ok(event),
                    _ => continue,
                },
                Ok(None) => return,
                Err(error) => Err(error),
            };
            let is_last = event.is_err();
            if let Ok(event) = &event
                && let Some(limits) = limits_of(event)
            {
                plan_limits::report(limits);
            }
            if tx.send(event).await.is_err() || is_last {
                return;
            }
        }
    });
    events
}

/// The windows of the plan in a `rate_limit_event`.
fn limits_of(event: &Value) -> Option<PlanLimits> {
    if event["type"] != "rate_limit_event" {
        return None;
    }
    let windows = event["rate_limit_info"]["unifiedWindows"].as_object()?;
    let windows: Vec<_> = windows
        .iter()
        .filter_map(|(name, window)| {
            Some(PlanWindow {
                name: name.clone(),
                used: window["utilization"].as_f64()?,
                resets_at_ms: window["resetsAt"].as_u64().map(|at| at * 1000),
            })
        })
        .collect();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let at_ms = now.unwrap_or_default().as_millis() as u64;
    (!windows.is_empty()).then_some(PlanLimits { windows, at_ms })
}

impl Drop for Process {
    fn drop(&mut self) {
        let (Some(mut child), files) = (self.child.take(), self.files.take()) else {
            return;
        };
        let Some(group) = child.id().map(|pid| pid as i32) else {
            return;
        };
        // Both now, not in the task below, which may not get to run. A child
        // that has answered has nothing left to do either: it stores no
        // session.
        signal_group(group, libc::SIGTERM);
        drop(files);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let _ = tokio::time::timeout(EXIT_GRACE, child.wait()).await;
            // Also when it ended: nothing it started may stay.
            signal_group(group, libc::SIGKILL);
            let _ = child.wait().await;
        });
    }
}

/// A message of the person, as the program reads it.
fn user_line(content: &[Value]) -> String {
    let message = json!({
        "type": "user",
        "message": { "role": "user", "content": content },
    });
    format!("{message}\n")
}

fn signal_group(group: i32, signal: i32) {
    // SAFETY: killpg has no memory effects; a missing group returns ESRCH.
    let _ = unsafe { libc::killpg(group, signal) };
}

fn private_file(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?
        .write_all(text.as_bytes())
}

fn mcp_config(bridge: &McpBridge) -> Value {
    json!({ "mcpServers": { SERVER: {
        "type": "http",
        "url": bridge.url(),
        "headers": { "Authorization": format!("Bearer {}", bridge.token()) },
        // Milliseconds: 24 days, the longest a JavaScript timer can wait.
        "timeout": i32::MAX,
    }}})
}

/// What `agentos doctor` tells about the program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeCodeStatus {
    pub version: String,
    /// The plan of the login (`max`, `pro`), or how it signed in when the
    /// program names no plan. `None` when it is signed out.
    pub login: Option<String>,
}

/// Looks the program up and asks whether it is signed in. Sends no model
/// request. The error says what to do.
pub fn status(command: &str) -> Result<ClaudeCodeStatus, String> {
    let version = String::from_utf8_lossy(&ask(command, &["--version"])?)
        .trim()
        .to_owned();
    let answer = sign_in(command)?;
    let login = (answer["loggedIn"] == true).then(|| {
        ["subscriptionType", "authMethod"]
            .iter()
            .find_map(|field| answer[*field].as_str())
            .unwrap_or("signed in")
            .to_owned()
    });
    Ok(ClaudeCodeStatus { version, login })
}

/// Names as the program itself shows them to a person.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeCodeNames {
    /// The plan of the login, such as `Claude Max`.
    pub plan: Option<String>,
    /// By the name a model is chosen with: `opus` is `Opus 5.6`.
    pub models: HashMap<String, String>,
}

/// Starts the program to ask for those names, and ends it. Sends no model
/// request. `None` when it is missing or does not answer.
pub async fn names(command: &str) -> Option<ClaudeCodeNames> {
    let asking = async {
        // A folder of its own: no project is read for this.
        let folder = tempfile::tempdir().ok()?;
        let mut child = Command::new(find_program(command).ok()?)
            .args(["-p", "--verbose", "--setting-sources", ""])
            .args(["--strict-mcp-config", "--no-session-persistence"])
            .args(["--input-format", "stream-json"])
            .args(["--output-format", "stream-json"])
            .current_dir(folder.path())
            .env_clear()
            .envs(child_env(std::env::vars_os()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .ok()?;
        let question = json!({
            "type": "control_request",
            "request_id": "names",
            "request": { "subtype": "initialize" },
        });
        // Open until the answer is there: its end would end the program.
        let mut input = child.stdin.take()?;
        input
            .write_all(format!("{question}\n").as_bytes())
            .await
            .ok()?;
        input.flush().await.ok()?;
        let mut lines = BufReader::new(child.stdout.take()?).lines();
        while let Some(line) = lines.next_line().await.ok()? {
            let Ok(line) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if line["type"] == "control_response" {
                let _ = child.kill().await;
                return Some(names_in(&line["response"]["response"]));
            }
        }
        None
    };
    tokio::time::timeout(NAMES_WITHIN, asking).await.ok()?
}

fn names_in(answer: &Value) -> ClaudeCodeNames {
    let text = |value: &Value| {
        let text = value.as_str().map(str::trim);
        text.filter(|text| !text.is_empty()).map(str::to_owned)
    };
    let models = answer["models"].as_array().into_iter().flatten();
    ClaudeCodeNames {
        plan: text(&answer["account"]["subscriptionType"]),
        models: models
            .filter_map(|model| Some((text(&model["value"])?, text(&model["displayName"])?)))
            .collect(),
    }
}

/// What the program says about its login.
fn sign_in(command: &str) -> Result<Value, String> {
    serde_json::from_slice(&ask(command, &["auth", "status"])?)
        .map_err(|_| format!("`{command} auth status` gave no usable answer"))
}

/// Runs the program once and returns what it printed.
fn ask(command: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    std::process::Command::new(command)
        .args(args)
        .env_clear()
        .envs(child_env(std::env::vars_os()))
        .stdin(Stdio::null())
        .output()
        .map(|output| output.stdout)
        .map_err(|error| start_error(command, &error).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: usage.R-009
    #[tokio::test]
    async fn the_program_names_its_plan_and_models() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("claude");
        let command = program.display().to_string();
        // It answers only after the question, and then goes on running.
        let play = |answer: &str| {
            let script = format!(
                "#!/bin/sh\nread -r line\ncase \"$line\" in *initialize*) ;; *) exit 1;; esac\n\
                 echo 'not json'\necho '{answer}'\nexec sleep 60\n"
            );
            std::fs::write(&program, script).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&program, mode).unwrap();
        };
        let answer = |inner: Value| {
            json!({ "type": "control_response", "response": { "response": inner } }).to_string()
        };
        play(&answer(json!({
            "account": { "subscriptionType": "Claude Max" },
            "models": [
                { "value": "opus", "displayName": "Opus 5.6" },
                { "value": "nameless" },
            ],
        })));
        let named = names(&command).await.unwrap();
        assert_eq!(named.plan.as_deref(), Some("Claude Max"));
        assert_eq!(
            named.models,
            HashMap::from([("opus".to_owned(), "Opus 5.6".to_owned())])
        );
        // One that knows no names, and none at all.
        play(&answer(json!({ "account": { "subscriptionType": "" } })));
        assert_eq!(names(&command).await, Some(ClaudeCodeNames::default()));
        assert_eq!(names("/nonexistent/claude").await, None);
    }

    // spec: claude-subscription.R-003
    #[test]
    fn the_child_never_gets_an_api_key() {
        let source = [
            ("HOME", "/home/me"),
            ("LC_ALL", "C.UTF-8"),
            ("ANTHROPIC_API_KEY", "sk-ant-api"),
            ("ANTHROPIC_AUTH_TOKEN", "token"),
            ("ANTHROPIC_BASE_URL", "http://proxy"),
            ("CLAUDE_CODE_OAUTH_TOKEN", "sk-ant-oat"),
            ("AGENTOS_API_KEY", "secret"),
            ("CLAUDECODE", "1"),
        ]
        .map(|(name, value)| (OsString::from(name), OsString::from(value)));
        let env = child_env(source.into_iter());
        let has = |name: &str| env.iter().any(|(n, _)| n == name);
        for passed in ["HOME", "LC_ALL", "CLAUDE_CODE_OAUTH_TOKEN"] {
            assert!(has(passed), "{passed}");
        }
        for kept_out in [
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "AGENTOS_API_KEY",
            "CLAUDECODE",
        ] {
            assert!(!has(kept_out), "{kept_out}");
        }
    }
}
