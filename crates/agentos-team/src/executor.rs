//! Task execution (§3D): resolves an isolated workspace per round,
//! builds the model-facing prompt, and converts child-run results into
//! engine-facing outcomes with integration artifacts.
//!
//! Worktrees for *developing* tasks are created here (not by the
//! multi-runtime) so each round gets its own task branch; rework rounds
//! branch off the integration tip (ADR 0032). Branches:
//! `agentos/task-<id>` (round 1) and `agentos/task-<id>-r<n>` (rework).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use agentos_core::Usage;
use agentos_multi::{ChildOutcome, ChildStatus};

use crate::comm::{AgentMessage, MessageKind, MessagePayload};
use crate::error::WorkflowError;
use crate::plan::TaskDef;
use crate::state::TaskState;

/// Where one task execution happened and what got produced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskExecutionArtifacts {
    pub task_id: String,
    /// Execution round (1 = first attempt; higher = bounded rework).
    pub round: u32,
    /// Task branch carrying the artifacts (isolated runs only).
    pub branch: Option<String>,
    /// Worktree path (removed by the engine after a successful merge).
    pub worktree: Option<PathBuf>,
    /// Base commit/branch the worktree was created from.
    pub base: Option<String>,
}

/// The result of one executed task round.
#[derive(Debug, Clone)]
pub struct TaskOutcome {
    pub task_id: String,
    /// Child agent that executed (envelope attribution).
    pub agent_name: Option<String>,
    /// Terminal child status (`Completed`/`Failed`/`Cancelled`).
    pub status: ChildStatus,
    /// Final assistant text (round report for workflow history).
    pub text: String,
    pub usage: Usage,
    pub turns: u32,
    pub tool_calls: u32,
    /// Structured coordination produced during the run (persisted by
    /// the engine once; deduplicated by envelope id).
    pub messages: Vec<AgentMessage>,
    /// Round artifacts (worktree/branch for the integrator).
    pub artifacts: TaskExecutionArtifacts,
}

impl TaskOutcome {
    /// Builds from a multi-runtime child outcome + round artifacts.
    /// Envelopes missing their workflow id (fresh frames) acquire it
    /// here so persistence is valid.
    pub fn from_child(
        workflow_id: crate::WorkflowId,
        child: ChildOutcome,
        artifacts: &TaskExecutionArtifacts,
    ) -> Self {
        let mut messages = Vec::new();
        for frame in &child.outbox {
            match AgentMessage::from_mailbox_frame(frame) {
                Some(mut envelope) => {
                    if envelope.workflow_id.0.is_empty() {
                        envelope.workflow_id = workflow_id.clone();
                    }
                    if envelope.task_id.is_none() {
                        envelope.task_id = Some(artifacts.task_id.clone());
                    }
                    messages.push(envelope);
                }
                None => messages.push(AgentMessage::new(
                    workflow_id.clone(),
                    MessageKind::ProgressUpdate,
                    child.agent.clone(),
                    "supervisor",
                    Some(artifacts.task_id.clone()),
                    format!("{}/{}/{}", child.agent, artifacts.task_id, frame.from),
                    MessagePayload::Text {
                        text: frame.body.clone(),
                    },
                )),
            }
        }
        Self {
            task_id: artifacts.task_id.clone(),
            agent_name: Some(child.agent.clone()),
            status: child.status.clone(),
            text: child.text.clone(),
            usage: child.usage,
            turns: child.turns,
            tool_calls: child.tool_calls,
            messages,
            artifacts: artifacts.clone(),
        }
    }

    /// Terminal task-state mapping with honest reason text.
    pub fn terminal_state(&self) -> (TaskState, String) {
        match &self.status {
            ChildStatus::Completed => (TaskState::Completed, "completed".into()),
            ChildStatus::Failed { error } => (TaskState::Failed, format!("failed: {error}")),
            ChildStatus::Cancelled => (TaskState::Cancelled, "cancelled".into()),
        }
    }
}

/// Builds the model-facing prompt for one task execution round.
pub struct TaskPrompt;

impl TaskPrompt {
    /// Renders the assignment prompt: description, acceptance criteria,
    /// workspace/branch guidance, dependency reports, and rework notes.
    pub fn render(
        task: &TaskDef,
        dep_reports: &[(String, String)],
        artifacts: &TaskExecutionArtifacts,
        notes: Option<&str>,
    ) -> String {
        let mut out = String::new();
        out.push_str("TASK ");
        out.push_str(&task.id);
        out.push_str(": ");
        out.push_str(&task.title);
        out.push('\n');
        out.push_str(&task.description);
        out.push('\n');
        out.push_str("\nACCEPTANCE CRITERIA (all must hold):\n");
        for (index, criterion) in task.acceptance_criteria.iter().enumerate() {
            out.push_str(&format!("  {}. {}\n", index + 1, criterion));
        }
        match &artifacts.worktree {
            Some(worktree) => {
                out.push_str(&format!(
                    "\nYou work in an isolated git worktree at {}.\nThe task branch is `{}`: work created there must be committed to that branch before you finish (clear commit message).\n",
                    worktree.display(),
                    artifacts.branch.clone().unwrap_or_default(),
                ));
            }
            None => {
                out.push_str("\nYou work in the shared workspace; make no destructive changes.\n");
            }
        }
        if let Some(notes) = notes.filter(|n| !n.trim().is_empty()) {
            out.push_str("\nNOTES FROM YOUR LAST ROUND:\n");
            out.push_str(notes.trim());
            out.push('\n');
        }
        if !dep_reports.is_empty() {
            out.push_str("\nCONTEXT FROM COMPLETED DEPENDENCIES:\n");
            for (id, report) in dep_reports {
                out.push_str(&format!("  - {id}: {report}\n"));
            }
        }
        out.push_str(
            "\nCOMMUNICATION: use the `workflow_message` tool to send structured\n\
             progress, artifact handoffs, questions, failures, or completions.\n\
             Critical: when the task is done, send a completion report; on\n\
             failure send a failure report with the reason.\n",
        );
        out
    }
}

