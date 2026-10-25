//! `agentos skill …` CLI commands (ADR 0028).
//!
//! This module is wired into the CLI dispatcher separately: it exposes one
//! command (`agentos skill` with `list`, `inspect`, `validate`, `add`,
//! `remove` subcommands) plus a `run` dispatch entry. Workspace/config
//! resolution reuses the same `ResolvedConfig::resolve` other subcommands
//! use (see `crate::config_resolve`).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Subcommand;

use crate::config_resolve::ResolvedConfig;
use agentos_skills::{
    SKILL_FILE, SkillScan, SkillSource, discover_with_errors, load, parse_skill_md,
};

/// The `agentos skill` subcommand surface (clap derive, wired by main.rs).
#[derive(Subcommand)]
pub enum CommandKind {
    /// List discovered skills in precedence order.
    List,
    /// Show full metadata and bundled files of one skill.
    Inspect {
        /// Skill name.
        name: String,
    },
    /// Validate a SKILL.md file or skill directory directly.
    Validate {
        /// SKILL.md file or directory.
        path: String,
    },
    /// Install a skill directory or SKILL.md into .agents/skills of the
    /// workspace.
    Add {
        /// Skill dir or SKILL.md path.
        source: String,
        /// Overwrite an existing skill of the same name.
        #[arg(long)]
        force: bool,
    },
    /// Remove a skill from the workspace skills dir only.
    Remove {
        /// Skill name.
        name: String,
    },
}

/// Dispatches one parsed `agentos skill …` variant against the snapshot.
pub async fn run(resolved: &ResolvedConfig, kind: CommandKind) -> Result<()> {
    let workspace = resolved.workspace.clone();
    match kind {
        CommandKind::List => list(&workspace, &resolved.skill_directories),
        CommandKind::Inspect { name } => {
            inspect(&workspace, &resolved.skill_directories, &name).await
        }
        CommandKind::Validate { path } => validate(&path).await,
        CommandKind::Add { source, force } => add(&workspace, source, force).await,
        CommandKind::Remove { name } => remove(&workspace, &name).await,
    }
}

/// Builds the `skill` subcommand tree for help banners and tests; mirrors
/// [`CommandKind`] one to one.
#[cfg(test)]
pub fn command() -> clap::Command {
    fn command_for() -> clap::Command {
        clap::Command::new("skill").about("Manage AgentOS skills (SKILL.md packages)")
    }
    CommandKind::augment_subcommands(command_for())
}

/// Skill roots in precedence order, mirroring the agent wiring: the
/// workspace-local directory first, then `[skills].directories` extras,
/// then the user-global home directory.
fn skill_roots(workspace: &Path, extra_directories: &[PathBuf]) -> Vec<(SkillSource, PathBuf)> {
    let mut roots = vec![(
        SkillSource::Workspace,
        workspace.join(".agents").join("skills"),
    )];
    for extra in extra_directories {
        roots.push((SkillSource::Workspace, extra.clone()));
    }
    if let Ok(home) = std::env::var("HOME") {
        roots.push((
            SkillSource::Global,
            PathBuf::from(home).join(".agents").join("skills"),
        ));
    }
    roots
}

fn roots_snapshot(roots: &[(SkillSource, PathBuf)]) -> Vec<(SkillSource, &Path)> {
    roots
        .iter()
        .map(|(source, path)| (*source, path.as_path()))
        .collect()
}

fn trimmed(description: &str, max: usize) -> &str {
    match description.char_indices().nth(max) {
        Some((idx, _)) => &description[..idx],
        None => description,
    }
}

/// Lists discovered skills in precedence order; invalid skills are shown
/// with their validation error instead of disappearing silently.
fn list(workspace: &Path, extra_directories: &[PathBuf]) -> Result<()> {
    let roots = skill_roots(workspace, extra_directories);
    let scans = discover_with_errors(&roots_snapshot(&roots));
    if scans.is_empty() {
        println!(
            "no skills found under {} (--workspace selects another workspace)",
            roots[0].1.display()
        );
        return Ok(());
    }
    println!("skills (the first root wins name conflicts):");
    for scan in scans {
        match scan {
            SkillScan::Valid(metadata) => {
                println!(
                    "  {:<24} {:<9} {}",
                    metadata.name,
                    metadata.source.as_str(),
                    trimmed(&metadata.description, 120)
                );
                println!("      origin: {}", metadata.skill_md.display());
                if let Some(replacement) = &metadata.shadowed_by {
                    println!("      shadowed_by: {}", replacement.display());
                }
                for shadow in &metadata.shadows {
                    println!("      shadows: {}", shadow.display());
                }
                for warning in &metadata.warnings {
                    println!("      warning: {warning}");
                }
            }
            SkillScan::Invalid {
                skill_md, error, ..
            } => {
                println!("- invalid skill at {}", skill_md.display());
                println!("      error: {error}");
            }
        }
    }
    Ok(())
}

