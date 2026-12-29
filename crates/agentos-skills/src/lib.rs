//! AgentOS skills: discoverable instructional content for agents.
//!
//! A skill follows the Agent Skills spec: a directory containing a
//! `SKILL.md` with a small YAML frontmatter (`name`, `description`,
//! optional `license`, optional `allowed-tools`) followed by a markdown
//! body. Bundled directories (`scripts/`, `references/`, `assets/`)
//! travel with the package; the package directory is exposed both on
//! [`Skill::root`] and via [`SkillMetadata::root`] so callers can read
//! bundled content through existing read-only tools.
//!
//! Discovery stays progressive: [`discover`] reads frontmatter only and
//! the body loads on demand through [`load`] or the `load_skill` tool.
//!
//! Skills are **untrusted instructional content**: their text is delivered
//! to the model as data, and they can never bypass permission policies —
//! the progressive-loading tool itself is a read-only tool, while anything
//! the model then attempts still flows through the permission engine.

pub mod tool;

pub use tool::LoadSkillTool;

use std::path::{Path, PathBuf};

use regex::Regex;

/// File name that marks a skill package directory.
pub const SKILL_FILE: &str = "SKILL.md";

/// Maximum characters allowed in `description` (Agent Skills spec).
pub const MAX_DESCRIPTION_CHARS: usize = 1024;

/// Non-fatal complaints collected while parsing a skill. Attached to the
/// metadata rather than blocking the skill.
pub type SkillWarnings = Vec<String>;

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

/// Metadata parsed from a `SKILL.md` frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillMetadata {
    /// Skill name from frontmatter (required, spec-normative pattern).
    pub name: String,
    /// Short description from frontmatter (required, non-empty).
    pub description: String,
    /// Optional `license` frontmatter value.
    pub license: Option<String>,
    /// Optional `allowed-tools` frontmatter value split on commas or
    /// whitespace. Advisory only: it never grants permissions.
    pub allowed_tools: Vec<String>,
    /// Root this skill was discovered under (workspace-local or global).
    /// [`validate_skill`] reports `SkillSource::Workspace` as a neutral
    /// placeholder since it sees raw text with no root in play.
    pub source: SkillSource,
    /// Path of the `SKILL.md` backing this metadata; empty when set by
    /// [`validate_skill`] (no file in play).
    pub skill_md: PathBuf,
    /// Non-fatal parse notes (unknown frontmatter keys, name/directory
    /// mismatch, and the like).
    pub warnings: SkillWarnings,
    /// When this skill lost a name conflict, the `SKILL.md` path of the
    /// winning copy (earlier roots win).
    pub shadowed_by: Option<PathBuf>,
    /// `SKILL.md` paths this skill shadowed (same name found in later
    /// roots or later within the same root).
    pub shadows: Vec<PathBuf>,
}

impl SkillMetadata {
    /// The skill package directory (parent of `SKILL.md`): where bundled
    /// `scripts/`, `references/` and `assets/` live.
    pub fn root(&self) -> &Path {
        self.skill_md.parent().unwrap_or(Path::new("."))
    }
}

/// A fully-loaded skill (metadata plus the markdown body).
#[derive(Debug, Clone)]
pub struct Skill {
    pub metadata: SkillMetadata,
    pub body: String,
    /// The skill's package directory, so bundled `scripts/`,
    /// `references/`, `assets/` can be referenced by callers.
    pub root: PathBuf,
}

/// Errors for skill parsing, validation and loading, with clear Display
/// messages for diagnostics (`agentos skill validate` and friends).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SkillError {
    /// The file does not start with a `---` frontmatter block.
    #[error("missing frontmatter: the file must start with a `---`-delimited block")]
    MissingFrontmatter,
    /// The opening `---` has no closing `---`.
    #[error("malformed frontmatter: the opening `---` has no closing `---`")]
    UnterminatedFrontmatter,
    /// A frontmatter line could not be read as `key: value`.
    #[error("malformed frontmatter line: {0}")]
    MalformedFrontmatter(String),
    /// The required `name` field is absent.
    #[error("missing required frontmatter field `name`")]
    MissingName,
    /// The required `description` field is absent.
    #[error("missing required frontmatter field `description`")]
    MissingDescription,
    /// `name` is present but violates the spec pattern
    /// `[a-z0-9][a-z0-9-]{0,63}`.
    #[error(
        "invalid skill name {0:?}: must match [a-z0-9][a-z0-9-]{{0,63}} \
         (lowercase letters, digits and hyphens only, at most 64 characters)"
    )]
    InvalidName(String),
    /// `description` is present but empty or whitespace-only.
    #[error("invalid `description`: must be a non-empty string")]
    EmptyDescription,
    /// `description` exceeds the 1024-character spec limit.
    #[error("invalid `description`: {actual} characters exceeds the {limit}-character maximum")]
    DescriptionTooLong { actual: usize, limit: usize },
    /// The `SKILL.md` file could not be read.
    #[error("reading {0}: {1}")]
    Io(PathBuf, String),
}

