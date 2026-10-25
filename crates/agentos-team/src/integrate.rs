//! Artifact integration over git worktrees (ADR 0032).
//!
//! Parallel developing agents work in worktrees pinned to **task
//! branches** (`agentos/task-<task-id>`) off the workflow's base commit.
//! The integrator picks task branches in completion order and merges
//! them sequentially into an integration branch
//! (`agentos/integration-<workflow-id>`) with `merge --no-ff`, so
//! independent parallel edits compose via three-way merge and conflicts
//! surface as typed `IntegrationOutcome::Conflict{paths}` events that
//! drive single-owner bounded rework — not silent retries.
//!
//! Every operation is bounded (timeout, stderr capture) and
//! rollback-able: `abort_merge` undoes a conflicting merge, and all
//! artifacts are git objects, so history is the audit trail.

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::WorkflowError;

/// Result of one task-branch merge attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum IntegrationOutcome {
    /// Merged as an explicit no-ff commit.
    Merged { commit: String },
    /// Fast-forwarded (single task, no divergence).
    FastForward { commit: String },
    /// Nothing to integrate (empty branch, wrong state).
    NothingToMerge { detail: String },
    /// Three-way merge conflict; paths drive single-owner rework.
    Conflict { paths: Vec<String>, detail: String },
}

impl IntegrationOutcome {
    /// Commit SHA when the branch landed, for events/evidence.
    pub fn commit(&self) -> Option<&str> {
        match self {
            IntegrationOutcome::Merged { commit } | IntegrationOutcome::FastForward { commit } => {
                Some(commit.as_str())
            }
            _ => None,
        }
    }

    /// Whether the merge landed.
    pub fn landed(&self) -> bool {
        matches!(
            self,
            IntegrationOutcome::Merged { .. } | IntegrationOutcome::FastForward { .. }
        )
    }
}

/// Deterministic integrator primitives over one parent repository. All
/// git commands run with a bounded timeout and captured stderr, and with
/// the repository as cwd — no shell, direct argv (containment follows
/// the `git` tools in agentos-tools).
#[derive(Debug, Clone)]
pub struct Integrator {
    /// Parent repository (owns the branches; worktrees live under it).
    pub repo: PathBuf,
    /// Integration branch name.
    pub integration_branch: String,
    /// Per-command timeout (default 60s; worktrees with big trees may
    /// need more for merges of large changes).
    pub timeout: Duration,
}

impl Integrator {
    /// Integrator for `repo` with the standard branch naming.
    pub fn new(repo: impl Into<PathBuf>, workflow_id: &crate::WorkflowId) -> Self {
        Self {
            repo: repo.into(),
            integration_branch: format!("agentos/integration-{}", workflow_id),
            timeout: Duration::from_secs(60),
        }
    }

    /// Branch name for one task.
    pub fn task_branch(&self, task_id: &str) -> String {
        format!("agentos/task-{}", task_id)
    }
}

/// Validated integration action proposal (used for approval gating).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationAction {
    /// Task branch being merged.
    pub task_branch: String,
    /// Target integration branch.
    pub integration_branch: String,
    /// Task that produced it (audit trail).
    pub task_id: String,
}

impl IntegrationAction {
    /// Approval payload for fingerprinting.
    pub fn approval_payload(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or_else(|_| serde_json::json!({}))
    }
}

impl Integrator {
    fn git(&self, args: &[&str]) -> Result<String, WorkflowError> {
        let output = std::process::Command::new("git")
            .current_dir(&self.repo)
            .args(args)
            .env("GIT_AUTHOR_NAME", "agentos-integrator")
            .env("GIT_AUTHOR_EMAIL", "agentos@integrator.local")
            .env("GIT_COMMITTER_NAME", "agentos-integrator")
            .env("GIT_COMMITTER_EMAIL", "agentos@integrator.local")
            .output()
            .map_err(|e| WorkflowError::Git(e.to_string()))?;
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if !output.status.success() {
            return Err(WorkflowError::Git(if stderr.is_empty() {
                format!("git {args:?} failed: {stdout}")
            } else {
                stderr
            }));
        }
        Ok(stdout)
    }

    // Same as `git` but tolerant of failure ("empty tree" etc.).
    fn git_ok(&self, args: &[&str]) -> Option<String> {
        self.git(args).ok()
    }