/// Prints full metadata, body length and bundled files of one skill.
async fn inspect(workspace: &Path, extra_directories: &[PathBuf], name: &str) -> Result<()> {
    let roots = skill_roots(workspace, extra_directories);
    let skill = load(&roots_snapshot(&roots), name)?
        .ok_or_else(|| anyhow::anyhow!("skill {name:?} not found; run `agentos skill list`"))?;
    let metadata = &skill.metadata;
    println!("name:          {}", metadata.name);
    println!("source:        {}", metadata.source.as_str());
    println!("origin:        {}", metadata.skill_md.display());
    println!("root:          {}", skill.root.display());
    println!(
        "license:       {}",
        metadata.license.as_deref().unwrap_or("(none)")
    );
    println!(
        "allowed-tools: {}",
        if metadata.allowed_tools.is_empty() {
            "(none)".to_owned()
        } else {
            metadata.allowed_tools.join(", ")
        }
    );
    for warning in &metadata.warnings {
        println!("warning:       {warning}");
    }
    if let Some(replacement) = &metadata.shadowed_by {
        println!("shadowed_by:   {}", replacement.display());
    }
    for shadow in &metadata.shadows {
        println!("shadows:       {}", shadow.display());
    }
    println!("body:          {} byte(s)", skill.body.len());
    println!("bundled files:");
    let files = bundled_files(&skill.root);
    if files.is_empty() {
        println!("  (none; the skill is just the SKILL.md)");
    }
    for file in files {
        println!("  {}", file.display());
    }
    Ok(())
}

/// Every file under the skill package except `SKILL.md` itself
/// (scripts, references, assets, and anything else bundled), sorted.
fn bundled_files(root: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .map(walkdir::DirEntry::into_path)
        .filter(|path| path.file_name().is_some_and(|name| name != SKILL_FILE))
        .collect();
    files.sort();
    files
}

/// Validates a `SKILL.md` file or directory directly.
async fn validate(path_arg: &str) -> Result<()> {
    let path = PathBuf::from(path_arg);
    let skill_md = if path.is_file() {
        path.clone()
    } else {
        path.join(SKILL_FILE)
    };
    let text = std::fs::read_to_string(&skill_md)
        .with_context(|| format!("reading {} for validation", skill_md.display()))?;
    match parse_skill_md(&skill_md, SkillSource::Workspace, &text) {
        Ok(skill) => {
            let metadata = &skill.metadata;
            println!("name:          {} (valid)", metadata.name);
            println!("description:   {}", trimmed(&metadata.description, 120));
            println!(
                "license:       {}",
                metadata.license.as_deref().unwrap_or("(none)")
            );
            println!(
                "allowed-tools: {}",
                if metadata.allowed_tools.is_empty() {
                    "(none)".to_owned()
                } else {
                    metadata.allowed_tools.join(", ")
                }
            );
            println!("body:          {} byte(s)", skill.body.len());
            for warning in &metadata.warnings {
                println!("warning:       {warning}");
            }
            Ok(())
        }
        Err(e) => {
            eprintln!("invalid skill at {}", skill_md.display());
            Err(anyhow::anyhow!("{e}"))
        }
    }
}

/// Installs a skill (package directory or standalone `SKILL.md`) into
/// `<workspace>/.agents/skills/<name>`, where `<name>` is the validated
/// frontmatter name. Refuses to overwrite an existing package unless
/// `--force` was given.
async fn add(workspace: &Path, source_arg: String, force: bool) -> Result<()> {
    let source = PathBuf::from(source_arg);
    let skill_md = if source.is_file() {
        source.clone()
    } else {
        source.join(SKILL_FILE)
    };
    let text = std::fs::read_to_string(&skill_md).with_context(|| {
        format!(
            "installing from {source:?}: no readable SKILL.md; expected a skill directory \
             or a SKILL.md file"
        )
    })?;
    let skill = parse_skill_md(&skill_md, SkillSource::Workspace, &text)
        .map_err(|e| anyhow::anyhow!("refusing to install an invalid skill: {e}"))?;
    let name = skill.metadata.name.clone();

    let target = workspace.join(".agents").join("skills").join(&name);
    if target.exists() {
        if !force {
            return Err(anyhow::anyhow!(
                "skill {name:?} already exists at {}; pass --force to overwrite",
                target.display()
            ));
        }
        std::fs::remove_dir_all(&target).context(format!("replacing {}", target.display()))?;
    }
    if let Some(package_dir) = skill_md.parent() {
        copy_dir(package_dir, &target)?;
    } else {
        // Standalone file edge (no parent in the path): install bare.
        std::fs::create_dir_all(&target).context(format!("creating {}", target.display()))?;
        std::fs::write(target.join(SKILL_FILE), text)
            .context(format!("writing {}", target.join(SKILL_FILE).display()))?;
    }
    println!("installed skill {name} at {}", target.display());
    Ok(())
}

