//! Workspace validation (v0.12): read-only inspection of a candidate
//! workflow workspace — the same facts the engine and integrator will
//! depend on at run time, surfaced *before* start so the UI can show
//! branch, dirty state, and worktree compatibility up front. No writes:
//! every check is a read-only git command (§8 server capabilities).

use serde::Serialize;

/// What the engine needs to know about a workspace before running.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceInfo {
    /// The path that was inspected (canonicalized when it exists).
    pub path: String,
    /// The path exists on disk.
    pub exists: bool,
    /// It is (inside) a git repository the engine can use.
    pub is_git_repo: bool,
    /// Current checked-out branch (`HEAD` on detached HEAD).
    pub branch: Option<String>,
    /// Commit the integration branch starts from.
    pub head_commit: Option<String>,
    /// Uncommitted changes exist (`git status --porcelain` non-empty).
    pub dirty: bool,
    /// Number of dirty paths.
    pub dirty_count: usize,
    /// `git worktree` works here (throwaway task worktrees need it).
    pub worktree_compatible: bool,
    /// First blocking problem, when the workspace cannot be used.
    pub error: Option<String>,
}

impl WorkspaceInfo {
    fn blocked(path: &str, error: String) -> Self {
        Self {
            path: path.to_owned(),
            exists: std::path::Path::new(path).exists(),
            is_git_repo: false,
            branch: None,
            head_commit: None,
            dirty: false,
            dirty_count: 0,
            worktree_compatible: false,
            error: Some(error),
        }
    }
}

/// Runs one git command in `dir`, returning trimmed stdout.
fn git(dir: &std::path::Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Inspects `path` without mutating anything. Never panics; a missing
/// git binary or unreadable path surfaces as `error`.
pub fn inspect(path: &std::path::Path) -> WorkspaceInfo {
    let path_text = path.to_string_lossy().into_owned();
    if !path.exists() {
        return WorkspaceInfo::blocked(
            &path_text,
            "The path does not exist on this machine.".into(),
        );
    }
    if !path.is_dir() {
        return WorkspaceInfo::blocked(&path_text, "The path is not a directory.".into());
    }
    // Inside a repo? (works for subdirectories and linked worktrees)
    if let Err(error) = git(path, &["rev-parse", "--git-dir"]) {
        return WorkspaceInfo::blocked(&path_text, format!("Not a git repository: {error}"));
    }
    let mut info = WorkspaceInfo {
        path: path_text.clone(),
        exists: true,
        is_git_repo: true,
        branch: None,
        head_commit: None,
        dirty: false,
        dirty_count: 0,
        worktree_compatible: false,
        error: None,
    };
    info.branch = git(path, &["rev-parse", "--abbrev-ref", "HEAD"]).ok();
    info.head_commit = git(path, &["rev-parse", "HEAD"])
        .ok()
        .map(|c| c[..12].to_owned());
    if let Ok(status) = git(path, &["status", "--porcelain"]) {
        info.dirty_count = status.lines().filter(|l| !l.trim().is_empty()).count();
        info.dirty = info.dirty_count > 0;
    }
    info.worktree_compatible = git(path, &["worktree", "list"]).is_ok();
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_non_repo_paths_block_with_a_reason() {
        let missing = inspect(std::path::Path::new("/nonexistent/agentos-ws-check"));
        assert!(!missing.exists);
        assert!(missing.error.is_some());

        let dir = std::env::temp_dir().join(format!("agentos-ws-nogit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let info = inspect(&dir);
        assert!(info.exists);
        assert!(!info.is_git_repo);
        assert!(info.error.is_some());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn real_repo_reports_branch_dirty_state_and_worktrees() {
        let dir = std::env::temp_dir().join(format!("agentos-ws-git-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        git(&dir, &["init", "-q"]).expect("init");
        git(
            &dir,
            &[
                "-c",
                "user.email=t@t",
                "-c",
                "user.name=t",
                "commit",
                "--allow-empty",
                "-qm",
                "init",
            ],
        )
        .expect("commit");
        std::fs::write(dir.join("dirty.txt"), "uncommitted").expect("dirty file");

        let info = inspect(&dir);
        assert!(info.is_git_repo);
        assert!(info.branch.is_some());
        assert!(info.head_commit.is_some());
        assert!(info.dirty);
        assert_eq!(info.dirty_count, 1);
        assert!(info.worktree_compatible);
        assert!(info.error.is_none());
        std::fs::remove_dir_all(&dir).ok();
    }
}
