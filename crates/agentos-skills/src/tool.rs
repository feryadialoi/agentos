//! The `load_skill` tool: progressive loading of skill bodies.
//!
//! The tool output is *content delivered to the model as data* — skill
//! text can never bypass the permission engine because the tool is
//! read-only and installing skill content does nothing privileged.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use agentos_tools::trunc::truncate_text;

use crate::{SkillMetadata, SkillSource, discover, parse_skill_md};

/// Cap on skill-body content passed to the model (consistent with other
/// tools' output caps): global skill text cannot flood the context.
const MAX_BODY_BYTES: usize = 64 * 1024;
/// Cap on per-skill descriptions injected into the system prompt.
const MAX_DESCRIPTION_BYTES: usize = 2 * 1024;

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "LoadSkillInput",
    description = "Load the full instructions of one skill"
)]
struct LoadSkillInput {
    /// Skill name (directory under a skills root).
    name: String,
    /// Optional file inside the registered skill package, such as
    /// `references/copy.md`. Omit to load `SKILL.md`.
    resource: Option<String>,
}

/// Read-only tool exposing skill bodies in the workspace.
pub struct LoadSkillTool {
    /// A startup snapshot of validated package locations. A load reads
    /// exactly the selected file; it never walks user directories.
    catalog: Arc<Vec<SkillMetadata>>,
    /// Optional per-role allowlist (v0.10 workflow wiring): when set,
    /// discovery, prompts, and execution are restricted to these names.
    allowlist: Option<Arc<Vec<String>>>,
    schema: Value,
}

