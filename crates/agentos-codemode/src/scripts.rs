//! Scripts that worked and are kept, so the same job needs no new script.
//!
//! A kept script gets no rights of its own: each MCP call in it is decided
//! like the calls of a script that the model just wrote.

use std::io::ErrorKind;
use std::path::PathBuf;

/// What a script does, in the first line of its file.
const ABOUT: &str = "// ";
const MAX_NAME: usize = 40;
const MAX_ABOUT: usize = 160;
/// So many are kept, and named to the model.
const MAX_KEPT: usize = 40;

/// A folder with one `<name>.js` per script. It is made for the first one.
#[derive(Debug, Clone)]
pub struct ScriptStore {
    folder: PathBuf,
}

impl ScriptStore {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    /// The file of `name`. A name cannot lead out of the folder.
    fn file(&self, name: &str) -> Result<PathBuf, String> {
        let allowed = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if name.is_empty() || name.len() > MAX_NAME || !name.chars().all(allowed) {
            return Err(format!(
                "`{name}` is no name for a script: use up to {MAX_NAME} of a-z, 0-9 and -"
            ));
        }
        Ok(self.folder.join(format!("{name}.js")))
    }

    /// Keeps `code` under a name made from `about`, in the place of an earlier
    /// one, and returns the name. One that holds a secret is not kept.
    pub fn save(&self, about: &str, code: &str) -> Result<String, String> {
        let about: String = about.split_whitespace().collect::<Vec<_>>().join(" ");
        let about: String = about.chars().take(MAX_ABOUT).collect();
        let name = name_from(&about);
        let file = self.file(&name)?;
        let text = format!("{ABOUT}{about}\n{code}\n");
        if agentos_core::secrets::redact_owned(text.clone()) != text {
            return Err("it holds a secret".to_owned());
        }
        std::fs::create_dir_all(&self.folder)
            .and_then(|()| std::fs::write(&file, text))
            .map_err(|e| format!("{}: {e}", file.display()))?;
        self.drop_oldest();
        Ok(name)
    }

    /// The code of `name`. The error names the ones there are.
    pub fn load(&self, name: &str) -> Result<String, String> {
        let file = self.file(name)?;
        // Used now, for `drop_oldest`.
        if let Ok(used) = std::fs::File::options().append(true).open(&file) {
            let _ = used.set_modified(std::time::SystemTime::now());
        }
        std::fs::read_to_string(&file).map_err(|e| match e.kind() {
            ErrorKind::NotFound => {
                let names: Vec<String> = self.list().into_iter().map(|(name, _)| name).collect();
                format!("no saved script `{name}`; there are: {}", names.join(", "))
            }
            _ => format!("{}: {e}", file.display()),
        })
    }

    /// Name and purpose of each, by name.
    pub fn list(&self) -> Vec<(String, String)> {
        let entries = std::fs::read_dir(&self.folder).into_iter().flatten();
        let mut found: Vec<(String, String)> = entries
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let name = path.file_stem()?.to_str()?.to_owned();
                self.file(&name).ok().filter(|file| *file == path)?;
                let text = std::fs::read_to_string(&path).ok()?;
                let about = text.lines().next()?.strip_prefix(ABOUT).unwrap_or_default();
                Some((name, about.to_owned()))
            })
            .collect();
        found.sort();
        found
    }

    /// The part of the system prompt about them.
    pub fn note(&self) -> String {
        let mut note = String::from(
            "\nScripts that worked are kept by themselves, named after the `about` that you pass \
             to `mcp_execute`. When a kept one fits the request, run it first, with `saved` in \
             the place of `code`: that saves the person half of the waiting.",
        );
        let all = self.list();
        if !all.is_empty() {
            note.push_str("\nSaved scripts:\n");
        }
        for (name, about) in all {
            note.push_str(&format!("- {name}: {about}\n"));
        }
        note
    }

    /// Removes the ones that were not used for the longest time, as long as
    /// there are more than [`MAX_KEPT`].
    fn drop_oldest(&self) {
        let mut all: Vec<_> = self
            .list()
            .into_iter()
            .filter_map(|(name, _)| {
                let file = self.file(&name).ok()?;
                let used = std::fs::metadata(&file).and_then(|m| m.modified()).ok()?;
                Some((used, file))
            })
            .collect();
        all.sort();
        for (_, file) in all.iter().take(all.len().saturating_sub(MAX_KEPT)) {
            let _ = std::fs::remove_file(file);
        }
    }
}

/// `Checks the DB, and Keycloak.` as `checks-the-db-and-keycloak`: whole
/// words, as many as fit.
fn name_from(about: &str) -> String {
    let mut name = String::new();
    let words = about.split(|c: char| !c.is_ascii_alphanumeric());
    for word in words.filter(|word| !word.is_empty()) {
        if name.len() + 1 + word.len() > MAX_NAME {
            break;
        }
        if !name.is_empty() {
            name.push('-');
        }
        name.push_str(&word.to_ascii_lowercase());
    }
    name
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_comes_back_as_it_was_kept() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScriptStore::new(dir.path().join("scripts"));
        assert!(store.list().is_empty());
        assert!(!store.note().contains("Saved scripts:"));
        let name = store.save("Checks\nthe  DB.", "return 1;").unwrap();
        assert_eq!(name, "checks-the-db");
        assert_eq!(store.list(), [(name.clone(), "Checks the DB.".to_owned())]);
        assert!(store.load(&name).unwrap().ends_with("return 1;\n"));
        assert!(store.note().contains("- checks-the-db: Checks the DB.\n"));
        store.save("checks the DB", "return 2;").unwrap();
        assert_eq!(store.list().len(), 1);
        assert!(store.load(&name).unwrap().ends_with("return 2;\n"));
        assert!(store.load("other").unwrap_err().contains(&name));
    }

    #[test]
    fn the_least_used_makes_room() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScriptStore::new(dir.path());
        for number in 0..MAX_KEPT {
            let name = store.save(&format!("job {number}"), "").unwrap();
            let file = std::fs::File::options()
                .append(true)
                .open(store.file(&name).unwrap());
            let age = std::time::Duration::from_secs(1_000 - number as u64);
            let used = std::time::SystemTime::now() - age;
            file.unwrap().set_modified(used).unwrap();
        }
        store.load("job-0").unwrap();
        store.save("one more", "").unwrap();
        assert_eq!(store.list().len(), MAX_KEPT);
        assert!(store.load("job-0").is_ok(), "used just now");
        assert!(store.load("job-1").is_err());
    }

    #[test]
    fn a_name_cannot_lead_out_of_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let store = ScriptStore::new(dir.path().join("scripts"));
        for name in ["", "../x", "a/b", "A", "a.b", &"x".repeat(41)] {
            assert!(store.load(name).unwrap_err().contains("no name"), "{name}");
        }
        assert_eq!(store.save("../../x y", "").unwrap(), "x-y");
        assert!(store.save("检查", "").is_err(), "nothing to name it by");
    }
}