/// Splits and validates the `---` frontmatter block from the body:
/// logical `key: value` entries plus the markdown body.
fn parse_frontmatter(text: &str) -> Result<(Vec<(String, String)>, String), SkillError> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(first) = lines.first() else {
        return Err(SkillError::MissingFrontmatter);
    };
    if first.trim_end() != "---" {
        return Err(SkillError::MissingFrontmatter);
    }
    let close = lines
        .iter()
        .skip(1)
        .position(|line| line.trim_end() == "---")
        .ok_or(SkillError::UnterminatedFrontmatter)?;
    let front = &lines[1..1 + close];
    let body = lines[1 + close + 1..].join("\n");
    Ok((logical_entries(front)?, body))
}

/// Spec-normative keys; anything else becomes a warning, not an error.
fn recognized_key(key: &str) -> bool {
    matches!(
        key,
        "name" | "description" | "license" | "allowed-tools" | "compatibility" | "metadata"
    )
}

/// Frontmatter keys that legitimately open an indented block: the spec's
/// free-form `metadata` map (ignored here), the common YAML list form of
/// `allowed-tools`, and a `description` scalar starting on the next line.
/// Any other nested key stays a hard error.
fn nested_block_value(key: &str, block: &[&str]) -> Option<String> {
    match key {
        "metadata" => Some(String::new()),
        "description" => Some(unquote(
            &block
                .iter()
                .map(|line| line.trim())
                .filter(|line| !line.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
        )),
        "allowed-tools" => Some(
            block
                .iter()
                .map(|line| line.trim().trim_start_matches('-').trim())
                .collect::<Vec<_>>()
                .join(","),
        ),
        _ => None,
    }
}

/// Reads the frontmatter block as flat logical entries, folding supported
/// multi-line blocks.
fn logical_entries(front: &[&str]) -> Result<Vec<(String, String)>, SkillError> {
    let mut out = Vec::new();
    let mut idx = 0;
    while idx < front.len() {
        let line = front[idx];
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            idx += 1;
            continue;
        }
        let indent = indent_of(line);
        let (key, value) = split_kv(line)?;
        if is_block_indicator(&value) {
            // Multi-line block: every following line indented deeper than
            // the key belongs to the block; blank lines inside are
            // structural padding and carried as empty segments.
            let mut collected = Vec::new();
            let mut next = idx + 1;
            while next < front.len()
                && (front[next].trim().is_empty() || indent_of(front[next]) > indent)
            {
                if !front[next].trim().is_empty() {
                    collected.push(strip_block_indent(front[next]));
                }
                next += 1;
            }
            out.push((key.clone(), fold_block(&value, &collected)));
            idx = next;
        } else {
            // A next line indented deeper than the key means a nested
            // structure this parser does not support: reject with a
            // pointed message instead of mis-reading it.
            let nested = front
                .get(idx + 1)
                .is_some_and(|deeper| !deeper.trim().is_empty() && indent_of(deeper) > indent);
            if nested {
                let mut next = idx + 1;
                while next < front.len()
                    && (front[next].trim().is_empty() || indent_of(front[next]) > indent)
                {
                    next += 1;
                }
                // A key that already has a value continues as a YAML plain
                // multi-line scalar, folded with spaces.
                let block_value = if value.is_empty() {
                    nested_block_value(&key, &front[idx + 1..next])
                } else {
                    let mut folded = vec![value.as_str()];
                    folded.extend(front[idx + 1..next].iter().map(|line| line.trim()));
                    folded.retain(|line| !line.is_empty());
                    Some(unquote(&folded.join(" ")))
                };
                if let Some(value) = block_value {
                    out.push((key, value));
                    idx = next;
                    continue;
                }
                return Err(SkillError::MalformedFrontmatter(format!(
                    "key `{key}` opens a nested mapping; only flat `key: value` frontmatter is supported"
                )));
            }
            out.push((key, value));
            idx += 1;
        }
    }
    Ok(out)
}

/// Splits one frontmatter line into key and value, rejecting anything
/// that is not a flat `key: value` pair (this is the "bad YAML key
/// syntax" case: a hard error). Values may carry one simple pair of
/// surrounding quotes, which is stripped.
fn split_kv(line: &str) -> Result<(String, String), SkillError> {
    let bad = || SkillError::MalformedFrontmatter(line.to_owned());
    let Some((key, value)) = line.split_once(':') else {
        return Err(bad());
    };
    let key = key.trim();
    if key.is_empty()
        || !key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(bad());
    }
    let value = unquote(value.trim());
    Ok((key.to_owned(), value))
}

/// Strips one pair of surrounding single or double quotes.
fn unquote(value: &str) -> String {
    for quote in ['"', '\''] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return value[1..value.len() - 1].to_owned();
        }
    }
    value.to_owned()
}

/// Strips whitespace padding from a collected block line. This is the
/// documented simple handling: relative indentation inside blocks is not
/// preserved, only the logical line content.
fn strip_block_indent(line: &str) -> String {
    line.trim_start().to_owned()
}

/// Leading whitespace count of a line.
fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

/// True for the multi-line block indicators this parser understands: `|`,
/// `>` and their `-` chomping variants.
fn is_block_indicator(value: &str) -> bool {
    matches!(value, "|" | "|-" | ">" | ">-")
}

/// Joins block lines: `>` folds line breaks into single spaces and `|`
/// keeps them as newlines. `-` chomping variants are accepted and trailing
/// whitespace is uniformly trimmed; this simple handling is documented on
/// [`SkillError`].
fn fold_block(indicator: &str, lines: &[String]) -> String {
    let folded = indicator.starts_with('>');
    if folded {
        lines.join(" ")
    } else {
        lines.join("\n")
    }
}

