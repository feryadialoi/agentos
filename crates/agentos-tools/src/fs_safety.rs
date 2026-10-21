//! Workspace containment helpers shared by filesystem tools.

use std::path::{Path, PathBuf};

use agentos_core::tool::ToolError;

/// Canonicalizes the workspace root.
pub fn canonical_workspace(root: &Path) -> Result<PathBuf, ToolError> {
    root.canonicalize()
        .map_err(|e| ToolError::Execution(format!("workspace root {}: {e}", root.display())))
}

/// Resolves a user/model-supplied path against the workspace root and
/// verifies it stays inside.
///
/// Two layers of protection:
/// 1. Lexical normalization *before* touching the filesystem — `..`
///    traversal beyond the root (and absolute paths, which `Path::join`
///    would otherwise silently rebase) are rejected deterministically,
///    whether or not the target exists.
/// 2. Symlink resolution via `canonicalize` — a link inside the workspace
///    that points outside is rejected.
///
/// The target must exist for the canonicalization step; tools that create
/// files should resolve the parent directory with this function instead.
pub fn resolve_in_workspace(root: &Path, requested: &str) -> Result<PathBuf, ToolError> {
    if requested.is_empty() {
        return Err(ToolError::InvalidInput("path must not be empty".into()));
    }

    let normalized = normalize_lexical(requested)
        .ok_or_else(|| ToolError::Execution(format!("path escapes workspace: {requested}")))?;

    // The workspace root itself (".") is a valid target for directory tools.
    let candidate = root.join(normalized);
    let canonical = match candidate.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ToolError::Execution(format!("path not found: {requested}")));
        }
        Err(e) => {
            return Err(ToolError::Execution(format!(
                "cannot resolve path {requested:?}: {e}"
            )));
        }
    };
    if !canonical.starts_with(root) {
        return Err(ToolError::Execution(format!(
            "path escapes workspace: {requested}"
        )));
    }
    Ok(canonical)
}

/// Lexically normalizes a requested path (relative to the workspace root).
///
/// Returns `None` when `..` would climb above the root. Absolute requests
/// are treated as root-relative: `Path::join` would otherwise replace the
/// workspace prefix wholesale.
fn normalize_lexical(requested: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for component in requested.split('/') {
        match component {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p.to_owned()),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traversals_are_rejected_lexically() {
        assert_eq!(normalize_lexical("a/b"), Some("a/b".into()));
        assert_eq!(normalize_lexical("a/../b"), Some("b".into()));
        assert_eq!(normalize_lexical("./a/./b"), Some("a/b".into()));
        assert_eq!(normalize_lexical("/etc/passwd"), Some("etc/passwd".into()));
        assert_eq!(normalize_lexical("../etc/passwd"), None);
        assert_eq!(normalize_lexical("a/../../etc/passwd"), None);
        assert_eq!(normalize_lexical("a/.."), Some("".into()));
    }
}