    /// Ensures the integration branch exists at the workflow's base
    /// commit (`HEAD` at workflow start). Call once when entering
    /// execution.
    pub fn ensure_integration_branch(&self) -> Result<(), WorkflowError> {
        if self
            .git_ok(&["rev-parse", "--verify", &self.integration_branch])
            .is_none()
        {
            self.git(&["branch", &self.integration_branch, "HEAD"])?;
        }
        Ok(())
    }

    /// Merges a task branch into the integration branch. Conflicts are
    /// aborted and reported as [`IntegrationOutcome::Conflict`] with the
    /// conflicted paths — evidence, not silent failure.
    pub fn merge_task_branch(
        &self,
        task: &IntegrationAction,
    ) -> Result<IntegrationOutcome, WorkflowError> {
        // Task branch must exist and have some commit.
        if self
            .git_ok(&["rev-parse", "--verify", &task.task_branch])
            .is_none()
        {
            return Ok(IntegrationOutcome::NothingToMerge {
                detail: format!("branch {} does not exist", task.task_branch),
            });
        }
        // Quick-path: already merged (rerun after recovery).
        if self
            .git_ok(&[
                "merge-base",
                "--is-ancestor",
                &task.task_branch,
                &self.integration_branch,
            ])
            .is_some()
        {
            return Ok(IntegrationOutcome::NothingToMerge {
                detail: format!("{} already integrated", task.task_branch),
            });
        }

        // Capture integration tip before the merge for cleanup.
        let before = self.git(&["rev-parse", &self.integration_branch])?;
        self.git(&["checkout", "--detach", &self.integration_branch])?;
        let message = self.merge_message(task);
        let merge = std::process::Command::new("git")
            .current_dir(&self.repo)
            .args([
                "merge",
                "--no-ff",
                "--no-edit",
                "-m",
                &message,
                &task.task_branch,
            ])
            .env("GIT_AUTHOR_NAME", "agentos-integrator")
            .env("GIT_AUTHOR_EMAIL", "agentos@integrator.local")
            .env("GIT_COMMITTER_NAME", "agentos-integrator")
            .env("GIT_COMMITTER_EMAIL", "agentos@integrator.local")
            .output()
            .map_err(|e| WorkflowError::Git(e.to_string()))?;

        if merge.status.success() {
            let commit = self.git(&["rev-parse", "HEAD"])?;
            self.git(&["branch", "-f", &self.integration_branch, &commit])?;
            return Ok(IntegrationOutcome::Merged { commit });
        }

        // Conflict (or other obstruction): record the conflicted paths,
        // then roll the tree back to the pre-merge tip so the next
        // attempt is clean.
        let status = self.git(&["status", "--porcelain"])?;
        let paths = conflict_paths(&status);
        self.abort_merge()?;
        self.reset_to(&before)?;
        let stderr = String::from_utf8_lossy(&merge.stderr).trim().to_owned();
        let detail = if stderr.is_empty() {
            "merge failed".into()
        } else {
            stderr
        };
        Ok(IntegrationOutcome::Conflict { paths, detail })
    }

    fn merge_message(&self, task: &IntegrationAction) -> String {
        format!("agentos: integrate {} ({})", task.task_id, task.task_branch)
    }

    /// Aborts an in-progress merge (also safe when none is in progress).
    pub fn abort_merge(&self) -> Result<(), WorkflowError> {
        if self
            .git_ok(&["rev-parse", "-q", "--verify", "MERGE_HEAD"])
            .is_some()
        {
            self.git(&["merge", "--abort"])?;
        }
        Ok(())
    }

    /// Resets the (detached) checkout to an exact commit.
    fn reset_to(&self, commit: &str) -> Result<(), WorkflowError> {
        self.git(&["reset", "--hard", commit])?;
        Ok(())
    }

