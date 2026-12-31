//! What the person always allows, per project. It is kept in their own
//! folder, `~/.config/agentos/always-allowed.json`: a project cannot bring
//! grants of its own along.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use agentos::Config;
use anyhow::{Context as _, Result};

use crate::approval::{EDITS, shown_tool};

/// The keys of the grants of each project, by its folder.
type Kept = BTreeMap<String, BTreeSet<String>>;

/// The grants that count in one chat.
pub struct Allowed {
    /// `None` keeps nothing for later.
    file: Option<PathBuf>,
    /// The folder of the project.
    folder: String,
    /// Those of this chat alone.
    here: Mutex<HashSet<String>>,
}

impl Allowed {
    pub fn of(folder: &Path) -> Self {
        let file = Config::user_folder().map(|user| user.join("always-allowed.json"));
        let folder = folder.canonicalize().unwrap_or_else(|_| folder.to_owned());
        Self::in_file(file, &folder)
    }

    fn in_file(file: Option<PathBuf>, folder: &Path) -> Self {
        Self {
            file,
            folder: folder.display().to_string(),
            here: Mutex::default(),
        }
    }

    /// Whether all of `keys` are allowed. Read each time, so that what
    /// another chat allowed or took back counts at once.
    pub fn covers(&self, keys: &[String]) -> bool {
        let kept = self.keys();
        let here = self.here.lock().expect("grants");
        keys.iter()
            .all(|key| here.contains(key) || kept.contains(key))
    }

    /// Allows `keys` until the chat ends.
    pub fn add_here(&self, keys: impl IntoIterator<Item = String>) {
        self.here.lock().expect("grants").extend(keys);
    }

    /// Allows `keys` in this project from now on. When that cannot be saved
    /// they count until the chat ends.
    pub fn add(&self, keys: &[String]) {
        let saved = self.change(|project| project.extend(keys.iter().cloned()));
        if let Err(error) = saved {
            tracing::warn!("an \"always allow\" was not saved: {error:#}");
            self.add_here(keys.iter().cloned());
        }
    }

    /// Asks again about what `key` covers.
    pub fn forget(&self, key: &str) -> Result<()> {
        self.here.lock().expect("grants").remove(key);
        self.change(|project| {
            project.remove(key);
        })
    }

    /// What is saved for this project.
    pub fn keys(&self) -> BTreeSet<String> {
        let kept = self.read().unwrap_or_else(|error| {
            tracing::warn!("{error:#}");
            Kept::new()
        });
        kept.get(&self.folder).cloned().unwrap_or_default()
    }

    /// The grants of `old`, the same chat before a reload.
    pub fn take_over(&self, old: &Self) {
        self.add_here(std::mem::take(&mut *old.here.lock().expect("grants")));
    }

    fn read(&self) -> Result<Kept> {
        let Some(file) = &self.file else {
            return Ok(Kept::new());
        };
        match std::fs::read_to_string(file) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("{} cannot be read", file.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Kept::new()),
            Err(error) => Err(error).with_context(|| format!("reading {}", file.display())),
        }
    }

    fn change(&self, how: impl FnOnce(&mut BTreeSet<String>)) -> Result<()> {
        let file = self.file.as_ref().context("HOME is not set")?;
        // A file that cannot be read is left as it is.
        let mut kept = self.read()?;
        let project = kept.entry(self.folder.clone()).or_default();
        let before = project.clone();
        how(project);
        if *project == before {
            return Ok(());
        }
        kept.retain(|_, keys| !keys.is_empty());
        let folder = file.parent().context("no folder for it")?;
        std::fs::create_dir_all(folder)?;
        // Written beside it and moved, so that it is never half there.
        let part = folder.join(format!(".always-allowed.{}", std::process::id()));
        let text = serde_json::to_string_pretty(&kept)?;
        crate::settings::write_private(&part, &text)
            .and_then(|()| std::fs::rename(&part, file))
            .with_context(|| format!("writing {}", file.display()))
    }
}

/// What a key covers, for the person.
pub fn words(key: &str) -> String {
    if key == EDITS {
        return "file edits".to_owned();
    }
    match key.split_once(':') {
        Some(("shell", name)) => format!("`{name}`"),
        Some(("exactly", command)) => format!("exactly: {command}"),
        Some(("file", path)) => format!("changes to {path}"),
        Some(("web", site)) => format!("pages of {site}"),
        Some(("tool", tool)) => shown_tool(tool),
        _ => key.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: auto-mode.R-021
    #[test]
    fn a_grant_counts_in_its_project_until_it_is_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("user/always-allowed.json");
        let open = |folder: &str| Allowed::in_file(Some(file.clone()), Path::new(folder));
        let keys = ["shell:cargo test".to_owned(), "shell:tail".to_owned()];

        let first = open("/a");
        assert!(!first.covers(&keys));
        first.add(&keys);
        // The next chat, one that is already open, and another project.
        let next = open("/a");
        assert!(next.covers(&keys) && first.covers(&keys[..1]));
        assert!(!open("/b").covers(&keys[..1]));

        next.forget(&keys[1]).unwrap();
        assert!(!next.covers(&keys) && next.covers(&keys[..1]));
        next.add_here(["tool:x".to_owned()]);
        assert!(next.covers(&["tool:x".to_owned()]));
        assert!(!open("/a").covers(&["tool:x".to_owned()]));

        // A broken file allows nothing and is not written over.
        std::fs::write(&file, "{").unwrap();
        assert!(!open("/a").covers(&keys[..1]));
        next.add(&keys);
        assert!(next.covers(&keys));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{");
    }

    #[test]
    fn a_grant_is_said_in_words() {
        let said = [
            "edits",
            "shell:git commit",
            "file:AGENTS.md",
            "web:docs.rs",
            "tool:gateos.notion__create_page",
        ]
        .map(words);
        assert_eq!(
            said,
            [
                "file edits",
                "`git commit`",
                "changes to AGENTS.md",
                "pages of docs.rs",
                "notion: create_page (gateos)",
            ]
        );
    }
}
