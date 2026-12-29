//! Workspace containment helpers shared by filesystem tools.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use agentos_core::tool::ToolError;

/// Canonicalizes the workspace root.
pub fn canonical_workspace(root: &Path) -> Result<PathBuf, ToolError> {
    root.canonicalize()
        .map_err(|e| ToolError::Execution(format!("workspace root {}: {e}", root.display())))
}

/// Resolves the runtime-provided workspace, falling back to the tool's
/// registered root for legacy direct invocations. Runtime paths are
/// canonicalized before containment checks (notably `/var` → `/private/var`
/// on macOS).
pub fn effective_workspace(registered: &Path, runtime: &Path) -> Result<PathBuf, ToolError> {
    if runtime.as_os_str().is_empty() {
        Ok(registered.to_path_buf())
    } else {
        canonical_workspace(runtime)
    }
}

/// Waits until no other tool call of this process is changing `path`, and
/// keeps others out until the guard is dropped. Calls of one model response
/// run at the same time, and so do subagents in one workspace: without this,
/// two edits of a file read the same text and the later write drops the
/// earlier edit. Waiting calls go in the order they asked.
pub(crate) async fn lock_for_change(path: &Path) -> tokio::sync::OwnedMutexGuard<()> {
    type Locks = HashMap<PathBuf, Weak<tokio::sync::Mutex<()>>>;
    static LOCKS: LazyLock<Mutex<Locks>> = LazyLock::new(Mutex::default);

    // One file can have several names; a new file has only the one given.
    let key = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let lock = {
        let mut locks = LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
        locks.retain(|_, lock| lock.strong_count() > 0);
        match locks.get(&key).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(tokio::sync::Mutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        }
    };
    lock.lock_owned().await
}

/// Directory names that are never interesting to a coding agent, and must
/// never appear in profiles of workspace content.
pub const SKIPPED_DIRS: [&str; 7] = [
    ".git",
    "target",
    "node_modules",
    ".venv",
    "dist",
    "__pycache__",
    ".agentos",
];

/// Whether a file name holds secrets the agent must never read or write:
/// the AgentOS config (bot tokens, API keys), dotenv files and key
/// material. The config file lives in the workspace root, so without this
/// any read-only tool would hand its tokens to whoever is chatting.
pub fn is_protected_name(name: &str) -> bool {
    matches!(
        name,
        "agentos.jsonc" | "agentos.json" | "agentos.toml" | "mcp-auth.json" | ".env"
    ) || name.starts_with(".env.")
        || name.ends_with(".key")
        || name.ends_with(".pem")
}

/// The AgentOS state directory inside a workspace.
const STATE_DIR: &str = ".agentos";

/// The parts of the state directory that hold workspace content an agent
/// works with: knowledge documents and subagent worktrees. Everything else
/// there is the server's own state.
const STATE_DIR_CONTENT: [&str; 2] = ["knowledge", "worktrees"];

/// Whether `relative` (a path relative to the workspace root) points into
/// the server's own state: the legacy config (`.agentos/config.toml`), the
/// MCP OAuth token cache, the session, reminder, memory and coding
/// databases and their backups. None of it is workspace content, and the
/// token cache and config are plain text a read-only tool would hand over.
pub fn is_private_state(relative: &Path) -> bool {
    let mut parts = relative
        .components()
        .filter(|part| !matches!(part, std::path::Component::CurDir))
        .map(|part| part.as_os_str().to_string_lossy());
    match (parts.next(), parts.next()) {
        (Some(first), Some(second)) => {
            first == STATE_DIR && !STATE_DIR_CONTENT.contains(&second.as_ref())
        }
        _ => false,
    }
}

/// Whether `relative` is the state directory itself (`.agentos`). The
/// directory is not private as a path (its `knowledge` and `worktrees`
/// children are workspace content), but a command that starts in it reads
/// the databases and backups by bare file name.
pub fn is_state_dir_root(relative: &Path) -> bool {
    let mut parts = relative
        .components()
        .filter(|part| !matches!(part, std::path::Component::CurDir));
    matches!(
        (parts.next(), parts.next()),
        (Some(first), None) if first.as_os_str() == STATE_DIR
    )
}

/// Whether the file name of `path` is protected.
pub fn is_protected_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(is_protected_name)
}

/// Host paths no agent tool may touch: the directory of the config file
/// that was loaded (bot tokens), the data and backup directories and any
/// `security.protected_paths`. Set once at startup by the server, so a
/// path is judged by where it really points and not by its name.
static HOST_PROTECTED: std::sync::RwLock<Vec<PathBuf>> = std::sync::RwLock::new(Vec::new());

