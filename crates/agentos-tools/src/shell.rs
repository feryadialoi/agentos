//! Shell execution tool with workspace-bound cwd, filtered environment,
//! output caps, timeouts, and process-group termination.
//!
//! This tool executes commands with the runtime process's own OS
//! privileges. It is containment hardening (cwd binding, env filtering,
//! kill-on-timeout), **not** an OS sandbox. Untrusted use requires the
//! planned sandbox backends.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::fs_safety::{canonical_workspace, resolve_in_workspace};
use crate::sandbox;
use crate::sandbox::SandboxPreference;
use crate::trunc::truncate_bytes;

/// Behavior knobs for the shell tool.
#[derive(Debug, Clone)]
pub struct ShellConfig {
    pub default_timeout: Duration,
    pub max_timeout: Duration,
    pub max_output_bytes: usize,
    /// Additional environment variable names inherited by commands.
    pub env_passthrough: Vec<String>,
    /// Sandbox backend (ADR 0014). Default off: unchanged behavior.
    pub sandbox: SandboxPreference,
}

impl Default for ShellConfig {
    fn default() -> Self {
        Self {
            default_timeout: Duration::from_secs(120),
            max_timeout: Duration::from_secs(600),
            max_output_bytes: 64 * 1024,
            env_passthrough: Vec::new(),
            sandbox: SandboxPreference::Off,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "ShellInput",
    description = "Run a shell command inside the workspace"
)]
struct ShellInput {
    /// Command to execute with `/bin/sh -c`.
    command: String,
    /// Working directory relative to the workspace root (default: root).
    #[serde(default)]
    cwd: Option<String>,
    /// Timeout in seconds; clamped to the configured maximum.
    #[serde(default)]
    timeout_secs: Option<u32>,
}

/// Executes shell commands inside the workspace (Unix only).
pub struct ShellTool {
    root: Arc<PathBuf>,
    schema: Value,
    config: ShellConfig,
}

impl ShellTool {
    /// Creates the tool rooted at `root` (canonicalized) with default config.
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Self::with_config(root, ShellConfig::default())
    }

    /// Creates the tool with custom configuration.
    pub fn with_config(root: &std::path::Path, config: ShellConfig) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(ShellInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
            config,
        })
    }
}

#[async_trait]
impl Tool for ShellTool {
    fn name(&self) -> &str {
        "shell"
    }

    fn description(&self) -> &str {
        "Execute a shell command (`/bin/sh -c`) inside the workspace. Returns stdout, stderr and the exit code. Non-zero exits are reported as errors."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ExternalProcess
    }

    fn timeout(&self) -> Duration {
        self.config.max_timeout
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed: ShellInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        if parsed.command.trim().is_empty() {
            return Err(ToolError::InvalidInput("command must not be empty".into()));
        }

        let cwd = resolve_in_workspace(&self.root, parsed.cwd.as_deref().unwrap_or("."))?;
        if !cwd.is_dir() {
            return Err(ToolError::InvalidInput(format!(
                "cwd {:?} is not a directory",
                parsed.cwd
            )));
        }

        let requested = parsed
            .timeout_secs
            .map(|s| Duration::from_secs(u64::from(s)))
            .unwrap_or(self.config.default_timeout);
        let timeout = requested.clamp(Duration::from_secs(1), self.config.max_timeout);

        let mut outer =
            match sandbox::prepare(self.config.sandbox, &cwd).map_err(ToolError::Execution)? {
                Some((program, args)) => {
                    let mut cmd = Command::new(&program);
                    for argument in &args {
                        cmd.arg(argument);
                    }
                    // Inside the sandbox, run the same sh shell.
                    cmd.arg("sh");
                    cmd
                }
                None => Command::new("sh"),
            };
        outer
            .arg("-c")
            .arg(&parsed.command)
            .current_dir(&cwd)
            .env_clear()
            .envs(filtered_env(&self.config.env_passthrough))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        // New process group so timeout/cancellation can kill the whole tree.
        outer.process_group(0);

        let mut child = outer
            .spawn()
            .map_err(|e| ToolError::Execution(format!("failed to spawn command: {e}")))?;
        let pid = child
            .id()
            .ok_or_else(|| ToolError::Execution("child process already exited".into()))?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ToolError::Execution("stdout not captured".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ToolError::Execution("stderr not captured".into()))?;

        let cap = self.config.max_output_bytes;
        let started = Instant::now();

        let run = async move {
            let (out, err, status) =
                tokio::join!(read_capped(stdout, cap), read_capped(stderr, cap), async {
                    child.wait().await
                });
            (out, err, status)
        };

        let (out, err, status) = tokio::select! {
            _ = ctx.cancellation.cancelled() => {
                kill_group(pid);
                return Err(ToolError::Cancelled);
            }
            _ = tokio::time::sleep(timeout) => {
                kill_group(pid);
                return Err(ToolError::Timeout(timeout));
            }
            result = run => result,
        };

        // Dropping `run` above drops the child handle; tokio's orphan reaper
        // collects the killed process, so no zombie remains.
        let out = out.map_err(|e| ToolError::Execution(format!("reading stdout failed: {e}")))?;
        let err = err.map_err(|e| ToolError::Execution(format!("reading stderr failed: {e}")))?;
        let status =
            status.map_err(|e| ToolError::Execution(format!("waiting on command failed: {e}")))?;

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (out_text, out_truncated) = truncate_bytes(&out, cap);
        let (err_text, err_truncated) = truncate_bytes(&err, cap);

        let exit_code = status.code().unwrap_or(-1);
        let metadata = serde_json::json!({
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "stdout_truncated": out_truncated,
            "stderr_truncated": err_truncated,
            "sandbox": self.config.sandbox.as_str(),
        });

        if status.success() {
            Ok(ToolOutput {
                content: format!("exit_code: 0\nstdout:\n{out_text}\nstderr:\n{err_text}"),
                metadata: Some(metadata),
            })
        } else {
            Err(ToolError::Execution(format!(
                "command failed with exit code {exit_code}\nstdout:\n{out_text}\nstderr:\n{err_text}"
            )))
        }
    }
}

/// Reads at most `cap + 1` bytes so overflow is detectable in one read.
async fn read_capped<R: AsyncRead + Unpin>(reader: R, cap: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    reader.take((cap + 1) as u64).read_to_end(&mut buf).await?;
    Ok(buf)
}

/// Kills the entire process group spawned by the tool.
#[cfg(unix)]
fn kill_group(pid: u32) {
    let pgid = pid as libc::pid_t;
    // ESRCH/SRCH if the group is already gone; nothing to do then.
    let _ = unsafe { libc::killpg(pgid, libc::SIGKILL) };
}

/// Environment variables inherited by shell commands: a safe baseline plus
/// the configured passthrough list. Secrets in other variables are filtered.
fn filtered_env(passthrough: &[String]) -> Vec<(String, String)> {
    let baseline = ["PATH", "HOME", "TMPDIR", "LANG", "SHELL", "TERM"];
    let mut keys: Vec<String> = baseline.iter().map(|s| (*s).to_owned()).collect();
    keys.extend(passthrough.iter().cloned());
    keys.sort();
    keys.dedup();
    keys.into_iter()
        .filter_map(|key| std::env::var(&key).ok().map(|value| (key, value)))
        .collect()
}