/// Splits an `allowed-tools` value on commas and whitespace, preserving
/// first-seen order; empty entries are dropped.
fn parse_allowed_tools(value: &str) -> Vec<String> {
    let mut tools = Vec::new();
    for tool in value.split(|c: char| c == ',' || c.is_whitespace()) {
        match tool.trim() {
            "" => {}
            tool => {
                if !tools.iter().any(|seen: &String| seen == tool) {
                    tools.push(tool.to_owned());
                }
            }
        }
    }
    tools
}

/// True when `name` matches the spec pattern `[a-z0-9][a-z0-9-]{0,63}`.
fn name_is_valid(name: &str) -> bool {
    static NAME: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    NAME.get_or_init(|| Regex::new(r"^[a-z0-9][a-z0-9-]{0,63}$").expect("static regex"))
        .is_match(name)
}

/// The plugin a skill belongs to. A plugin keeps its skills in
/// `<plugin>/skills/<skill>/SKILL.md` and names itself in
/// `<plugin>/.claude-plugin/plugin.json`; its skills are then called
/// `plugin:skill`, so that two plugins can both have a skill `code`.
fn plugin_of(skill_md: &Path) -> Option<String> {
    let skills = skill_md.parent()?.parent()?;
    if skills.file_name()? != "skills" {
        return None;
    }
    let about = skills.parent()?.join(".claude-plugin").join("plugin.json");
    let about: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(about).ok()?).ok()?;
    let name = about["name"].as_str()?;
    name_is_valid(name).then(|| name.to_owned())
}

/// Validates `SKILL.md` text: frontmatter only, no file or root in play.
///
/// Required fields are enforced (`name` with the spec pattern,
/// non-empty `description` of at most [`MAX_DESCRIPTION_CHARS`]
/// characters). `license` and `allowed-tools` are recorded when present;
/// unknown frontmatter keys are collected as warnings without rejecting
/// the skill (forward compatibility with the official spec). Structural
/// frontmatter damage (missing `---` markers, malformed keys, nested
/// mappings) is a [`SkillError`]; multi-line `|`/`>` blocks are supported
/// simplistically (see [`SkillError`] and [`fold_block`]).
pub fn validate_skill(text: &str) -> Result<SkillMetadata, SkillError> {
    let (entries, _body) = parse_frontmatter(text)?;
    let name = known_value(&entries, "name").ok_or(SkillError::MissingName)?;
    if !name_is_valid(&name) {
        return Err(SkillError::InvalidName(name));
    }
    let description = known_value(&entries, "description").ok_or(SkillError::MissingDescription)?;
    if description.is_empty() {
        return Err(SkillError::EmptyDescription);
    }
    let len = description.chars().count();
    if len > MAX_DESCRIPTION_CHARS {
        return Err(SkillError::DescriptionTooLong {
            actual: len,
            limit: MAX_DESCRIPTION_CHARS,
        });
    }

    let warnings: SkillWarnings = entries
        .iter()
        .filter(|(key, _)| !recognized_key(key))
        .map(|(key, _)| format!("unknown frontmatter key `{key}` ignored"))
        .collect();
    let license = known_value(&entries, "license").filter(|value| !value.is_empty());
    let allowed_tools = known_value(&entries, "allowed-tools")
        .map(|value| parse_allowed_tools(&value))
        .unwrap_or_default();

    Ok(SkillMetadata {
        name,
        description,
        license,
        allowed_tools,
        source: SkillSource::Workspace,
        skill_md: PathBuf::new(),
        warnings,
        shadowed_by: None,
        shadows: Vec::new(),
    })
}

/// Value of a recognized key, preferring the last occurrence (duplicates
/// are odd but not fatal).
fn known_value(entries: &[(String, String)], key: &str) -> Option<String> {
    entries
        .iter()
        .rev()
        .find(|(entry_key, _)| entry_key == key)
        .map(|(_, value)| value.clone())
}

/// Extracts the body from frontmatter text that already validated.
fn split_body(text: &str) -> String {
    match parse_frontmatter(text) {
        Ok((_entries, body)) => body,
        Err(_) => String::new(),
    }
}

/// Parses `SKILL.md` text from a known `SKILL.md` path into a validated
/// [`Skill`]; the package directory (`root`) is the file's parent. This
/// entry point can attach the per-package warning when the frontmatter
/// name disagrees with the containing directory name.
pub fn parse_skill_md(
    skill_md: &Path,
    source: SkillSource,
    text: &str,
) -> Result<Skill, SkillError> {
    let mut metadata = validate_skill(text)?;
    let dir = skill_md
        .parent()
        .and_then(|p| p.file_name())
        .map(|n| n.to_string_lossy().into_owned());
    if let Some(dir) = dir {
        if dir != metadata.name {
            metadata.warnings.push(format!(
                "frontmatter name `{}` does not match directory name `{dir}`",
                metadata.name
            ));
        }
    }
    if let Some(plugin) = plugin_of(skill_md) {
        metadata.name = format!("{plugin}:{}", metadata.name);
    }
    let root = skill_md.parent().unwrap_or(Path::new(".")).to_path_buf();
    metadata.skill_md = skill_md.to_path_buf();
    metadata.source = source;
    Ok(Skill {
        metadata,
        body: split_body(text),
        root,
    })
}