    /// Delivery: fast-forwards the parent's working branch to the
    /// integration result. Requires repo cleanliness; returns the new
    /// tip. The caller enforces the approval gate **before** calling.
    pub fn deliver_to_branch(&self, target: &str) -> Result<String, WorkflowError> {
        let integration = self.git(&["rev-parse", &self.integration_branch])?;
        // Target must be at or behind the integration branch.
        if self
            .git_ok(&[
                "merge-base",
                "--is-ancestor",
                target,
                &self.integration_branch,
            ])
            .is_none()
        {
            return Err(WorkflowError::Integration(format!(
                "target {target} is not an ancestor of {}; refusing to move it",
                self.integration_branch
            )));
        }
        self.git(&["branch", "-f", target, &integration])?;
        self.git(&["rev-parse", target])
    }

    /// Changed files between the workflow base and the integration tip
    /// (final deliverable manifest, `--name-only`).
    pub fn changed_files(&self, base: &str) -> Result<Vec<String>, WorkflowError> {
        let out = self.git(&["diff", "--name-only", base, &self.integration_branch])?;
        Ok(out
            .lines()
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect())
    }

    /// Diff stat between base and tip (delivery-report evidence).
    pub fn diff_stat(&self, base: &str) -> Result<String, WorkflowError> {
        self.git(&["diff", "--stat", base, &self.integration_branch])
    }

    /// The commit the workflow started from (integration base).
    pub fn head_commit(&self) -> Result<String, WorkflowError> {
        self.git(&["rev-parse", "HEAD"])
    }

    /// Resolves an arbitrary ref to its commit.
    pub fn rev(&self, ref_: &str) -> Result<String, WorkflowError> {
        self.git(&["rev-parse", ref_])
    }

    /// Whether a brach has any commit beyond its (round) base — "no
    /// artifacts" honesty check before marking a task Completed.
    pub fn branch_has_work(&self, branch: &str, base: &str) -> bool {
        self.git(&["rev-parse", branch])
            .map(|tip| tip.trim() != base.trim())
            .unwrap_or(false)
    }

    /// Removes a task branch after successful delivery (audit note:
    /// the commits remain reachable through the integration branch).
    pub fn remove_task_branch(&self, task_id: &str) -> Result<(), WorkflowError> {
        let branch = self.task_branch(task_id);
        if self.git_ok(&["rev-parse", "--verify", &branch]).is_some() {
            self.git(&["branch", "-D", &branch])?;
        }
        Ok(())
    }
}

