//! The command that must pass before a run that changed files may finish.

use std::path::Path;
use std::time::{Duration, SystemTime};

use agentos_tools::fs_safety::SKIPPED_DIRS;

/// After this many failures the run ends and says that the check fails.
pub(crate) const MAX_FAILURES: u32 = 3;

/// Added to the system prompt, so the model neither runs the command itself
/// nor tells the person that nothing was checked.
pub(crate) fn announcement(command: &str) -> String {
    format!(
        "When you end your turn after changing files, `{command}` runs by itself, without an \
         approval. You get its output if it fails, and the person sees the result. So do not run \
         it only to verify your last change, and do not ask the person to run it."
    )
}

/// Added to the answer when the check passed.
pub(crate) fn passed_note(command: &str) -> String {
    format!("\n\n[Checked: `{command}` passes.]")
}

/// What the model is told when the check fails and it may go on.
pub(crate) fn failed_message(command: &str, output: &str, failures: u32) -> String {
    format!(
        "<finish-check>\nYou are not done yet: `{command}`, which must pass before this work counts \
         as finished, fails ({failures} of {MAX_FAILURES}). Fix the cause, not the check. If it \
         cannot pass, say why.\n{output}\n</finish-check>"
    )
}

/// Added to the answer when the run ends although the check fails.
pub(crate) fn gave_up_note(command: &str) -> String {
    format!("\n\n[Not finished: `{command}` still fails after {MAX_FAILURES} tries.]")
}

/// The `since` for [`changed_since`] of a run that starts now. Linux stamps
/// files with a clock that is up to one kernel tick (10 ms at most) behind,
/// so a file changed right after this would look older than the run.
pub(crate) fn run_start() -> SystemTime {
    SystemTime::now() - Duration::from_millis(10)
}

/// Whether a file in the workspace was written, added or removed since
/// `since`. Looks at the files and not at the tool calls, because a shell
/// command can change them too. Build output and `.git` do not count.
pub(crate) fn changed_since(folder: &Path, since: SystemTime) -> bool {
    let newer = |path: &Path| {
        path.symlink_metadata()
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| modified >= since)
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    // Folders after the files: most changes are found without going deeper.
    let mut folders = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if SKIPPED_DIRS.iter().any(|skipped| name == *skipped) {
            continue;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => folders.push(entry.path()),
            Ok(_) if newer(&entry.path()) => return true,
            _ => {}
        }
    }
    folders
        .iter()
        // A folder is newer when something in it was added or removed.
        .any(|folder| newer(folder) || changed_since(folder, since))
}

/// The files in the workspace that were written or added since `since`,
/// named from it. Symlinks do not count.
pub(crate) fn changed_files(workspace: &Path, since: SystemTime) -> Vec<String> {
    let mut found = Vec::new();
    let mut folders = vec![workspace.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let name = entry.file_name();
            if SKIPPED_DIRS.iter().any(|skipped| name == *skipped) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            let path = entry.path();
            if meta.is_dir() {
                folders.push(path);
            } else if meta.is_file() && meta.modified().is_ok_and(|at| at >= since) {
                let name = path.strip_prefix(workspace).unwrap_or(&path);
                found.push(name.to_string_lossy().into_owned());
            }
        }
    }
    found.sort();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: coding-harness.R-011
    #[test]
    fn it_sees_written_added_and_removed_files_but_not_build_output() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        for folder in ["src/deep", "target", ".git"] {
            std::fs::create_dir_all(at(folder)).unwrap();
        }
        std::fs::write(at("src/deep/a.rs"), "a").unwrap();
        std::fs::write(at("src/deep/b.rs"), "b").unwrap();
        let changed_by = |change: &dyn Fn()| {
            std::thread::sleep(Duration::from_millis(20));
            // With no pause before the change: that failed on Linux.
            let since = run_start();
            change();
            changed_since(dir.path(), since)
        };
        assert!(!changed_by(&|| {}));
        assert!(!changed_by(&|| {
            std::fs::read(at("src/deep/a.rs")).unwrap();
            std::fs::write(at("target/out"), "x").unwrap();
            std::fs::write(at(".git/index"), "x").unwrap();
        }));
        assert!(changed_by(
            &|| std::fs::write(at("src/deep/a.rs"), "c").unwrap()
        ));
        assert!(changed_by(
            &|| std::fs::write(at("src/deep/new.rs"), "n").unwrap()
        ));
        assert!(changed_by(
            &|| std::fs::remove_file(at("src/deep/b.rs")).unwrap()
        ));
    }
}
