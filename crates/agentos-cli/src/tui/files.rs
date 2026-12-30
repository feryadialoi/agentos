//! The files that the person can name with `@`.

use std::path::Path;
use std::process::{Command, Stdio};

/// So many are offered at once.
const MAX_SHOWN: usize = 50;
/// So many are looked at in a folder without git.
const MAX_WALKED: usize = 20_000;

/// The files under `folder`, relative to it, without those git ignores.
pub fn list(folder: &Path) -> Vec<String> {
    let git = Command::new("git")
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ])
        .current_dir(folder)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let mut files: Vec<String> = match git {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .split_terminator('\0')
            // Deleted, but still in the index.
            .filter(|path| folder.join(path).is_file())
            .map(str::to_owned)
            .collect(),
        _ => walk(folder),
    };
    files.sort_by_cached_key(|path| (path.matches('/').count(), path.clone()));
    files.dedup();
    files
}

fn walk(folder: &Path) -> Vec<String> {
    let is_hidden = |entry: &walkdir::DirEntry| {
        let name = entry.file_name().to_string_lossy();
        entry.depth() > 0 && (name.starts_with('.') || name == "node_modules" || name == "target")
    };
    walkdir::WalkDir::new(folder)
        .into_iter()
        .filter_entry(|entry| !is_hidden(entry))
        .flatten()
        .take(MAX_WALKED)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| Some(entry.path().strip_prefix(folder).ok()?.to_str()?.to_owned()))
        .collect()
}

/// Those that fit what is typed, the best first. None once it is complete.
pub fn matches<'a>(files: &'a [String], typed: &str) -> Vec<&'a str> {
    if files.iter().any(|path| path == typed) {
        return Vec::new();
    }
    let typed = typed.to_lowercase();
    let rank = |path: &str| {
        let path = path.to_lowercase();
        let name = path.rsplit('/').next().unwrap_or_default();
        let mut rest = path.chars();
        match () {
            () if name.starts_with(&typed) => Some(0),
            () if name.contains(&typed) => Some(1),
            () if path.contains(&typed) => Some(2),
            // `srvrts` finds `server/routes.rs`.
            () if typed.chars().all(|c| rest.any(|other| other == c)) => Some(3),
            () => None,
        }
    };
    let mut found: Vec<(i32, &str)> = files
        .iter()
        .filter_map(|path| Some((rank(path)?, path.as_str())))
        .collect();
    // The files themselves are sorted already.
    found.sort_by_key(|(rank, _)| *rank);
    found.truncate(MAX_SHOWN);
    found.into_iter().map(|(_, path)| path).collect()
}

/// `path` as it is written in a message.
pub fn mention(path: &str) -> String {
    match path.contains(char::is_whitespace) {
        true => format!("@\"{path}\" "),
        false => format!("@{path} "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: agentos-code.R-024
    #[test]
    fn the_name_of_a_file_counts_more_than_its_folder() {
        let files = [
            "README.md",
            "server/main.rs",
            "src/routes.rs",
            "server/routes.rs",
        ];
        let files = files.map(str::to_owned);
        let found = ["server/main.rs", "server/routes.rs", "src/routes.rs"];
        assert_eq!(matches(&files, "ser"), found);
        assert_eq!(matches(&files, "main"), ["server/main.rs"]);
        assert_eq!(matches(&files, "Read"), ["README.md"]);
        assert_eq!(matches(&files, "srvrts"), ["server/routes.rs"]);
        assert_eq!(matches(&files, "").len(), 4);
        assert!(matches(&files, "README.md").is_empty(), "it is complete");
        assert!(matches(&files, "xyz").is_empty());
    }

    #[test]
    fn a_folder_without_git_lists_what_is_not_hidden() {
        let dir = tempfile::tempdir().unwrap();
        for path in ["b.rs", "a/c d.rs", ".env", "target/x"] {
            let path = dir.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "").unwrap();
        }
        assert_eq!(list(dir.path()), ["b.rs", "a/c d.rs"]);
        assert_eq!(mention("a/c d.rs"), "@\"a/c d.rs\" ");
    }
}