/// Removes a task worktree (best-effort; artifacts live on the branch).
pub fn remove_worktree(worktree: &Path) {
    let _ = agentos_multi::isolation::remove_worktree(worktree);
}

/// Creates the per-round task worktree attached to the round branch at
/// `base`. Re-pointing an existing branch at `base` covers rework
/// rounds (fresh work on top of the integration state).
pub fn create_task_worktree(
    parent: &Path,
    task_id: &str,
    round: u32,
    base: &str,
) -> Result<TaskExecutionArtifacts, WorkflowError> {
    let branch = if round <= 1 {
        format!("agentos/task-{task_id}")
    } else {
        format!("agentos/task-{task_id}-r{round}")
    };
    let worktrees = parent.join(".agentos").join("worktrees");
    std::fs::create_dir_all(&worktrees)
        .map_err(|e| WorkflowError::Git(format!("worktree dir: {e}")))?;
    let worktree = worktrees.join(format!("{task_id}-r{round}"));

    // Re-point an existing branch at the round base (rework rounds).
    let _ = std::process::Command::new("git")
        .current_dir(parent)
        .args(["branch", "-f", &branch, base])
        .output();

    spawn_worktree_add(parent, &worktree, base, &branch)?;
    Ok(TaskExecutionArtifacts {
        task_id: task_id.to_owned(),
        round,
        branch: Some(branch),
        worktree: Some(worktree),
        base: Some(base.to_owned()),
    })
}

fn git(dir: &Path, args: &[&str]) -> Result<std::process::Output, WorkflowError> {
    std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .map_err(|e| WorkflowError::Git(e.to_string()))
}

fn spawn_worktree_add(
    parent: &Path,
    worktree: &Path,
    base: &str,
    branch: &str,
) -> Result<(), WorkflowError> {
    let run_add = || {
        std::process::Command::new("git")
            .current_dir(parent)
            .args(["worktree", "add", "--detach"])
            .arg(worktree)
            .arg(base)
            .output()
            .map_err(|e| WorkflowError::Git(e.to_string()))
    };
    let output = run_add()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let retryable = stderr.contains("already exists")
            || stderr.contains("missing but already registered worktree");
        if retryable {
            // Stale tree from an interrupted round: prune and retry once
            // (deterministic recovery of interrupted scheduling).
            let _ = std::fs::remove_dir_all(worktree);
            let _ = git(parent, &["worktree", "prune"]);
            let retry = run_add()?;
            if !retry.status.success() {
                return Err(WorkflowError::Git(format!(
                    "worktree add failed after prune: {}",
                    String::from_utf8_lossy(&retry.stderr).trim()
                )));
            }
        } else {
            return Err(WorkflowError::Git(format!("worktree add failed: {stderr}")));
        }
    }
    // Attach the round branch as the worktree's checked-out branch.
    let attach = git(worktree, &["checkout", "-q", branch])?;
    if !attach.status.success() {
        let stderr = String::from_utf8_lossy(&attach.stderr).trim().to_owned();
        return Err(WorkflowError::Git(format!(
            "worktree branch attach failed: {stderr}"
        )));
    }
    Ok(())
}

/// Commits whatever the agent left uncommitted under the integrator's
/// identity so artifacts survive worktree cleanup (controlled
/// integration, deterministic message).
pub fn ensure_committed(worktree: &Path, task_id: &str, round: u32) -> Result<(), WorkflowError> {
    let status = git(worktree, &["status", "--porcelain"])?;
    let status = String::from_utf8_lossy(&status.stdout).trim().to_owned();
    if status.is_empty() {
        return Ok(()); // nothing left uncommitted
    }
    let add = git(worktree, &["add", "-A"])?;
    if !add.status.success() {
        return Err(WorkflowError::Git(format!(
            "staging artifacts failed: {}",
            String::from_utf8_lossy(&add.stderr).trim()
        )));
    }
    let message = format!("agentos: task {task_id} round {round} artifacts");
    let commit = std::process::Command::new("git")
        .current_dir(worktree)
        .args(["commit", "-qm", &message])
        .env("GIT_AUTHOR_NAME", "agentos-integrator")
        .env("GIT_AUTHOR_EMAIL", "agentos@integrator.local")
        .env("GIT_COMMITTER_NAME", "agentos-integrator")
        .env("GIT_COMMITTER_EMAIL", "agentos@integrator.local")
        .output()
        .map_err(|e| WorkflowError::Git(e.to_string()))?;
    if !commit.status.success() {
        let stderr = String::from_utf8_lossy(&commit.stderr).trim().to_owned();
        return Err(WorkflowError::Git(format!(
            "artifact commit failed: {stderr}"
        )));
    }
    Ok(())
}

/// Whether the round worktree still has unpublished work (honest
/// failure evidence, not a silent drop). Call after ensure_committed.
pub fn worktree_clean(worktree: &Path) -> bool {
    git(worktree, &["status", "--porcelain"])
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().is_empty())
        .unwrap_or(true)
}