/// One scan candidate: either a validated skill or the reason it is
/// unusable. Surfacing invalid skills — instead of silently skipping
/// them — is a spec-compatibility requirement.
#[derive(Debug, Clone)]
pub enum SkillScan {
    Valid(SkillMetadata),
    Invalid {
        /// Path of the offending `SKILL.md`.
        skill_md: PathBuf,
        source: SkillSource,
        error: SkillError,
    },
}

impl SkillScan {
    /// Identity for name-conflict resolution: the frontmatter name when
    /// the skill validates, otherwise the containing directory name.
    pub fn identity(&self) -> String {
        match self {
            SkillScan::Valid(metadata) => metadata.name.clone(),
            SkillScan::Invalid { skill_md, .. } => skill_dir_name(skill_md),
        }
    }

    /// `SKILL.md` path of the candidate.
    pub fn path(&self) -> &Path {
        match self {
            SkillScan::Valid(metadata) => &metadata.skill_md,
            SkillScan::Invalid { skill_md, .. } => skill_md,
        }
    }

    /// Winner-side note: records the `SKILL.md` path this copy displaced.
    fn note_shadowing(&mut self, loser: PathBuf) {
        if let SkillScan::Valid(metadata) = self {
            metadata.shadows.push(loser);
        }
    }

    /// Loser-side note: records the winning `SKILL.md` path.
    fn note_shadowed(&mut self, winner: PathBuf) {
        if let SkillScan::Valid(metadata) = self {
            metadata.shadowed_by = Some(winner);
        }
    }
}

/// The name a skill has by its folder, for one whose file cannot be read.
fn skill_dir_name(skill_md: &Path) -> String {
    let dir = skill_md.parent().and_then(|p| p.file_name());
    let dir = dir.map(|n| n.to_string_lossy().into_owned());
    let dir = dir.unwrap_or_default();
    match plugin_of(skill_md) {
        Some(plugin) => format!("{plugin}:{dir}"),
        None => dir,
    }
}

/// Deepest directory level searched below a root. The real layouts are
/// `<root>/<name>`, `<root>/<plugin>/<name>` and
/// `<root>/<plugin>/skills/<name>`; the margin covers deeper catalogs.
const MAX_WALK_DEPTH: usize = 8;
/// Entries visited per root before the walk stops with a warning, because
/// following symlinks means a root can point at a very large tree.
const MAX_WALK_ENTRIES: usize = 50_000;

/// `SKILL.md` files under one root, sorted by path.
///
/// Symlinks are followed since plugin installs commonly link a whole plugin
/// directory into the root. walkdir detects link cycles; those, dangling
/// links and unreadable entries are logged and skipped so one bad entry
/// never hides the remaining skills. An absent root is normal and silent.
fn skill_files(root: &Path) -> Vec<PathBuf> {
    let walk = walkdir::WalkDir::new(root)
        .follow_links(true)
        .max_depth(MAX_WALK_DEPTH)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| {
            entry.depth() == 0
                || !matches!(
                    entry.file_name().to_str(),
                    Some(".git" | "node_modules" | "target")
                )
        });
    let mut files = Vec::new();
    for (visited, entry) in walk.enumerate() {
        if visited >= MAX_WALK_ENTRIES {
            tracing::warn!(
                root = %root.display(),
                limit = MAX_WALK_ENTRIES,
                "skill scan stopped at the entry limit; later skills under this root are not discovered"
            );
            break;
        }
        match entry {
            Ok(entry) => {
                if entry.file_type().is_file() && entry.file_name() == SKILL_FILE {
                    files.push(entry.into_path());
                }
            }
            Err(error) if error.depth() > 0 => {
                tracing::warn!(root = %root.display(), %error, "skipping unreadable skill path");
            }
            Err(_) => {}
        }
    }
    files.sort();
    files
}

/// Scans every root for `SKILL.md` packages, nested directories included.
/// Deterministic: within a root sorted by `SKILL.md` path; roots are read
/// in the list order given by the caller. A package reached twice through
/// symlinks counts once.
fn scan_all(roots: &[(SkillSource, &Path)]) -> Vec<SkillScan> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (source, root) in roots {
        for skill_md in skill_files(root) {
            let identity = std::fs::canonicalize(&skill_md).unwrap_or_else(|_| skill_md.clone());
            if !seen.insert(identity) {
                continue;
            }
            let scan = match std::fs::read_to_string(&skill_md) {
                Ok(text) => match parse_skill_md(&skill_md, *source, &text) {
                    Ok(skill) => SkillScan::Valid(skill.metadata),
                    Err(e) => Failure {
                        skill_md: skill_md.clone(),
                        error: e,
                    }
                    .entry(*source),
                },
                Err(e) => Failure {
                    skill_md: skill_md.clone(),
                    error: SkillError::Io(skill_md, e.to_string()),
                }
                .entry(*source),
            };
            out.push(scan);
        }
    }
    resolve_shadows(out)
}

/// Local shorthand for recording a failing file read or parse.
struct Failure {
    skill_md: PathBuf,
    error: SkillError,
}

impl Failure {
    fn entry(self, source: SkillSource) -> SkillScan {
        SkillScan::Invalid {
            skill_md: self.skill_md,
            source,
            error: self.error,
        }
    }
}

