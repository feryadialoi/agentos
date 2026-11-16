//! The host paths agent tools must never touch, worked out at startup from
//! the config that was really loaded.

use std::path::{Path, PathBuf};

/// What `agentos serve` protects, before it is registered with the tools:
///
/// - the real directory of each config file that was loaded (symlinks
///   resolved), because it holds the bot tokens and the env file. When that
///   directory is the workspace itself, only the file is protected: the
///   directory holds the workspace the agent works in;
/// - every database the server opens, with its directory when that
///   directory is outside the workspace (and not an ancestor of it);
/// - the backup directory;
/// - `security.protected_paths`, relative entries taken from the config
///   directory.
///
/// The state directory `.agentos` inside the workspace has its own rule in
/// the tools and is not repeated here.
pub fn host_paths(
    workspace: &Path,
    config_files: &[PathBuf],
    databases: &[PathBuf],
    backup_dir: &Path,
    extra: &[String],
) -> Vec<PathBuf> {
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut out: Vec<PathBuf> = Vec::new();
    let mut config_dir = workspace.clone();

    // A directory is protected unless it is the workspace or holds it.
    let directory = |out: &mut Vec<PathBuf>, dir: &Path| {
        let dir = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            workspace.join(dir)
        };
        if !workspace.starts_with(&dir) {
            out.push(dir);
        }
    };

    for file in config_files {
        let real = file.canonicalize().unwrap_or_else(|_| file.clone());
        out.push(real.clone());
        if let Some(dir) = real.parent() {
            config_dir = dir.to_path_buf();
            directory(&mut out, dir);
        }
    }
    for database in databases {
        let absolute = if database.is_absolute() {
            database.clone()
        } else {
            workspace.join(database)
        };
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = absolute.clone().into_os_string();
            name.push(suffix);
            out.push(PathBuf::from(name));
        }
        if let Some(dir) = absolute.parent() {
            directory(&mut out, dir);
        }
    }
    directory(&mut out, backup_dir);
    for entry in extra {
        let path = PathBuf::from(entry);
        out.push(if path.is_absolute() {
            path
        } else {
            config_dir.join(path)
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_config_directory_behind_a_symlink_is_protected() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let etc = base.join("etc/agentos");
        let data = base.join("var/lib/agentos");
        std::fs::create_dir_all(&etc).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(etc.join("agentos.jsonc"), "{}").unwrap();
        std::os::unix::fs::symlink(etc.join("agentos.jsonc"), data.join("agentos.jsonc")).unwrap();

        let paths = host_paths(
            &data,
            &[data.join("agentos.jsonc")],
            &[data.join(".agentos/sessions.sqlite3")],
            &base.join("var/backups/agentos"),
            &["notes/private".to_owned(), "/srv/secret".to_owned()],
        );
        assert!(paths.contains(&etc), "config directory: {paths:?}");
        assert!(paths.contains(&base.join("var/backups/agentos")));
        assert!(paths.contains(&etc.join("notes/private")));
        assert!(paths.contains(&PathBuf::from("/srv/secret")));
        assert!(paths.contains(&data.join(".agentos/sessions.sqlite3")));
        assert!(
            !paths.contains(&data),
            "the workspace itself is never protected"
        );
    }

    #[test]
    fn a_config_file_inside_the_workspace_protects_only_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        std::fs::write(base.join("agentos.jsonc"), "{}").unwrap();
        let paths = host_paths(
            &base,
            &[base.join("agentos.jsonc")],
            &[],
            &base.join(".agentos/backups"),
            &[],
        );
        assert!(paths.contains(&base.join("agentos.jsonc")));
        assert!(!paths.contains(&base));
    }
}
