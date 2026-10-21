//! Git-worktree isolation for subagent file operations.

use std::path::{Path, PathBuf};

/// Creates a detached git worktree under `<parent>/.agentos/worktrees/`
/// pointing at the current HEAD. The caller owns cleanup via
/// [`remove_worktree`].
pub fn create_worktree(parent: &Path, name: &str) -> Result<PathBuf, crate::MultiAgentError> {
    let worktrees = parent.join(".agentos").join("worktrees");
    std::fs::create_dir_all(&worktrees)
        .map_err(|e| crate::MultiAgentError::Workspace(e.to_string()))?;
    let unique = format!("{name}-{}", uuid::Uuid::now_v7().simple());
    let path = worktrees.join(unique);
    let output = std::process::Command::new("git")
        .current_dir(parent)
        .args(["worktree", "add", "--detach"])
        .arg(&path)
        .arg("HEAD")
        .output()
        .map_err(|e| crate::MultiAgentError::Git(e.to_string()))?;
    if !output.status.success() {
        return Err(crate::MultiAgentError::Git(format!(
            "worktree add failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(path)
}

/// Removes a worktree created by [`create_worktree`]; prunes the tree
/// even if the directory was mutated (the worktree's contents are
/// throwaway).
pub fn remove_worktree(path: &Path) -> Result<(), crate::MultiAgentError> {
    let parent = path
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .ok_or_else(|| crate::MultiAgentError::Git("worktree has no parent".into()))?;
    let output = std::process::Command::new("git")
        .current_dir(parent)
        .args(["worktree", "remove", "--force"])
        .arg(path)
        .output()
        .map_err(|e| crate::MultiAgentError::Git(e.to_string()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        // Best effort: if git refuses (e.g. tree already gone), at least
        // drop the directory so nothing dangles.
        let _ = std::fs::remove_dir_all(path);
        if !stderr.is_empty() {
            tracing::warn!(stderr, "worktree remove reported an error");
        }
    }
    Ok(())
}