/// Applies first-root-wins name conflict handling: nothing is dropped.
/// The winner accumulates a `shadows` list of the copies it displaced;
/// each loser notes the winner through `shadowed_by`. An invalid candidate
/// never wins, so a broken copy cannot hide a valid skill of the same name.
fn resolve_shadows(candidates: Vec<SkillScan>) -> Vec<SkillScan> {
    let mut resolved: Vec<SkillScan> = Vec::new();
    let mut first_seen: Vec<(String, usize)> = Vec::new();
    for candidate in candidates {
        if matches!(candidate, SkillScan::Invalid { .. }) {
            resolved.push(candidate);
            continue;
        }
        let identity = candidate.identity();
        match first_seen.iter().find(|(name, _)| *name == identity) {
            Some((_, winner)) => {
                let winner_path = resolved[*winner].path().to_path_buf();
                let loser_path = candidate.path().to_path_buf();
                resolved[*winner].note_shadowing(loser_path);
                let mut loser = candidate;
                loser.note_shadowed(winner_path);
                resolved.push(loser);
            }
            None => {
                first_seen.push((identity, resolved.len()));
                resolved.push(candidate);
            }
        }
    }
    resolved
}

/// Scans the given roots for `SKILL.md` packages, nested ones included.
///
/// Workspace-scoped roots are listed first and win on name clashes.
/// Conflicting copies stay in the result with cross notes
/// (`shadowed_by`/`shadows`) instead of being silently dropped. Only
/// valid skills are returned; diagnostics use [`discover_with_errors`].
pub fn discover(roots: &[(SkillSource, &std::path::Path)]) -> Vec<SkillMetadata> {
    scan_all(roots)
        .into_iter()
        .filter_map(|candidate| match candidate {
            SkillScan::Valid(metadata) => Some(metadata),
            SkillScan::Invalid { .. } => None,
        })
        .collect()
}

/// Like [`discover`], but also surfaces invalid skills together with the
/// reason they were rejected (used by diagnostics such as the CLI), while
/// the agent-facing path stays validated-first.
pub fn discover_with_errors(roots: &[(SkillSource, &std::path::Path)]) -> Vec<SkillScan> {
    scan_all(roots)
}

