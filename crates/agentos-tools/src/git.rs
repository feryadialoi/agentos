//! Git inspection tools (status, diff, commit) implemented over the `git`
//! binary with explicit arguments (no shell interpretation).

use std::path::Path;
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use agentos_core::tool::ToolError;

const GIT_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Git command result: stdout routed through the shared truncation
/// helpers, with an explicit truncation flag for tool metadata (the byte
/// caps on the read side bound how much is ever captured).
pub(crate) struct GitOutput {
    pub stdout: String,
    pub stdout_truncated: bool,
}

/// Runs `git <args>` in `root` with a bounded environment and output cap.
///
/// Arguments are passed directly (no `sh -c`), so the model cannot inject
/// shell syntax; each tool supports a fixed argument vocabulary.
pub(crate) async fn run_git(
    root: &Path,
    args: &[&str],
    cancel: &CancellationToken,
) -> Result<GitOutput, ToolError> {
    let mut command = Command::new("git");
    command
        .args(args)
        .current_dir(root)
        .env_clear()
        .envs(base_env())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = command
        .spawn()
        .map_err(|e| ToolError::Execution(format!("failed to spawn git: {e}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ToolError::Execution("git stdout not captured".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ToolError::Execution("git stderr not captured".into()))?;

    let run = async {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut out_pipe = stdout.take((MAX_OUTPUT_BYTES + 1) as u64);
        let mut err_pipe = stderr.take((MAX_OUTPUT_BYTES + 1) as u64);
        let _ = tokio::join!(
            out_pipe.read_to_end(&mut out),
            err_pipe.read_to_end(&mut err),
        );
        let status = child.wait().await;
        (out, err, status)
    };

    let (out, mut err, status) = tokio::select! {
        _ = cancel.cancelled() => return Err(ToolError::Cancelled),
        _ = tokio::time::sleep(GIT_TIMEOUT) => return Err(ToolError::Timeout(GIT_TIMEOUT)),
        result = run => result,
    };

    if err.len() > MAX_OUTPUT_BYTES {
        err.truncate(MAX_OUTPUT_BYTES);
    }
    let err_text = String::from_utf8_lossy(&err).into_owned();
    let status = status.map_err(|e| ToolError::Execution(format!("git wait failed: {e}")))?;

    if !status.success() {
        // git sends some failure narratives (e.g. "nothing to commit") to
        // stdout; surface both streams.
        let out_text = String::from_utf8_lossy(&out).into_owned();
        let detail = if err_text.trim().is_empty() {
            out_text.trim()
        } else {
            err_text.trim()
        };
        return Err(ToolError::Execution(format!(
            "git {} failed with exit code {}: {}",
            args.first().unwrap_or(&"git"),
            status.code().unwrap_or(-1),
            detail
        )));
    }
    // Truncate stdout through the shared helper so the flag is explicit
    // and tool callers can surface it in metadata (like shell.rs).
    use crate::trunc::truncate_bytes;
    let (stdout, stdout_truncated) = truncate_bytes(&out, MAX_OUTPUT_BYTES);
    Ok(GitOutput {
        stdout,
        stdout_truncated,
    })
}

/// Minimal environment for git (identity Windows/config may still read the
/// user's `${HOME}/.gitconfig` via HOME).
fn base_env() -> Vec<(String, String)> {
    ["PATH", "HOME", "LANG", "TMPDIR"]
        .iter()
        .filter_map(|key| {
            std::env::var(key)
                .ok()
                .map(|value| ((*key).to_owned(), value))
        })
        .collect()
}

/// Shared typed-input parse for git tools.
pub(crate) fn parse_input<T: serde::de::DeserializeOwned>(
    input: &serde_json::Value,
) -> Result<T, ToolError> {
    serde_json::from_value(input.clone()).map_err(|e| ToolError::InvalidInput(e.to_string()))
}

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolOutput};

use crate::fs_safety::{canonical_workspace, resolve_in_workspace};
use std::sync::Arc;

/// `git status --porcelain` wrapper.
pub struct GitStatusTool {
    root: Arc<std::path::PathBuf>,
    schema: Value,
}

impl GitStatusTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(GitStatusInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(title = "GitStatusInput", description = "Inspect repository status")]
struct GitStatusInput {}

#[async_trait]
impl Tool for GitStatusTool {
    fn name(&self) -> &str {
        "git_status"
    }

    fn description(&self) -> &str {
        "Show working tree status (branch + modified/untracked files) in porcelain format."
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

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let _parsed = parse_input::<GitStatusInput>(input)?;
        let out = run_git(
            &self.root,
            &["status", "--porcelain=v1", "--branch"],
            &ctx.cancellation,
        )
        .await?;
        Ok(ToolOutput {
            content: if out.stdout.trim().is_empty() {
                "(clean working tree)".into()
            } else {
                out.stdout
            },
            metadata: Some(serde_json::json!({
                "stdout_truncated": out.stdout_truncated,
            })),
        })
    }
}

/// `git diff` wrapper (working tree or staged).
pub struct GitDiffTool {
    root: Arc<std::path::PathBuf>,
    schema: Value,
}

impl GitDiffTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(GitDiffInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(title = "GitDiffInput", description = "Inspect repository changes")]
struct GitDiffInput {
    /// Show staged changes (default: working tree vs index).
    #[serde(default)]
    staged: Option<bool>,
    /// Context lines around hunks (default 3, max 10).
    #[serde(default)]
    context_lines: Option<u32>,
}

#[async_trait]
impl Tool for GitDiffTool {
    fn name(&self) -> &str {
        "git_diff"
    }

    fn description(&self) -> &str {
        "Show a unified diff of repository changes (working tree by default, staged with the `staged` flag)."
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

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed = crate::git::parse_input::<GitDiffInput>(input)?;
        let context = parsed.context_lines.unwrap_or(3).clamp(0, 10);
        let unified = format!("-U{context}");
        let mut args: Vec<&str> = vec!["diff", &unified];
        if parsed.staged.unwrap_or(false) {
            args.push("--cached");
        }
        let out = run_git(&self.root, &args, &ctx.cancellation).await?;
        if out.stdout.trim().is_empty() {
            return Ok(ToolOutput::text("(no changes)".to_owned()));
        }
        Ok(ToolOutput {
            content: out.stdout,
            metadata: Some(serde_json::json!({
                "stdout_truncated": out.stdout_truncated,
            })),
        })
    }
}

/// `git add` + `git commit` wrapper.
pub struct GitCommitTool {
    root: Arc<std::path::PathBuf>,
    schema: Value,
}

impl GitCommitTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(GitCommitInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "GitCommitInput",
    description = "Commit changes in the repository"
)]
struct GitCommitInput {
    /// Commit message.
    message: String,
    /// Stage every tracked+untracked change first (`git add -A`).
    #[serde(default)]
    add_all: Option<bool>,
    /// Specific workspace-relative paths to stage instead.
    #[serde(default)]
    paths: Option<Vec<String>>,
}

#[async_trait]
impl Tool for GitCommitTool {
    fn name(&self) -> &str {
        "git_commit"
    }

    fn description(&self) -> &str {
        "Commit staged changes, optionally staging first: `add_all` stages everything, `paths` stages specific workspace files."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ExternalProcess
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed = crate::git::parse_input::<GitCommitInput>(input)?;
        let message = parsed.message.trim();
        if message.is_empty() {
            return Err(ToolError::InvalidInput(
                "commit message must not be empty".into(),
            ));
        }
        if message.len() > 2000 {
            return Err(ToolError::InvalidInput("commit message too long".into()));
        }

        let add_all = parsed.add_all.unwrap_or(false);
        let paths = parsed.paths.unwrap_or_default();
        if add_all && !paths.is_empty() {
            return Err(ToolError::InvalidInput(
                "set either add_all or paths, not both".into(),
            ));
        }

        let mut staged_via: Option<Vec<std::path::PathBuf>> = None;
        if add_all {
            run_git(&self.root, &["add", "-A"], &ctx.cancellation).await?;
        } else if !paths.is_empty() {
            let mut resolved = Vec::with_capacity(paths.len());
            for path in &paths {
                resolved.push(resolve_in_workspace(&self.root, path)?);
            }
            let mut args = vec!["add", "--"];
            let literals: Vec<String> = resolved
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
            args.extend(literals.iter().map(String::as_str));
            run_git(&self.root, &args, &ctx.cancellation).await?;
            staged_via = Some(resolved);
        }

        let out = run_git(&self.root, &["commit", "-m", message], &ctx.cancellation).await?;

        let detail = if add_all {
            "all changes staged and committed".to_owned()
        } else if let Some(resolved) = &staged_via {
            format!("{} path(s) staged and committed", resolved.len())
        } else {
            "previously staged changes committed".to_owned()
        };
        // Include the first line of commit output (hash + summary) plus our
        // staging note; full capture is capped upstream by run_git.
        let summary = out.stdout.lines().next().unwrap_or_default().to_owned();
        Ok(ToolOutput {
            content: format!("committed: {summary} ({detail})"),
            metadata: Some(serde_json::json!({
                "hash_summary": summary,
                "detail": detail,
                "stdout_truncated": out.stdout_truncated,
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_core::tool::Tool;
    use tokio_util::sync::CancellationToken;

    fn ctx() -> ToolContext {
        ToolContext {
            workspace: std::path::PathBuf::default(),
            cancellation: CancellationToken::new(),
            approval: None,
            caller: None,
            owner: false,
        }
    }

    fn git_repo() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let setup = std::process::Command::new("git")
            .arg("init")
            .current_dir(&root)
            .env_remove("GIT_CONFIG_GLOBAL")
            .output()
            .unwrap();
        assert!(setup.status.success(), "git init failed");
        // A repo-local identity, so GitCommitTool can commit on machines with no global git
        // identity (CI runners).
        for (key, value) in [
            ("user.name", "Test Agent"),
            ("user.email", "test@agentos.local"),
        ] {
            let config = std::process::Command::new("git")
                .args(["config", key, value])
                .current_dir(&root)
                .output()
                .unwrap();
            assert!(config.status.success(), "git config {key} failed");
        }
        (dir, root)
    }

    fn git_commit_all(root: &std::path::Path) {
        let out = std::process::Command::new("git")
            .args(["add", "-A"])
            .current_dir(root)
            .env_remove("GIT_CONFIG_GLOBAL")
            .output()
            .unwrap();
        assert!(out.status.success());
        let name = std::env::var("GIT_AUTHOR_NAME").unwrap_or_else(|_| "Test Agent".into());
        let email =
            std::env::var("GIT_AUTHOR_EMAIL").unwrap_or_else(|_| "test@agentos.local".into());
        let out = std::process::Command::new("git")
            .args([
                "-c",
                &format!("user.name={name}"),
                "-c",
                &format!("user.email={email}"),
                "commit",
                "-m",
                "initial",
            ])
            .current_dir(root)
            .env_remove("GIT_CONFIG_GLOBAL")
            .output()
            .unwrap();
        assert!(out.status.success(), "git commit failed: {out:?}");
    }

    #[tokio::test]
    async fn status_reports_clean_and_dirty() {
        let (_dir, root) = git_repo();
        let tool = GitStatusTool::new(&root).unwrap();

        // Empty repo: still gives porcelain output.
        let out = tool.execute(&serde_json::json!({}), &ctx()).await.unwrap();
        assert!(out.content.contains("##"));

        std::fs::write(root.join("tracked.txt"), "hello").unwrap();
        git_commit_all(&root);
        std::fs::write(root.join("tracked.txt"), "changed").unwrap();

        let out = tool.execute(&serde_json::json!({}), &ctx()).await.unwrap();
        assert!(out.content.contains("M tracked.txt"), "{}", out.content);
        // Truncation metadata is surfaced like the shell tool does.
        let metadata = out.metadata.expect("metadata");
        assert_eq!(metadata["stdout_truncated"], serde_json::json!(false));
    }

    #[tokio::test]
    async fn diff_shows_working_tree_changes() {
        let (_dir, root) = git_repo();
        std::fs::write(root.join("a.txt"), "one\n").unwrap();
        git_commit_all(&root);
        std::fs::write(root.join("a.txt"), "one\ntwo\n").unwrap();

        let tool = GitDiffTool::new(&root).unwrap();
        let out = tool
            .execute(&serde_json::json!({"context_lines": 3}), &ctx())
            .await
            .unwrap();
        assert!(out.content.contains("+two"), "{}", out.content);

        // Empty diff reports a friendly marker, not an error.
        let out = tool
            .execute(&serde_json::json!({"staged": true}), &ctx())
            .await
            .unwrap();
        assert_eq!(out.content, "(no changes)");
    }

    #[tokio::test]
    async fn commit_stages_and_commits() {
        let (_dir, root) = git_repo();
        let tool = GitCommitTool::new(&root).unwrap();

        std::fs::write(root.join("new.txt"), "content").unwrap();
        let out = tool
            .execute(
                &serde_json::json!({"message": "add new.txt", "add_all": true}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(out.content.starts_with("committed:"));

        // Nothing to commit afterwards -> error with the git message.
        let err = tool
            .execute(&serde_json::json!({"message": "empty"}), &ctx())
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("nothing to commit") || message.contains("nothing added to commit"),
            "unexpected error: {message}"
        );

        // Path-scoped commit.
        std::fs::write(root.join("other.txt"), "data").unwrap();
        let out = tool
            .execute(
                &serde_json::json!({"message": "add other", "paths": ["other.txt"]}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(out.content.starts_with("committed:"));

        // Path traversal in paths must be rejected before git runs.
        let err = tool
            .execute(
                &serde_json::json!({"message": "escape", "paths": ["../../x"]}),
                &ctx(),
            )
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Execution(ref m) if m.contains("escapes workspace")));
    }

    #[tokio::test]
    async fn missing_git_is_reported_not_panic() {
        // Non-repo directory: git commands fail with an error result.
        let dir = tempfile::tempdir().unwrap();
        let tool = GitStatusTool::new(dir.path()).unwrap();
        let err = tool
            .execute(&serde_json::json!({}), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::Execution(_)));
    }
}