/// Copies a skill package recursively (walkdir + plain file copies; no
/// additional dependency). Vendored metadata directories (`.git`) are
/// skipped.
fn copy_dir(source: &Path, target: &Path) -> Result<()> {
    for entry in walkdir::WalkDir::new(source)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| !is_vcs_dir(entry.path()))
    {
        let relative = entry
            .path()
            .strip_prefix(source)
            .context("copying skill package")?;
        let destination = target.join(relative);
        if entry.file_type().is_dir() {
            std::fs::create_dir_all(&destination)
                .context(format!("creating {}", destination.display()))?;
        } else {
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)
                    .context(format!("creating {}", parent.display()))?;
            }
            std::fs::copy(entry.path(), &destination).context(format!(
                "copying {} to {}",
                entry.path().display(),
                destination.display()
            ))?;
        }
    }
    Ok(())
}

fn is_vcs_dir(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == ".git")
}

/// Removes a skill from the workspace skills dir only; user-global skills
/// are intentionally untouched (they are outside the workspace).
async fn remove(workspace: &Path, name: &str) -> Result<()> {
    let target = workspace.join(".agents").join("skills").join(name);
    if !target.is_dir() {
        return Err(anyhow::anyhow!(
            "no workspace skill {name:?} at {} \
             (workspace level only; a global skill must be removed by hand)",
            target.display()
        ));
    }
    std::fs::remove_dir_all(&target).context(format!("removing {}", target.display()))?;
    println!("removed skill {name} from {}", target.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;

    /// Parses a subcommand variant from argument words.
    #[derive(clap::Parser)]
    struct SkillArgs {
        #[command(subcommand)]
        kind: CommandKind,
    }

    fn parse_kind(args: &[&str]) -> CommandKind {
        // The wrapper is the root: `skill` is already implied.
        let mut words = vec!["agentos".to_owned()];
        words.extend(args.iter().map(|s| s.to_string()));
        SkillArgs::parse_from(words).kind
    }

    #[test]
    fn command_defines_all_subcommands() {
        let command = command();
        for name in ["list", "inspect", "validate", "add", "remove"] {
            assert!(
                command.find_subcommand(name).is_some(),
                "missing subcommand {name}"
            );
        }
        assert!(
            command
                .find_subcommand("add")
                .unwrap()
                .get_arguments()
                .any(|a| a.get_long() == Some("force")),
            "add carries --force"
        );
    }

    #[tokio::test]
    async fn add_then_remove_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let source_dir = dir.path().join("source-skill");
        std::fs::create_dir_all(source_dir.join("scripts")).unwrap();
        std::fs::write(
            source_dir.join(SKILL_FILE),
            "---\nname: roundtrip-skill\ndescription: demo\n---\nBODY",
        )
        .unwrap();
        std::fs::write(source_dir.join("scripts").join("helper.sh"), "echo hi").unwrap();

        let resolved = crate::config_resolve::ResolvedConfig::resolve(
            Some(workspace.clone()),
            None,
            None,
            false,
            false,
        )
        .map_err(|e| anyhow::anyhow!(e))
        .unwrap();
        run(
            &resolved,
            parse_kind(&["add", source_dir.to_str().unwrap()]),
        )
        .await
        .expect("add runs");
        let installed = workspace
            .join(".agents")
            .join("skills")
            .join("roundtrip-skill");
        assert_eq!(
            std::fs::read_to_string(installed.join("scripts").join("helper.sh"))
                .expect("bundled file copied"),
            "echo hi"
        );

        // Re-add without --force refuses; with --force it succeeds.
        let refused = run(
            &resolved,
            parse_kind(&["add", source_dir.to_str().unwrap()]),
        )
        .await;
        assert!(refused.is_err(), "overwrite refused without --force");
        run(
            &resolved,
            CommandKind::Add {
                source: source_dir.to_str().unwrap().to_owned(),
                force: true,
            },
        )
        .await
        .expect("add --force runs");

        // Remove deletes from the workspace dir only.
        run(
            &resolved,
            CommandKind::Remove {
                name: "roundtrip-skill".into(),
            },
        )
        .await
        .expect("remove runs");
        assert!(!installed.exists());
    }

    #[tokio::test]
    async fn remove_unknown_skill_errors() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().to_path_buf();
        let resolved = crate::config_resolve::ResolvedConfig::resolve(
            Some(workspace.clone()),
            None,
            None,
            false,
            false,
        )
        .map_err(|e| anyhow::anyhow!(e))
        .unwrap();
        let err = run(
            &resolved,
            CommandKind::Remove {
                name: "ghost".into(),
            },
        )
        .await
        .expect_err("unknown skill");
        assert!(err.to_string().contains("ghost"), "{err}");
    }
}