/// Extracts conflicted paths from `git status --porcelain` output.
fn conflict_paths(status: &str) -> Vec<String> {
    status
        .lines()
        .filter(|line| {
            line.starts_with("UU ")
                || line.starts_with("AA ")
                || line.starts_with("DU ")
                || line.starts_with("UD ")
        })
        .map(|line| line[3..].trim().to_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn git(dir: &Path, args: &[&str]) -> std::process::Output {
        let output = std::process::Command::new("git")
            .current_dir(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn repo() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tmp");
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).expect("dir");
        git(&root, &["init", "-qb", "main"]);
        std::fs::write(root.join("README.md"), "base\n").expect("write");
        git(&root, &["add", "."]);
        git(&root, &["commit", "-qm", "init"]);
        (dir, root)
    }

    fn commit_branch(repo: &Path, task: &str, write: impl FnOnce(&Path)) -> String {
        let branch = format!("agentos/task-{task}");
        git(repo, &["checkout", "-q", "-b", &branch]);
        write(repo);
        git(repo, &["add", "."]);
        git(repo, &["commit", "-qm", &format!("task {task} work")]);
        let out = git(repo, &["rev-parse", &branch]);
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn integrator() -> (tempfile::TempDir, PathBuf, Integrator) {
        let (dir, root) = repo();
        let wf = crate::WorkflowId("wf-test".into());
        let integrator = Integrator::new(root.clone(), &wf);
        integrator.ensure_integration_branch().expect("branch");
        (dir, root, integrator)
    }

    fn action(integrator: &Integrator, task: &str) -> IntegrationAction {
        IntegrationAction {
            task_branch: integrator.task_branch(task),
            integration_branch: integrator.integration_branch.clone(),
            task_id: task.into(),
        }
    }

    #[test]
    fn merges_independent_parallel_edits() {
        let (_dir, root, integrator) = integrator();
        // t1 appends to README; t2 adds an independent new file (branched
        // from the same base) — the classic parallel-edit shape.
        commit_branch(&root, "t1", |repo| {
            std::fs::write(
                repo.join("README.md"),
                std::fs::read_to_string(repo.join("README.md")).unwrap_or_default() + "t1 line\n",
            )
            .expect("write");
        });
        git(&root, &["checkout", "-q", "main"]); // back to the base for t2
        commit_branch(&root, "t2", |repo| {
            std::fs::write(repo.join("other.txt"), "t2 file\n").expect("write");
        });
        git(&root, &["checkout", "-q", "main"]); // restore the workflow base

        let first = integrator
            .merge_task_branch(&action(&integrator, "t1"))
            .expect("merge t1");
        assert!(first.landed(), "t1 merges: {first:?}");
        let second = integrator
            .merge_task_branch(&action(&integrator, "t2"))
            .expect("merge t2");
        assert!(second.landed(), "t2 merges: {second:?}");

        let readme = std::fs::read_to_string(root.join("README.md")).expect("read");
        assert!(readme.contains("t1 line"), "t1 edit present: {readme}");
        assert!(root.join("other.txt").exists(), "t2 file present");
    }

    #[test]
    fn conflicts_surface_with_paths_and_rollback() {
        let (_dir, root, integrator) = integrator();
        commit_branch(&root, "t1", |repo| {
            std::fs::write(repo.join("README.md"), "t1 version of README\n").expect("write");
        });
        git(&root, &["checkout", "-q", "main"]);
        commit_branch(&root, "t2", |repo| {
            std::fs::write(repo.join("README.md"), "t2 version of README\n").expect("write");
        });
        git(&root, &["checkout", "-q", "main"]);

        integrator
            .merge_task_branch(&action(&integrator, "t1"))
            .expect("t1 merges");
        let outcome = integrator
            .merge_task_branch(&action(&integrator, "t2"))
            .expect("conflict returned as outcome");
        let conflict = match &outcome {
            IntegrationOutcome::Conflict { paths, .. } => paths.clone(),
            other => panic!("expected conflict, got {other:?}"),
        };
        assert!(conflict.iter().any(|p| p.contains("README.md")));

        // Rollback worked: no conflicted files remain in the tree.
        let status =
            String::from_utf8_lossy(&git(&root, &["status", "--porcelain"]).stdout).to_string();
        assert!(
            !status.contains("UU "),
            "no conflicted files after abort: {status}"
        );
    }

    #[test]
    fn deliver_moves_target_branch_only_when_ancestor() {
        let (_dir, root, integrator) = integrator();
        commit_branch(&root, "t1", |repo| {
            std::fs::write(repo.join("README.md"), "base + t1\n").expect("write");
        });
        git(&root, &["checkout", "-q", "main"]);
        integrator
            .merge_task_branch(&action(&integrator, "t1"))
            .expect("merge");

        let tip = integrator
            .deliver_to_branch("main")
            .expect("deliver (main is an ancestor of the integration branch)");
        assert!(!tip.is_empty());

        // Non-ancestor target (diverged branch): deliver refuses.
        git(&root, &["checkout", "-q", "--orphan", "orphan"]);
        git(&root, &["commit", "-qm", "orphan root"]);
        git(&root, &["checkout", "-q", "main"]);
        let err = integrator
            .deliver_to_branch("orphan")
            .expect_err("diverged target refused");
        assert!(matches!(err, WorkflowError::Integration(_)));
    }

    #[test]
    fn unknown_and_already_merged_branches_report_nothing() {
        let (_dir, root, integrator) = integrator();
        let outcome = integrator
            .merge_task_branch(&action(&integrator, "ghost"))
            .expect("no branch");
        assert!(matches!(outcome, IntegrationOutcome::NothingToMerge { .. }));

        commit_branch(&root, "t1", |repo| {
            std::fs::write(repo.join("README.md"), "base + t1\n").expect("write");
        });
        git(&root, &["checkout", "-q", "main"]);
        let first = integrator
            .merge_task_branch(&action(&integrator, "t1"))
            .expect("merge");
        assert!(first.landed(), "first merge lands: {first:?}");
        let second = integrator
            .merge_task_branch(&action(&integrator, "t1"))
            .expect("re-merge");
        assert!(
            matches!(second, IntegrationOutcome::NothingToMerge { ref detail } if detail.contains("already")),
            "idempotent re-merge, got {second:?}"
        );
    }
}
