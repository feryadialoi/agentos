//! Undoing what the file tools changed in the last run that changed files.
//!
//! The log is on disk, in the state directory of the workspace, so it still
//! works after the agent has exited. That directory is closed to the agent's
//! tools (see [`crate::fs_safety::is_private_state`]).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos_core::ids::RunId;
use agentos_core::tool::ToolError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::fs_safety::{
    atomic_write, canonical_workspace, lock_for_change, normalize_lexical, resolve_in_workspace,
};

/// Holds `run`, the id of the run it is about, and for every changed file
/// `<hash of its path>.json` and, unless the run created the file,
/// `<hash of its path>.before`.
const LOG_DIR: &str = ".agentos/undo";

#[derive(Serialize, Deserialize)]
struct Entry {
    /// Relative to the workspace.
    path: String,
    /// Hash of what the run last wrote.
    after: String,
    /// The run created the file.
    created: bool,
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Records the changes of one run, for the tools that change files.
#[derive(Clone)]
pub(crate) struct ChangeLog {
    run: RunId,
    /// Of this process: calls of one response run at the same time.
    writing: Arc<tokio::sync::Mutex<()>>,
}

impl ChangeLog {
    /// Clones and logs made for the same run by another tool work together,
    /// so each tool can make its own.
    pub(crate) fn new(run: RunId) -> Self {
        static WRITING: std::sync::LazyLock<Arc<tokio::sync::Mutex<()>>> =
            std::sync::LazyLock::new(Arc::default);
        Self {
            run,
            writing: WRITING.clone(),
        }
    }

    /// Notes that the run changed the file `path` of the workspace `root`
    /// from `before` (`None`: it did not exist) to `after`. The caller holds
    /// the lock of the file. A failure is only logged: the change is made,
    /// and a tool that calls it failed would mislead the model.
    pub(crate) async fn record(
        &self,
        root: &Path,
        path: &str,
        before: Option<Vec<u8>>,
        after: &[u8],
    ) {
        let (run, dir) = (self.run.to_string(), root.join(LOG_DIR));
        let Some(path) = normalize_lexical(path) else {
            return;
        };
        let entry = Entry {
            path,
            after: hash(after),
            created: before.is_none(),
        };
        let _writing = self.writing.lock().await;
        let saved = tokio::task::spawn_blocking(move || save(&dir, &run, entry, before)).await;
        if let Ok(Err(error)) = saved {
            tracing::warn!(%error, "this change cannot be undone: saving the file as it was failed");
        }
    }
}

fn read_entry(file: &Path) -> Option<Entry> {
    serde_json::from_slice(&std::fs::read(file).ok()?).ok()
}

fn save(dir: &Path, run: &str, mut entry: Entry, before: Option<Vec<u8>>) -> std::io::Result<()> {
    if std::fs::read_to_string(dir.join("run")).is_ok_and(|logged| logged != run) {
        std::fs::remove_dir_all(dir)?;
    }
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        // It holds copies of the project's files.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    // Copies of files do not belong in a commit.
    std::fs::write(dir.join(".gitignore"), "*\n")?;
    std::fs::write(dir.join("run"), run)?;
    let key = hash(entry.path.as_bytes());
    let entry_file = dir.join(format!("{key}.json"));
    if let Some(earlier) = read_entry(&entry_file) {
        // A later change of the same file: keep what was there before the run.
        entry.created = earlier.created;
    } else if let Some(before) = before {
        std::fs::write(dir.join(format!("{key}.before")), before)?;
    }
    std::fs::write(entry_file, serde_json::to_vec(&entry)?)
}

/// What [`undo`] did. Paths are relative to the workspace.
#[derive(Debug, Default, PartialEq)]
pub struct Undone {
    /// Files that are as they were before the run.
    pub restored: Vec<String>,
    /// Files the run had created, now deleted.
    pub removed: Vec<String>,
    /// Files left as they are, with the reason.
    pub left: Vec<(String, String)>,
}

/// Takes back what the file tools changed in the last run that changed files
/// in `workspace`. A file that something else changed since then is left as
/// it is, and stays in the log.
pub async fn undo(workspace: &Path) -> Result<Undone, ToolError> {
    let root = canonical_workspace(workspace)?;
    let dir = root.join(LOG_DIR);
    let mut undone = Undone::default();
    let Ok(files) = std::fs::read_dir(&dir) else {
        return Ok(undone);
    };
    let mut entries = Vec::new();
    for file in files.flatten().map(|file| file.path()) {
        if file.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        if let Some(entry) = read_entry(&file) {
            entries.push((entry, file));
        }
    }
    entries.sort_by(|(a, _), (b, _)| a.path.cmp(&b.path));
    for (entry, file) in entries {
        match take_back(&root, &entry, &file.with_extension("before")).await {
            Ok(()) => {
                let list = if entry.created {
                    &mut undone.removed
                } else {
                    &mut undone.restored
                };
                list.push(entry.path);
                let _ = std::fs::remove_file(file.with_extension("before"));
                let _ = std::fs::remove_file(file);
            }
            Err(reason) => undone.left.push((entry.path, reason)),
        }
    }
    if undone.left.is_empty() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(undone)
}

/// The error says why the file was left as it is.
async fn take_back(root: &Path, entry: &Entry, before: &Path) -> Result<(), String> {
    // The log is a file like any other, so its paths are checked again.
    let path: PathBuf = match resolve_in_workspace(root, &entry.path) {
        Ok(path) => path,
        Err(_) if !root.join(&entry.path).exists() => {
            return if entry.created {
                Ok(())
            } else {
                Err("deleted since".into())
            };
        }
        Err(error) => return Err(error.to_string()),
    };
    let _changing = lock_for_change(&path).await;
    let now = tokio::fs::read(&path).await.map_err(|e| e.to_string())?;
    let changed_since = hash(&now) != entry.after;
    if entry.created {
        if changed_since {
            return Err("changed since".into());
        }
        return tokio::fs::remove_file(&path)
            .await
            .map_err(|e| e.to_string());
    }
    let before = tokio::fs::read(before)
        .await
        .map_err(|e| format!("cannot read what it was before: {e}"))?;
    if now == before {
        return Ok(());
    }
    if changed_since {
        return Err("changed since".into());
    }
    let written = atomic_write(root, &entry.path, &before).await;
    written.map(drop).map_err(|e| e.to_string())
}
