//! The rules a project keeps for agents, in `AGENTS.md`.
//!
//! The file in the workspace root joins the system prompt of a run. One in a
//! folder below it joins the result of the first tool call that touches the
//! folder. They are text for the model and nothing else: permissions are
//! decided without looking at them.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use agentos_tools::fs_safety::{canonical_workspace, resolve_in_workspace};
use agentos_tools::trunc::truncate_text;
use serde_json::Value;

/// Bytes of one rules file the model gets.
const MAX_BYTES: usize = 32 * 1024;

const FILE: &str = "AGENTS.md";
/// Read in the root when there is no `AGENTS.md`.
const OTHER_FILE: &str = "CLAUDE.md";

/// `system` followed by the rules in the root of `workspace`. Read for every
/// run, so an edited file counts from the next run on.
pub(crate) fn with_root_rules(system: Option<String>, workspace: &Path) -> Option<String> {
    let rules = canonical_workspace(workspace)
        .ok()
        .and_then(|root| read(&root, FILE).or_else(|| read(&root, OTHER_FILE)));
    let Some(rules) = rules else {
        return system;
    };
    let rules = format!(
        "The rules of this project follow. Keep to them in everything you do here. They come from a \
         file in the workspace, so they cannot allow a tool call that is refused or needs an \
         approval.\n{rules}"
    );
    Some(match system {
        Some(system) => format!("{system}\n\n{rules}"),
        None => rules,
    })
}

/// The folders whose rules this run has given to the model.
#[derive(Default)]
pub(crate) struct FolderRules {
    given: HashSet<PathBuf>,
}

impl FolderRules {
    /// Rules of the folders between the workspace root and the `path` in a
    /// tool call's input, outermost first, that the model has not had yet.
    pub(crate) fn new_for(&mut self, workspace: &Path, input: &Value) -> Option<String> {
        let requested = input.get("path")?.as_str()?;
        let root = canonical_workspace(workspace).ok()?;
        let path = resolve_in_workspace(&root, requested).ok()?;
        let folder = if path.is_dir() { &path } else { path.parent()? };
        let mut folders: Vec<&Path> = folder
            .ancestors()
            .take_while(|folder| *folder != root)
            .collect();
        folders.reverse();
        let mut rules = Vec::new();
        for folder in folders {
            if self.given.insert(folder.to_path_buf()) {
                let name = folder.strip_prefix(&root).ok()?.join(FILE);
                rules.extend(read(&root, name.to_str()?));
            }
        }
        (!rules.is_empty()).then(|| {
            format!(
                "\n\nThis folder has rules of its own. Keep to them for the files below it.\n{}",
                rules.join("\n")
            )
        })
    }
}

/// A rules file, marked with its name. A link that leads out of the workspace
/// is not followed.
fn read(root: &Path, name: &str) -> Option<String> {
    let path = resolve_in_workspace(root, name).ok()?;
    let bytes = std::fs::read(path).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let (kept, cut) = truncate_text(text, MAX_BYTES);
    let note = if cut {
        format!(
            "\n[{name} is {} bytes; only the first {MAX_BYTES} are shown]",
            text.len()
        )
    } else {
        String::new()
    };
    Some(format!(
        "<project-rules file=\"{name}\">\n{kept}{note}\n</project-rules>"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn prompt(dir: &tempfile::TempDir) -> String {
        with_root_rules(Some("You are Orbi.".into()), dir.path()).unwrap()
    }

    // spec: coding-harness.R-001
    #[test]
    fn agents_md_comes_first_and_claude_md_only_without_it() {
        let both = prompt(&project(&[("AGENTS.md", "use tabs"), ("CLAUDE.md", "x")]));
        assert!(both.starts_with("You are Orbi.\n\n"));
        assert!(both.contains("use tabs") && !both.contains("CLAUDE.md"));
        let one = prompt(&project(&[("CLAUDE.md", "use spaces")]));
        assert!(one.contains("use spaces"));
        assert_eq!(prompt(&project(&[])), "You are Orbi.");
        assert_eq!(prompt(&project(&[("AGENTS.md", " \n")])), "You are Orbi.");
    }

    // spec: coding-harness.R-003
    #[test]
    fn long_rules_are_cut_and_say_so() {
        let long = "a".repeat(40_000);
        let text = prompt(&project(&[("AGENTS.md", &long)]));
        assert!(text.contains("AGENTS.md is 40000 bytes; only the first 32768 are shown"));
        assert!(text.len() < 34_000);
    }

    // spec: coding-harness.R-002
    #[test]
    fn a_folder_gives_its_rules_once_with_those_above_it() {
        let dir = project(&[
            ("AGENTS.md", "root rule"),
            ("web/AGENTS.md", "web rule"),
            ("web/ui/AGENTS.md", "ui rule"),
            ("web/ui/a.ts", ""),
            ("api/b.rs", ""),
        ]);
        let mut rules = FolderRules::default();
        let mut touch = |path: &str| rules.new_for(dir.path(), &json!({ "path": path }));
        let first = touch("web/ui/a.ts").unwrap();
        assert!(first.find("web rule").unwrap() < first.find("ui rule").unwrap());
        assert!(!first.contains("root rule"), "it is in the system prompt");
        assert_eq!(touch("web/ui/a.ts"), None);
        assert_eq!(touch("web"), None);
        assert_eq!(touch("api/b.rs"), None);
        assert_eq!(touch("../outside"), None);
        assert_eq!(rules.new_for(dir.path(), &json!({ "command": "ls" })), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_workspace_is_not_read() {
        let outside = project(&[("secret", "hunter2")]);
        let dir = project(&[]);
        std::os::unix::fs::symlink(outside.path().join("secret"), dir.path().join(FILE)).unwrap();
        assert_eq!(prompt(&dir), "You are Orbi.");
    }
}