/// Registers host paths (files or directories) that agent tools must never
/// read or write. Relative paths are ignored: the caller resolves them
/// first. Both the spelling given and the path it really resolves to are
/// kept, so a later symlink swap cannot move a path out of the set.
pub fn protect_host_paths<I: IntoIterator<Item = PathBuf>>(paths: I) {
    let mut set = HOST_PROTECTED
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for path in paths {
        if !path.is_absolute() {
            continue;
        }
        let lexical = normalize_absolute(&path);
        let real = resolve_lenient(&lexical);
        for entry in [lexical, real] {
            if entry.parent().is_some() && !set.contains(&entry) {
                set.push(entry);
            }
        }
    }
}

/// The registered host paths.
pub fn protected_host_paths() -> Vec<PathBuf> {
    HOST_PROTECTED
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Collapses `.` and `..` without touching the filesystem. `..` at the root
/// stays at the root, as the kernel does.
pub fn normalize_absolute(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.parent().is_some() {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Where `path` really points: the full path canonicalized when it exists,
/// otherwise its deepest existing ancestor canonicalized with the rest
/// appended. This is how a new file under a symlinked directory is
/// followed.
pub fn resolve_lenient(path: &Path) -> PathBuf {
    let lexical = normalize_absolute(path);
    if let Ok(real) = lexical.canonicalize() {
        return real;
    }
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    let mut current = lexical.clone();
    loop {
        match current.canonicalize() {
            Ok(mut real) => {
                for part in rest.iter().rev() {
                    real.push(part);
                }
                return real;
            }
            Err(_) => match (current.file_name(), current.parent()) {
                (Some(name), Some(parent)) => {
                    rest.push(name.to_owned());
                    current = parent.to_path_buf();
                }
                _ => return lexical,
            },
        }
    }
}

/// The registered path that holds `path` (or is `path`), judged only by
/// the spelling. Cheap, for walkers that never follow links.
pub fn host_protected_lexical(path: &Path) -> Option<PathBuf> {
    let set = HOST_PROTECTED
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if set.is_empty() {
        return None;
    }
    let path = normalize_absolute(path);
    set.iter()
        .find(|protected| path.starts_with(protected))
        .cloned()
}

/// The registered path that holds `path`, judged by the spelling and by
/// where the path really points (symlinks, `..`).
pub fn host_protected(path: &Path) -> Option<PathBuf> {
    let set = protected_host_paths();
    if set.is_empty() || !path.is_absolute() {
        return None;
    }
    let lexical = normalize_absolute(path);
    let real = resolve_lenient(&lexical);
    set.into_iter()
        .find(|protected| lexical.starts_with(protected) || real.starts_with(protected))
}

/// Whether a path word with shell wildcards (`*`, `?`, `[`) could expand to
/// a protected path or something inside one: each leading segment of the
/// word is matched against the protected path's segments.
pub fn glob_may_reach_protected(word: &Path) -> Option<PathBuf> {
    let word_parts: Vec<String> = word
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    protected_host_paths().into_iter().find(|protected| {
        let protected_parts: Vec<String> = protected
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        word_parts.len() >= protected_parts.len()
            && protected_parts
                .iter()
                .zip(&word_parts)
                .all(|(real, pattern)| segment_matches(pattern, real))
    })
}

/// Shell-style match of one path segment: `*` any run, `?` and `[...]` one
/// character (a class is treated as any character, which only widens it).
fn segment_matches(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some(('*', rest)) => (0..=t.len()).any(|skip| go(rest, &t[skip..])),
            Some(('?', rest)) => !t.is_empty() && go(rest, &t[1..]),
            Some(('[', rest)) => {
                let close = rest.iter().position(|c| *c == ']');
                match close {
                    Some(close) => !t.is_empty() && go(&rest[close + 1..], &t[1..]),
                    None => t.first() == Some(&'[') && go(rest, &t[1..]),
                }
            }
            Some((c, rest)) => t.first() == Some(c) && go(rest, &t[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    go(&p, &t)
}

/// Whether `path`, a path inside the workspace `root`, is off limits to
/// agent tools: a protected file name, the server's own state or a
/// registered host path.
pub fn is_protected_in(root: &Path, path: &Path) -> bool {
    is_protected_path(path)
        || path.strip_prefix(root).is_ok_and(is_private_state)
        || host_protected(path).is_some()
}

fn reject_protected(root: &Path, path: &Path, requested: &str) -> Result<(), ToolError> {
    if is_protected_in(root, path) {
        return Err(ToolError::Execution(format!(
            "{requested} holds secrets and is not accessible to the agent"
        )));
    }
    Ok(())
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
    // Both the requested name and the resolved target: a symlink named
    // `notes.txt` pointing at `agentos.jsonc` is still the config.
    reject_protected(root, &candidate, requested)?;
    reject_protected(root, &canonical, requested)?;
    Ok(canonical)
}

/// Lexically normalizes a requested path (relative to the workspace root).
///
/// Returns `None` when `..` would climb above the root. Absolute requests
/// are treated as root-relative: `Path::join` with an absolute argument
/// would otherwise replace the workspace prefix wholesale.
pub(crate) fn normalize_lexical(requested: &str) -> Option<String> {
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

/// Writes `bytes` to a requested workspace path atomically.
/// Atomic is not enough for a change based on what the file held: hold
/// [`lock_for_change`] from the read to this write.
///
/// Atomicity/temp-file protocol: bytes go to a sibling temp file in the
/// same directory (required for atomic `rename`), are fsynced, then renamed
/// over the target — a reader never observes a partial write, and a crash
/// cannot corrupt the existing file.
///
/// Containment: lexical normalization rejects traversal/absolutes; if the
/// target already exists (possibly as a symlink), it is canonicalized and
/// must resolve inside the workspace, so we never replace a symlink that
/// points outside. The parent directory chain is also verified: the
/// deepest *existing* ancestor of the target's parent must canonicalize
/// inside the workspace (rejecting an intermediate symlinked component
/// such as `sub -> /outside` even when the target itself does not exist
/// yet), containment is re-verified after parent-directory creation, and
/// nothing is created before the first check passes.
pub async fn atomic_write(
    root: &Path,
    requested: &str,
    bytes: &[u8],
) -> Result<PathBuf, ToolError> {
    let candidate = prepare_write(root, requested).await?;
    replace_file(&candidate, bytes).await?;
    Ok(candidate)
}

/// Like [`atomic_write`], through `host` when it writes files. Returns what
/// the file holds now, which a host may have formatted.
pub(crate) async fn write_text(
    root: &Path,
    requested: &str,
    text: &str,
    host: Option<&std::sync::Arc<dyn crate::host::HostFiles>>,
) -> Result<Vec<u8>, ToolError> {
    let candidate = prepare_write(root, requested).await?;
    if let Some(host) = host {
        let done = host.write(&candidate, text).await.map_err(|error| {
            ToolError::Execution(format!("the editor did not write {requested}: {error}"))
        })?;
        if done {
            return tokio::fs::read(&candidate).await.map_err(|error| {
                ToolError::Execution(format!(
                    "the editor accepted {requested}, but the file cannot be read: {error}"
                ))
            });
        }
    }
    replace_file(&candidate, text.as_bytes()).await?;
    Ok(text.as_bytes().to_vec())
}

/// The checks before a write, and the missing parent directories.
async fn prepare_write(root: &Path, requested: &str) -> Result<PathBuf, ToolError> {
    let normalized = normalize_lexical(requested)
        .ok_or_else(|| ToolError::Execution(format!("path escapes workspace: {requested}")))?;
    if normalized.is_empty() {
        return Err(ToolError::InvalidInput("path must be a file".into()));
    }
    let candidate = root.join(normalized);
    reject_protected(root, &candidate, requested)?;
    // Callers canonicalize the root at construction, but the signature
    // takes it raw; canonicalize once per call so containment checks
    // below compare against the resolved root.
    let root_canonical = root
        .canonicalize()
        .map_err(|e| ToolError::Execution(format!("workspace root {}: {e}", root.display())))?;

    if let Ok(existing) = tokio::fs::symlink_metadata(&candidate).await {
        if existing.is_dir() {
            return Err(ToolError::Execution(format!("{requested} is a directory")));
        }
        if let Ok(canonical) = tokio::fs::canonicalize(&candidate).await {
            if !canonical.starts_with(&root_canonical) {
                return Err(ToolError::Execution(format!(
                    "path escapes workspace: {requested}"
                )));
            }
            reject_protected(&root_canonical, &canonical, requested)?;
        }
    }

    if let Some(parent) = candidate.parent() {
        // Containment before any directory creation: resolve the deepest
        // existing ancestor so a symlinked intermediate component meeting
        // the target's parent mid-chain is rejected, not walked through.
        let ancestor = deepest_existing_canonical(parent)
            .await
            .map_err(|e| ToolError::Execution(format!("cannot verify path {requested:?}: {e}")))?;
        if !ancestor.starts_with(&root_canonical) {
            return Err(ToolError::Execution(format!(
                "path escapes workspace: {requested}"
            )));
        }

        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| ToolError::Execution(format!("creating parent dirs: {e}")))?;

        // Re-verify after creation: create_dir_all may have descended
        // through a raced symlinked component; detached checks must still
        // hold for the parent that will hold the temp file and rename.
        let parent_canonical = tokio::fs::canonicalize(parent).await.map_err(|e| {
            ToolError::Execution(format!("cannot verify parent of {requested:?}: {e}"))
        })?;
        if !parent_canonical.starts_with(&root_canonical) {
            return Err(ToolError::Execution(format!(
                "path escapes workspace: {requested}"
            )));
        }
        // A new file under a parent that is a symlink into the server's
        // state has no target to resolve yet: check where it would land.
        if let Some(name) = candidate.file_name() {
            reject_protected(&root_canonical, &parent_canonical.join(name), requested)?;
        }
    }
    Ok(candidate)
}

/// Puts `bytes` in the place of the file `candidate`, all or nothing.
async fn replace_file(candidate: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    let unique = format!(
        "{}.agentos-tmp-{}-{}",
        candidate
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".into()),
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    let tmp = candidate.with_file_name(unique);

    {
        use tokio::io::AsyncWriteExt as _;
        let mut file = tokio::fs::File::create(&tmp)
            .await
            .map_err(|e| ToolError::Execution(format!("creating temp file: {e}")))?;
        file.write_all(bytes)
            .await
            .map_err(|e| ToolError::Execution(format!("writing temp file: {e}")))?;
        file.sync_all()
            .await
            .map_err(|e| ToolError::Execution(format!("syncing temp file: {e}")))?;
    }

    tokio::fs::rename(&tmp, candidate).await.map_err(|e| {
        // Clean the temp file before reporting; rename is atomic so the
        // original file (if any) is untouched.
        let tmp_path = tmp.clone();
        let original = e.to_string();
        tokio::spawn(async move {
            let _ = tokio::fs::remove_file(&tmp_path).await;
        });
        ToolError::Execution(format!("replacing file atomically: {original}"))
    })
}

/// Canonicalizes the deepest existing ancestor of `path`.
///
/// Walks up while components are missing (`NotFound`) so a target whose
/// parents do not exist yet is bounded by its nearest existing ancestor;
/// any other error is returned verbatim.
async fn deepest_existing_canonical(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    loop {
        match tokio::fs::canonicalize(&current).await {
            Ok(canonical) => return Ok(canonical),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        match current.parent() {
            Some(next) if next != current => current = next.to_path_buf(),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no existing ancestor",
                ));
            }
        }
    }
}

/// Whether a byte buffer looks like text (no NUL byte anywhere).
pub fn looks_like_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0)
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

    #[test]
    fn secrets_files_are_protected() {
        for name in [
            "agentos.jsonc",
            "agentos.json",
            ".env",
            ".env.local",
            "memoryos.key",
            "tls.pem",
        ] {
            assert!(is_protected_name(name), "{name}");
        }
        for name in [
            "agentos.jsonc.example",
            "env.rs",
            "keyboard.rs",
            "README.md",
        ] {
            assert!(!is_protected_name(name), "{name}");
        }
    }

    #[test]
    fn resolve_refuses_secrets_and_symlinks_to_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("agentos.jsonc"), "{\"bot_token\":\"x\"}").unwrap();
        std::fs::write(root.join("notes.txt"), "hi").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("agentos.jsonc"), root.join("link.txt")).unwrap();

        assert!(resolve_in_workspace(&root, "agentos.jsonc").is_err());
        assert!(resolve_in_workspace(&root, "./agentos.jsonc").is_err());
        assert!(resolve_in_workspace(&root, "notes.txt").is_ok());
        #[cfg(unix)]
        assert!(resolve_in_workspace(&root, "link.txt").is_err());
    }

    #[test]
    fn server_state_is_private_but_knowledge_and_worktrees_are_not() {
        for path in [
            ".agentos/mcp-auth.json",
            ".agentos/config.toml",
            ".agentos/sessions.sqlite3",
            ".agentos/backups/20261115T060000Z/manifest.json",
            "./.agentos/coding.sqlite3",
        ] {
            assert!(is_private_state(Path::new(path)), "{path}");
        }
        for path in [
            ".agentos",
            ".agentos/knowledge/notes.md",
            ".agentos/worktrees/a/src/main.rs",
            "docs/.agentos/notes.md",
            "src/main.rs",
        ] {
            assert!(!is_private_state(Path::new(path)), "{path}");
        }
        assert!(is_protected_name("agentos.toml"));
        assert!(is_protected_name("mcp-auth.json"));
    }

    #[tokio::test]
    async fn tools_cannot_reach_the_server_state_directory() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join(".agentos/knowledge")).unwrap();
        std::fs::write(root.join(".agentos/oauth-cache.json"), "{\"token\":\"x\"}").unwrap();
        std::fs::write(root.join(".agentos/config.toml"), "api_key = \"x\"").unwrap();
        std::fs::write(root.join(".agentos/knowledge/notes.md"), "notes").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join(".agentos"), root.join("state")).unwrap();
            std::os::unix::fs::symlink(
                root.join(".agentos/oauth-cache.json"),
                root.join("cache.txt"),
            )
            .unwrap();
        }

        for path in [
            ".agentos/oauth-cache.json",
            ".agentos/config.toml",
            "src/../.agentos/oauth-cache.json",
        ] {
            let error = resolve_in_workspace(&root, path).expect_err(path);
            assert!(error.to_string().contains("holds secrets"), "{path}");
        }
        assert!(resolve_in_workspace(&root, ".agentos/knowledge/notes.md").is_ok());
        #[cfg(unix)]
        {
            assert!(resolve_in_workspace(&root, "cache.txt").is_err());
            assert!(resolve_in_workspace(&root, "state/oauth-cache.json").is_err());
            // A new file through the symlinked directory has no target yet.
            assert!(atomic_write(&root, "state/new.json", b"{}").await.is_err());
            assert!(!root.join(".agentos/new.json").exists());
        }
        assert!(
            atomic_write(&root, ".agentos/sessions.sqlite3", b"x")
                .await
                .is_err()
        );
        assert!(
            atomic_write(&root, ".agentos/knowledge/new.md", b"ok")
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn registered_host_paths_are_refused_through_every_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let vault = root.join("vault");
        std::fs::create_dir_all(vault.join("inner")).unwrap();
        std::fs::write(vault.join("agentos.env"), "KEY=1").unwrap();
        std::fs::write(vault.join("inner/data.txt"), "x").unwrap();
        std::fs::write(root.join("open.txt"), "ok").unwrap();
        std::os::unix::fs::symlink(&vault, root.join("shortcut")).unwrap();
        std::os::unix::fs::symlink(vault.join("agentos.env"), root.join("env-link")).unwrap();
        protect_host_paths([vault.clone()]);

        for path in [
            "vault/agentos.env",
            "vault/inner/data.txt",
            "vault",
            "./vault/../vault/agentos.env",
            "open.txt/../vault/agentos.env",
            "shortcut/agentos.env",
            "shortcut",
            "env-link",
        ] {
            assert!(resolve_in_workspace(&root, path).is_err(), "{path}");
        }
        assert!(resolve_in_workspace(&root, "open.txt").is_ok());
        for path in [
            "vault/new.txt",
            "shortcut/new.txt",
            "vault/inner/deep/new.txt",
        ] {
            assert!(atomic_write(&root, path, b"x").await.is_err(), "{path}");
        }
        assert!(!vault.join("new.txt").exists());
        assert!(!vault.join("inner/deep").exists());
        assert!(atomic_write(&root, "fine.txt", b"x").await.is_ok());
        assert!(host_protected_lexical(&vault.join("inner")).is_some());
        assert!(host_protected_lexical(&root.join("open.txt")).is_none());
    }

    #[test]
    fn wildcard_words_match_protected_segments() {
        assert!(segment_matches("agent*", "agentos"));
        assert!(segment_matches("a?entos", "agentos"));
        assert!(segment_matches("[a]gentos", "agentos"));
        assert!(segment_matches("*", "agentos"));
        assert!(!segment_matches("agent", "agentos"));
        assert!(!segment_matches("ag*x", "agentos"));
    }

    #[tokio::test]
    async fn atomic_write_refuses_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        assert!(atomic_write(&root, ".env", b"X=1").await.is_err());
        assert!(!root.join(".env").exists());
    }
}