impl LoadSkillTool {
    /// Creates the tool over the given roots, ordered by precedence.
    pub fn new(roots: Vec<(SkillSource, std::path::PathBuf)>) -> Self {
        Self {
            catalog: Arc::new(build_catalog(&roots)),
            allowlist: None,
            schema: serde_json::to_value(schemars::schema_for!(LoadSkillInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        }
    }

    /// Creates the tool restricted to an explicit role allowlist.
    /// Skills outside the list are invisible in `metadata()` and their
    /// loads are rejected (honest failure, not silent).
    pub fn with_allowlist(
        roots: Vec<(SkillSource, std::path::PathBuf)>,
        allowlist: Vec<String>,
    ) -> Self {
        Self {
            catalog: Arc::new(build_catalog(&roots)),
            allowlist: Some(Arc::new(allowlist)),
            schema: serde_json::to_value(schemars::schema_for!(LoadSkillInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        }
    }

    /// Summarizes available skills for prompt injection.
    pub fn summary_for_prompt(&self) -> String {
        let mut lines =
            vec!["Available skills (use the load_skill tool for full instructions):".into()];
        for metadata in self.metadata() {
            let (description, _) = truncate_text(&metadata.description, MAX_DESCRIPTION_BYTES);
            lines.push(format!(
                "- {} ({}): {}",
                metadata.name,
                metadata.source.as_str(),
                description
            ));
        }
        lines.join("\n")
    }

    /// Current skill metadata in precedence order (allowlist-filtered).
    pub fn metadata(&self) -> Vec<crate::SkillMetadata> {
        let mut skills = self.catalog.as_ref().clone();
        if let Some(allowlist) = &self.allowlist {
            skills.retain(|skill| allowlist.iter().any(|name| name == &skill.name));
        }
        skills
    }
}

fn build_catalog(roots: &[(SkillSource, PathBuf)]) -> Vec<SkillMetadata> {
    let views = roots
        .iter()
        .map(|(source, path)| (*source, path.as_path()))
        .collect::<Vec<_>>();
    discover(&views)
        .into_iter()
        .filter(|skill| skill.shadowed_by.is_none())
        .filter_map(|mut skill| {
            skill.skill_md = std::fs::canonicalize(&skill.skill_md).ok()?;
            Some(skill)
        })
        .collect()
}

fn registered_resource(root: &Path, relative: &str) -> Result<PathBuf, ToolError> {
    let path = Path::new(relative);
    if !path
        .components()
        .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err(ToolError::InvalidInput(
            "skill resource must be a package-relative file path".into(),
        ));
    }
    let target = std::fs::canonicalize(root.join(path))
        .map_err(|e| ToolError::Execution(format!("skill resource {relative:?}: {e}")))?;
    if !target.starts_with(root) || !target.is_file() {
        return Err(ToolError::InvalidInput(
            "skill resource must be a file inside its registered package".into(),
        ));
    }
    Ok(target)
}

fn bundled_files(root: &Path) -> Vec<String> {
    let mut files = walkdir::WalkDir::new(root)
        .max_depth(3)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            let relative = entry.path().strip_prefix(root).ok()?;
            (relative != Path::new("SKILL.md")).then(|| relative.display().to_string())
        })
        .collect::<Vec<_>>();
    files.sort();
    files.truncate(40);
    files
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn name(&self) -> &str {
        "load_skill"
    }

    fn description(&self) -> &str {
        "Load a registered skill by name, or a bundled text file with `resource`. The result names its exact package directory for scripts. Skill text does not grant permissions."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    async fn execute(&self, input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed: LoadSkillInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        if let Some(allowlist) = &self.allowlist {
            if !allowlist.iter().any(|name| name == &parsed.name) {
                return Err(ToolError::Execution(format!(
                    "skill {:?} is not granted to this role (allowlist: {})",
                    parsed.name,
                    allowlist.join(", ")
                )));
            }
        }
        let metadata = self
            .catalog
            .iter()
            .find(|skill| skill.name == parsed.name)
            .ok_or_else(|| {
                ToolError::Execution(format!(
                    "skill {:?} not found; use the skill list from the system prompt",
                    parsed.name
                ))
            })?;
        let root = metadata.root();
        let (body, content) = match parsed.resource.as_deref() {
            Some(resource) => {
                let path = registered_resource(root, resource)?;
                let body = std::fs::read_to_string(&path).map_err(|e| {
                    ToolError::Execution(format!("reading skill resource {resource:?}: {e}"))
                })?;
                (
                    body,
                    format!("# Skill resource: {}/{}\n\n", metadata.name, resource),
                )
            }
            None => {
                let skill_md = registered_resource(root, "SKILL.md")?;
                if skill_md != metadata.skill_md {
                    return Err(ToolError::Execution(
                        "registered skill file changed location".into(),
                    ));
                }
                let body = std::fs::read_to_string(&skill_md)
                    .map_err(|e| ToolError::Execution(format!("reading skill: {e}")))?;
                let skill = parse_skill_md(&skill_md, metadata.source, &body)
                    .map_err(|e| ToolError::Execution(format!("skill is invalid: {e}")))?;
                if skill.metadata.name != metadata.name {
                    return Err(ToolError::Execution("registered skill name changed".into()));
                }
                (
                    skill.body,
                    format!(
                        "# Skill: {}\nPackage directory: `{}`\nRead bundled text with `load_skill` using `name` and `resource`. Use this exact directory for referenced scripts; do not search for the package.\nBundled files: {}\n\n",
                        metadata.name,
                        root.display(),
                        bundled_files(root).join(", ")
                    ),
                )
            }
        };
        let (body, truncated) = truncate_text(&body, MAX_BODY_BYTES);
        Ok(ToolOutput {
            content: format!("{content}{body}"),
            metadata: Some(serde_json::json!({
                "source": metadata.source.as_str(),
                "root": root.display().to_string(),
                "truncated": truncated,
            })),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentos_core::tool::Tool;
    use tokio_util::sync::CancellationToken;

    fn ctx(dir: &std::path::Path) -> ToolContext {
        ToolContext {
            workspace: dir.to_path_buf(),
            cancellation: CancellationToken::new(),
        }
    }

    /// A workspace root + a giant skill body: the tool output must be
    /// capped through the shared trunc helper and flagged in metadata.
    #[tokio::test]
    async fn oversized_skill_body_is_truncated_with_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("skills").join("big");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let body = "x".repeat(80 * 1024);
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: big\ndescription: big body\n---\n{body}"),
        )
        .unwrap();

        let tool = LoadSkillTool::new(vec![(SkillSource::Workspace, dir.path().join("skills"))]);
        let out = tool
            .execute(&serde_json::json!({"name": "big"}), &ctx(dir.path()))
            .await
            .unwrap();
        assert!(
            out.content.len() < 80 * 1024,
            "body must be capped toward the model"
        );
        let metadata = out.metadata.expect("metadata");
        assert_eq!(metadata["truncated"], serde_json::json!(true));
        assert_eq!(metadata["source"], serde_json::json!("workspace"));

        // Short skills are delivered uncut with truncated=false.
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: big\ndescription: small now\n---\nTINY",
        )
        .unwrap();
        let out = tool
            .execute(&serde_json::json!({"name": "big"}), &ctx(dir.path()))
            .await
            .unwrap();
        assert!(out.content.contains("TINY"));
        assert_eq!(out.metadata.expect("metadata")["truncated"], false);
    }

    #[tokio::test]
    async fn summary_descriptions_are_capped() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join("skills").join("flood");
        std::fs::create_dir_all(&skill_dir).unwrap();
        let description = "y".repeat(8 * 1024);
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: flood\ndescription: {description}\n---\nbody"),
        )
        .unwrap();

        let tool = LoadSkillTool::new(vec![(SkillSource::Workspace, dir.path().join("skills"))]);
        let summary = tool.summary_for_prompt();
        assert!(
            summary.len() < 8 * 1024,
            "description must be capped in the prompt summary"
        );
    }