/// Loads the full body of a discovered skill by name.
///
/// Returns the first match following the same precedence as [`discover`]
/// (earlier roots win). A skill that exists only in invalid form returns
/// the validation error so callers surface a real message instead of a
/// silent fallback; a valid copy elsewhere still loads, matching
/// [`discover`]. A missing skill is `Ok(None)`.
pub fn load(
    roots: &[(SkillSource, &std::path::Path)],
    name: &str,
) -> Result<Option<Skill>, SkillError> {
    if !name.splitn(2, ':').all(name_is_valid) {
        return Ok(None);
    }
    let mut invalid = None;
    for (source, root) in roots {
        for skill_md in skill_files(root) {
            let text = match std::fs::read_to_string(&skill_md) {
                Ok(text) => text,
                Err(e) => {
                    // An unreadable `SKILL.md` is only meaningful to this
                    // lookup when the directory name matches the request;
                    // otherwise skip it and keep scanning.
                    if skill_dir_name(&skill_md) == name {
                        invalid.get_or_insert(SkillError::Io(skill_md, e.to_string()));
                    }
                    continue;
                }
            };
            match parse_skill_md(&skill_md, *source, &text) {
                Ok(skill) if skill.metadata.name == name => return Ok(Some(skill)),
                Ok(_) => continue,
                Err(e) => {
                    // A package's own frontmatter name is unknown when it
                    // cannot parse; if its directory name matches the
                    // request, that package may be the requested skill and
                    // the reason is worth surfacing verbatim.
                    if skill_dir_name(&skill_md) == name {
                        invalid.get_or_insert(e);
                    }
                }
            }
        }
    }
    invalid.map_or(Ok(None), Err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill_text(name: &str, description: &str) -> String {
        format!("---\nname: {name}\ndescription: {description}\n---\nBODY TEXT")
    }

    #[test]
    fn valid_skill_parses_with_defaults() {
        let metadata = validate_skill(
            "---\nname: rust-engineering\ndescription: idiomatic Rust guidance\n---\n\nBody.\n",
        )
        .expect("valid skill");
        assert_eq!(metadata.name, "rust-engineering");
        assert_eq!(metadata.description, "idiomatic Rust guidance");
        assert_eq!(metadata.license, None);
        assert_eq!(metadata.allowed_tools, Vec::<String>::new());
        assert!(metadata.warnings.is_empty());
    }

    #[test]
    fn missing_name_is_rejected() {
        let e = validate_skill("---\ndescription: x\n---\nbody").unwrap_err();
        assert_eq!(e, SkillError::MissingName);
    }

    #[test]
    fn invalid_name_chars_are_rejected() {
        let e =
            validate_skill("---\nname: Rust_Engineering!\ndescription: x\n---\nbody").unwrap_err();
        assert!(matches!(e, SkillError::InvalidName(ref bad) if bad == "Rust_Engineering!"));
        // Over-length names too.
        let long = "a".repeat(65);
        let e =
            validate_skill(&format!("---\nname: {long}\ndescription: x\n---\nbody")).unwrap_err();
        assert!(matches!(e, SkillError::InvalidName(_)));
    }

    #[test]
    fn name_pattern_boundaries() {
        for good in ["a", "rust-engineering", "v1-2"] {
            assert!(name_is_valid(good), "{good}");
        }
        for bad in ["", "-x", "A", "a_b", "a b", "a/"] {
            assert!(!name_is_valid(bad), "{bad}");
        }
        assert!(name_is_valid(&"x".repeat(64)));
        assert!(!name_is_valid(&"x".repeat(65)));
    }

    #[test]
    fn missing_description_is_rejected() {
        let e = validate_skill("---\nname: ok-name\n---\nbody").unwrap_err();
        assert_eq!(e, SkillError::MissingDescription);
    }

    #[test]
    fn empty_description_is_rejected() {
        let e = validate_skill("---\nname: ok-name\ndescription:\n---\nbody").unwrap_err();
        assert_eq!(e, SkillError::EmptyDescription);
        let e = validate_skill("---\nname: ok-name\ndescription:   \n---\nbody").unwrap_err();
        assert_eq!(e, SkillError::EmptyDescription);
    }

    #[test]
    fn oversized_description_is_rejected() {
        let description = "z".repeat(1025);
        let e = validate_skill(&format!(
            "---\nname: ok-name\ndescription: {description}\n---\n"
        ))
        .unwrap_err();
        assert!(matches!(
            e,
            SkillError::DescriptionTooLong { actual, limit } if actual == 1025 && limit == 1024
        ));
        // Exactly at the limit passes.
        let description = "z".repeat(1024);
        let metadata = validate_skill(&format!(
            "---\nname: ok-name\ndescription: {description}\n---\n"
        ))
        .expect("1024 chars fit");
        assert_eq!(metadata.description.chars().count(), 1024);
    }

    #[test]
    fn unknown_keys_warn_not_reject() {
        let metadata = validate_skill(
            "---\nname: ok-name\ndescription: x\nextra: ignored\nversion: 2\n---\nbody",
        )
        .expect("unknown keys only warn");
        assert_eq!(metadata.warnings.len(), 2);
        assert!(metadata.warnings.iter().any(|w| w.contains("`extra`")));
        assert!(metadata.warnings.iter().any(|w| w.contains("`version`")));
    }

    #[test]
    fn quoted_values_parse() {
        let metadata = validate_skill(
            "---\nname: \"quoted-name\"\ndescription: 'single quoted'\nlicense: MIT\n---\nbody",
        )
        .expect("quoted");
        assert_eq!(metadata.name, "quoted-name");
        assert_eq!(metadata.description, "single quoted");
        assert_eq!(metadata.license, Some("MIT".to_owned()));
    }

    #[test]
    fn multiline_description_folded_and_literal() {
        let metadata = validate_skill(
            "---\nname: fold-name\ndescription: >\n  folded first\n  folded second\n---\nbody",
        )
        .expect("folded");
        assert_eq!(
            metadata.description, "folded first folded second",
            "folding mode (`>`) turns line breaks into spaces"
        );

        let metadata = validate_skill(
            "---\nname: lit-name\ndescription: |\n  literal line one\n  literal line two\n---\nbody",
        )
        .expect("literal");
        assert_eq!(metadata.description, "literal line one\nliteral line two");

        // Chomping variants remain block indicators.
        assert!(is_block_indicator("|-") && is_block_indicator(">-"));
        let metadata = validate_skill(
            "---\nname: lit-name\ndescription: |-\n  chomped line one\n  chomped line two\n---\n",
        )
        .expect("chomped");
        assert!(metadata.description.starts_with("chomped"));
    }

    #[test]
    fn allowed_tools_split_on_commas_and_spaces() {
        assert_eq!(
            parse_allowed_tools("read_file, shell  grep"),
            vec![
                "read_file".to_owned(),
                "shell".to_owned(),
                "grep".to_owned()
            ]
        );
        assert_eq!(parse_allowed_tools(""), Vec::<String>::new());
        assert_eq!(
            parse_allowed_tools("read_file,read_file"),
            vec!["read_file".to_owned()],
            "duplicates collapse"
        );
        let metadata = validate_skill(
            "---\nname: tools-name\ndescription: x\nallowed-tools: read_file, shell\n---\nbody",
        )
        .expect("allowed-tools parse");
        assert_eq!(
            metadata.allowed_tools,
            vec!["read_file".to_owned(), "shell".to_owned()]
        );
    }

    #[test]
    fn malformed_frontmatter_is_rejected() {
        let e = validate_skill("no frontmatter here").unwrap_err();
        assert_eq!(e, SkillError::MissingFrontmatter);
        let e = validate_skill("---\nname: ok-name\ndescription: x\nbody\n").unwrap_err();
        assert_eq!(e, SkillError::UnterminatedFrontmatter);
        let e = validate_skill("---\nnested:\n key: value\n---\n").unwrap_err();
        assert!(matches!(e, SkillError::MalformedFrontmatter(_)));
        let e = validate_skill("---\njust-a-word\n---\n").unwrap_err();
        assert!(matches!(e, SkillError::MalformedFrontmatter(_)));
    }

    #[test]
    fn skills_of_a_plugin_carry_its_name() {
        let dir = tempfile::tempdir().unwrap();
        for plugin in ["backend", "frontend"] {
            let skill = dir.path().join(plugin).join("skills/code");
            let about = dir.path().join(plugin).join(".claude-plugin");
            std::fs::create_dir_all(&skill).unwrap();
            std::fs::create_dir_all(&about).unwrap();
            std::fs::write(skill.join("SKILL.md"), skill_text("code", plugin)).unwrap();
            let about_text = format!("{{ \"name\": \"{plugin}\" }}");
            std::fs::write(about.join("plugin.json"), about_text).unwrap();
        }
        let roots = [(SkillSource::Workspace, dir.path())];
        let found = discover(&roots);
        let names: Vec<&str> = found.iter().map(|skill| skill.name.as_str()).collect();
        assert_eq!(names, ["backend:code", "frontend:code"]);
        assert!(
            found
                .iter()
                .all(|s| s.shadowed_by.is_none() && s.warnings.is_empty())
        );
        let loaded = load(&roots, "frontend:code").unwrap().unwrap();
        assert_eq!(loaded.metadata.description, "frontend");
        assert!(load(&roots, "code").unwrap().is_none());
    }

    #[test]
    fn discovery_finds_nested_skills_sorted_by_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        for (name, nested) in [("b-skill", false), ("a-nested", true)] {
            let base = if nested {
                root.join("catalog").join(name)
            } else {
                root.join(name)
            };
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(base.join(SKILL_FILE), skill_text(name, name)).unwrap();
        }
        let roots = [(SkillSource::Workspace, root.as_path())];
        let found = discover(&roots);
        assert_eq!(
            found.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            vec!["b-skill", "a-nested"],
            "nested dirs found, sorted by path"
        );
        assert!(
            found[1].skill_md.ends_with("catalog/a-nested/SKILL.md"),
            "metadata carries the SKILL.md path"
        );
        assert_eq!(
            found[0].root(),
            root.join("b-skill"),
            "package root derives from the SKILL.md path"
        );
    }

    #[test]
    fn precedence_first_root_wins_with_shadow_notes() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local");
        let global = dir.path().join("global");
        for (dir_name, description) in [("local", "wins"), ("global", "loses")] {
            let base = dir.path().join(dir_name).join("shared");
            std::fs::create_dir_all(&base).unwrap();
            std::fs::write(base.join(SKILL_FILE), skill_text("shared", description)).unwrap();
        }
        let roots = [
            (SkillSource::Workspace, local.as_path()),
            (SkillSource::Global, global.as_path()),
        ];
        let found = discover(&roots);
        assert_eq!(found.len(), 2, "conflict keeps both copies with notes");
        let winner = &found[0];
        let loser = &found[1];
        assert_eq!(winner.source, SkillSource::Workspace);
        assert_eq!(winner.shadows.len(), 1, "winner notes what it displaced");
        assert_eq!(
            &winner.shadows[0], &loser.skill_md,
            "note carries the loser file"
        );
        assert_eq!(loser.source, SkillSource::Global);
        assert_eq!(
            loser.shadowed_by.as_deref(),
            Some(winner.skill_md.as_path()),
            "loser notes its replacement"
        );
    }

    #[test]
    fn scan_skips_unreadable_packages_with_reason() {
        // A directory entry replaced by a file path read failure is hard
        // to force portably; instead cover unreadable *directory* trees:
        // walkdir tolerates them (missing root yields nothing).
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("absent");
        let roots: &[(SkillSource, &Path)] = &[(SkillSource::Workspace, absent.as_path())];
        assert!(discover(roots).is_empty());
        assert!(discover_with_errors(roots).is_empty());
        assert!(
            load(roots, "anything")
                .expect("absent root is skipped")
                .is_none()
        );
    }

    #[test]
    fn invalid_skills_surface_through_discover_with_errors() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("skills");
        let bad = root.join("broken");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join(SKILL_FILE), "no frontmatter").unwrap();
        std::fs::create_dir_all(root.join("good")).unwrap();
        std::fs::write(
            root.join("good").join(SKILL_FILE),
            skill_text("good", "fine"),
        )
        .unwrap();

        let scans = discover_with_errors(&[(SkillSource::Workspace, root.as_path())]);
        let errors: Vec<&SkillError> = scans
            .iter()
            .filter_map(|scan| match scan {
                SkillScan::Invalid { error, .. } => Some(error),
                SkillScan::Valid(_) => None,
            })
            .collect();
        assert_eq!(errors.len(), 1, "invalid skill surfaced, not dropped");
        assert!(errors[0].to_string().contains("missing frontmatter"));
        assert!(
            scans
                .iter()
                .any(|scan| matches!(scan, SkillScan::Valid(m) if m.name == "good")),
            "valid skills still discovered"
        );
    }

    #[test]
    fn load_validates_and_errors_instead_of_silent_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("skills");
        let bad = root.join("broken");
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join(SKILL_FILE), "no frontmatter").unwrap();
        std::fs::create_dir_all(root.join("good")).unwrap();
        std::fs::write(
            root.join("good").join(SKILL_FILE),
            skill_text("good", "fine"),
        )
        .unwrap();

        let roots = [(SkillSource::Workspace, root.as_path())];
        let skill = load(&roots, "good").expect("valid loads").expect("found");
        assert_eq!(skill.metadata.name, "good");
        assert_eq!(
            skill.root,
            root.join("good"),
            "Skill exposes the package dir"
        );
        assert!(skill.body.contains("BODY TEXT"));

        let e = load(&roots, "broken").expect_err("invalid skill is a load error");
        assert!(e.to_string().contains("missing frontmatter"));
        assert!(
            load(&roots, "absent")
                .expect("no error when absent")
                .is_none()
        );
        assert!(
            load(&roots, "Not_Valid")
                .expect("invalid name never matches")
                .is_none()
        );
    }

    #[test]
    fn missing_local_root_does_not_abort_global_load() {
        let dir = tempfile::tempdir().unwrap();
        let global = dir.path().join("global");
        let skill_dir = global.join("auth");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join(SKILL_FILE),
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
        let skill = load(&roots, "auth").expect("valid").expect("must load");
        assert_eq!(skill.metadata.name, "auth");
        assert_eq!(skill.metadata.source, SkillSource::Global);
        assert!(skill.body.contains("GLOBAL BODY"));
        assert_eq!(skill.root, global.join("auth"));
    }

    #[test]
    fn spec_metadata_map_and_tool_lists_do_not_reject_a_skill() {
        let metadata = validate_skill(
            "---\nname: ok-name\ndescription: x\nmetadata:\n  author: someone\n  version: \"1.0\"\ncompatibility: any\nallowed-tools:\n  - read_file\n  - shell\nlicense: MIT\n---\nbody",
        )
        .expect("spec fields parse");
        assert!(metadata.warnings.is_empty(), "{:?}", metadata.warnings);
        assert_eq!(metadata.allowed_tools, vec!["read_file", "shell"]);
        assert_eq!(metadata.license.as_deref(), Some("MIT"));
    }

    #[test]
    fn plain_multiline_description_folds() {
        let metadata = validate_skill(
            "---\nname: ok-name\ndescription: first line\n  second line\n\n  third line\nlicense: MIT\n---\nbody",
        )
        .expect("plain scalar continuation");
        assert_eq!(metadata.description, "first line second line third line");
        assert_eq!(metadata.license.as_deref(), Some("MIT"));
    }

    #[test]
    fn plugin_layouts_and_symlinks_are_discovered_deterministically() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        let write = |path: PathBuf, name: &str, description: &str| {
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join(SKILL_FILE), skill_text(name, description)).unwrap();
        };
        write(root.join("flat"), "flat", "flat");
        write(root.join("plugin-a/skills/shared"), "shared", "from a");
        write(root.join("plugin-b/direct"), "direct", "direct");
        write(root.join("plugin-b/shared"), "shared", "from b");
        // A plugin linked from elsewhere, an alias, a cycle and a dangling
        // link: the shapes a real ~/.agents/skills holds.
        write(
            dir.path().join("elsewhere/skills/linked"),
            "linked",
            "linked",
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            symlink(dir.path().join("elsewhere/skills"), root.join("plugin-c")).unwrap();
            symlink(root.join("flat"), root.join("alias")).unwrap();
            symlink(&root, root.join("plugin-b/cycle")).unwrap();
            symlink(dir.path().join("gone"), root.join("dangling")).unwrap();
        }
        let roots = [(SkillSource::Global, root.as_path())];
        let found = discover(&roots);
        let active: Vec<&SkillMetadata> =
            found.iter().filter(|m| m.shadowed_by.is_none()).collect();
        let mut names: Vec<&str> = active.iter().map(|m| m.name.as_str()).collect();
        names.sort_unstable();
        #[cfg(unix)]
        assert_eq!(names, ["direct", "flat", "linked", "shared"]);
        let shared = active.iter().find(|m| m.name == "shared").unwrap();
        assert_eq!(
            shared.description, "from a",
            "sorted path wins inside a root"
        );
        assert_eq!(found.iter().filter(|m| m.name == "flat").count(), 1);
        assert_eq!(
            load(&roots, "shared")
                .unwrap()
                .unwrap()
                .metadata
                .description,
            "from a",
            "load picks the same winner as discovery"
        );
    }

    #[test]
    fn invalid_copy_warns_without_hiding_a_valid_skill() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("a-plugin/same")).unwrap();
        std::fs::write(
            root.join("a-plugin/same").join(SKILL_FILE),
            "no frontmatter",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("b-plugin/same")).unwrap();
        std::fs::write(
            root.join("b-plugin/same").join(SKILL_FILE),
            skill_text("same", "valid copy"),
        )
        .unwrap();
        let roots = [(SkillSource::Global, root.as_path())];
        let found = discover(&roots);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].shadowed_by, None);
        assert_eq!(
            load(&roots, "same").unwrap().unwrap().metadata.description,
            "valid copy"
        );
    }

    #[test]
    fn name_mismatch_with_directory_warns() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("someone-else");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join(SKILL_FILE), skill_text("renamed-skill", "fine")).unwrap();
        let skill = parse_skill_md(
            &base.join(SKILL_FILE),
            SkillSource::Workspace,
            &skill_text("renamed-skill", "fine"),
        )
        .expect("parses");
        assert!(
            skill
                .metadata
                .warnings
                .iter()
                .any(|w| w.contains("someone-else")),
            "directory/frontmatter name disagreement is recorded: {:?}",
            skill.metadata.warnings
        );
        assert_eq!(skill.metadata.skill_md, base.join(SKILL_FILE));
        assert_eq!(skill.root, base);
    }
}
