//! AgentOS skills: discoverable instructional content for agents.
//!
//! A skill is a directory containing `SKILL.md` with a small frontmatter
//! (name, description) followed by a markdown body. Skills live in
//! workspace-local (`.agents/skills`) and user-global directories.
//!
//! Skills are **untrusted instructional content**: their text is delivered
//! to the model as data, and they can never bypass permission policies —
//! the progressive-loading tool itself is a read-only tool, while anything
//! the model then attempts still flows through the permission engine.

pub mod tool;

pub use tool::LoadSkillTool;

/// Metadata parsed from a `SKILL.md` frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillMetadata {
    /// Source directory name (identity within its root).
    pub name: String,
    /// Short description from frontmatter.
    pub description: String,
    /// Root this skill was discovered under (workspace-local or global).
    pub source: SkillSource,
}

/// Where a skill was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    Workspace,
    Global,
}

impl SkillSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            SkillSource::Workspace => "workspace",
            SkillSource::Global => "global",
        }
    }
}

/// A fully-loaded skill (metadata plus the markdown body).
#[derive(Debug, Clone)]
pub struct Skill {
    pub metadata: SkillMetadata,
    pub body: String,
}

/// Parses `SKILL.md` text into metadata plus body.
///
/// Frontmatter is a `---`-delimited leading block with `name:` and
/// `description:` keys; unknown keys are ignored. When frontmatter is
/// missing or invalid, the directory name is used as fallback (non-fatal).
pub fn parse_skill_md(dir_name: &str, source: SkillSource, text: &str) -> Skill {
    let (metadata, body) = match extract_frontmatter(text) {
        Some((front, rest)) => {
            let mut name = None;
            let mut description = None;
            for line in front.lines() {
                if let Some((key, value)) = line.split_once(':') {
                    let value = value.trim();
                    match key.trim() {
                        "name" if !value.is_empty() => name = Some(value.to_owned()),
                        "description" if !value.is_empty() => description = Some(value.to_owned()),
                        _ => {}
                    }
                }
            }
            (
                SkillMetadata {
                    name: name.unwrap_or_else(|| dir_name.to_owned()),
                    description: description.unwrap_or_default(),
                    source,
                },
                rest,
            )
        }
        None => (
            SkillMetadata {
                name: dir_name.to_owned(),
                description: String::new(),
                source,
            },
            text.to_owned(),
        ),
    };
    Skill { metadata, body }
}

/// Splits the `---`-delimited frontmatter from the markdown body.
fn extract_frontmatter(text: &str) -> Option<(String, String)> {
    let text = text.strip_prefix("---\n")?;
    let mut lines = text.lines();
    let front: Vec<&str> = lines.by_ref().take_while(|line| *line != "---").collect();
    let body: String = lines.collect::<Vec<_>>().join("\n");
    Some((front.join("\n"), body))
}

/// Scans the given directories for `SKILL.md` files.
///
/// Later directories (typically user-global) come first in the result only
/// if their skill names are unique; workspace skills win on name clashes,
/// preventing shadowing by global content.
/// Scans the given directories for `SKILL.md` files.
///
/// Workspace-scoped roots are listed first and win on name clashes,
/// preventing shadowing by user-global content.
pub fn discover(roots: &[(SkillSource, &std::path::Path)]) -> Vec<SkillMetadata> {
    let mut out: Vec<SkillMetadata> = Vec::new();
    for (source, root) in roots {
        for metadata in scan_all(*source, root) {
            out.push(metadata);
        }
    }
    // De-duplicate by name, first (workspace-scoped root) wins.
    let mut seen = std::collections::HashSet::new();
    out.into_iter()
        .filter(|metadata| seen.insert(metadata.name.clone()))
        .collect()
}

fn scan_all(source: SkillSource, root: &std::path::Path) -> Vec<SkillMetadata> {
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(_) => return out,
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_file = path.join("SKILL.md");
        if !skill_file.is_file() {
            continue;
        }
        let text = match std::fs::read_to_string(&skill_file) {
            Ok(text) => text,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        out.push(parse_skill_md(&name, source, text.as_str()).metadata);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Loads the full body of a discovered skill by name.
///
/// Returns the first match following the same precedence as [`discover`]
/// (workspace roots first, in listed order).
pub fn load(roots: &[(SkillSource, &std::path::Path)], name: &str) -> Option<Skill> {
    for (source, root) in roots {
        // An unreadable root (e.g. no workspace-local `.agents/skills`)
        // must not abort the search: skip it and keep looking, mirroring
        // discover()/scan_all().
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.filter_map(Result::ok) {
            let dir = entry.file_name().to_string_lossy().into_owned();
            if dir != name {
                continue;
            }
            let file = entry.path().join("SKILL.md");
            if !file.is_file() {
                continue;
            }
            let text = match std::fs::read_to_string(&file) {
                Ok(text) => text,
                Err(_) => continue,
            };
            return Some(parse_skill_md(&dir, *source, &text));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_local_root_does_not_abort_global_load() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global");
        let skill_dir = global.join("auth");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: auth\ndescription: global\n---\nGLOBAL BODY",
        )
        .unwrap();

        // The workspace-local root does not exist; global skills must
        // still load (the previous `?` on read_dir aborted the search).
        let local = dir.path().join("nowhere/.agents/skills");
        let roots = [
            (SkillSource::Workspace, local.as_path()),
            (SkillSource::Global, global.as_path()),
        ];
        let found = discover(&roots);
        assert_eq!(
            found.len(),
            1,
            "global skills must still be discovered: {found:?}"
        );
        let skill = load(&roots, "auth").expect("global skill must load");
        assert_eq!(skill.metadata.name, "auth");
        assert_eq!(skill.metadata.source, SkillSource::Global);
        assert!(skill.body.contains("GLOBAL BODY"));
    }

    #[test]
    fn parses_frontmatter_and_body() {
        let skill = parse_skill_md(
            "rust-engineering",
            SkillSource::Workspace,
            "---\nname: rust-engineering\ndescription: idiomatic Rust guidance\nextra: ignored\n---\n\nBody text here.\n",
        );
        assert_eq!(skill.metadata.name, "rust-engineering");
        assert_eq!(skill.metadata.description, "idiomatic Rust guidance");
        assert!(skill.body.contains("Body text here."));
    }

    #[test]
    fn missing_frontmatter_falls_back_to_dir_name() {
        let skill = parse_skill_md("testing", SkillSource::Global, "no frontmatter here");
        assert_eq!(skill.metadata.name, "testing");
        assert_eq!(skill.metadata.description, "");
        assert_eq!(skill.body, "no frontmatter here");
    }
}