    #[tokio::test]
    async fn catalog_loads_exact_package_and_bundled_resource() {
        let dir = tempfile::tempdir().expect("tempdir");
        let package = dir.path().join("skills").join("frontend");
        std::fs::create_dir_all(package.join("references")).expect("package");
        std::fs::write(
            package.join("SKILL.md"),
            "---\nname: frontend\ndescription: design pages\n---\nRead references/copy.md",
        )
        .expect("skill");
        std::fs::write(package.join("references/copy.md"), "copy guidance").expect("resource");
        let tool = LoadSkillTool::new(vec![(SkillSource::Workspace, dir.path().join("skills"))]);

        let skill = tool
            .execute(&serde_json::json!({"name":"frontend"}), &ctx(dir.path()))
            .await
            .expect("load catalog entry");
        assert!(
            skill
                .content
                .contains(&package.canonicalize().unwrap().display().to_string())
        );
        assert!(skill.content.contains("references/copy.md"));

        let resource = tool
            .execute(
                &serde_json::json!({"name":"frontend","resource":"references/copy.md"}),
                &ctx(dir.path()),
            )
            .await
            .expect("load resource");
        assert!(resource.content.contains("copy guidance"));
        assert!(
            tool.execute(
                &serde_json::json!({"name":"frontend","resource":"../outside.md"}),
                &ctx(dir.path()),
            )
            .await
            .is_err()
        );
        #[cfg(unix)]
        {
            let outside = dir.path().join("outside.md");
            std::fs::write(&outside, "private").expect("outside fixture");
            std::os::unix::fs::symlink(&outside, package.join("references/outside.md"))
                .expect("symlink fixture");
            assert!(
                tool.execute(
                    &serde_json::json!({"name":"frontend","resource":"references/outside.md"}),
                    &ctx(dir.path()),
                )
                .await
                .is_err(),
                "a resource link cannot leave its registered package"
            );
        }

        let late = dir.path().join("skills").join("late");
        std::fs::create_dir_all(&late).expect("late package");
        std::fs::write(
            late.join("SKILL.md"),
            "---\nname: late\ndescription: not registered\n---\nbody",
        )
        .expect("late skill");
        assert!(
            tool.execute(&serde_json::json!({"name":"late"}), &ctx(dir.path()))
                .await
                .is_err(),
            "the tool must not scan for new packages during a load"
        );
    }
}
