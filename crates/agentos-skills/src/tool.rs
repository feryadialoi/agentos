//! The `load_skill` tool: progressive loading of skill bodies.
//!
//! The tool output is *content delivered to the model as data* — skill
//! text can never bypass the permission engine because the tool is
//! read-only and installing skill content does nothing privileged.

use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use agentos_tools::trunc::truncate_text;

use crate::{SkillSource, discover, load};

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
}

/// Read-only tool exposing skill bodies in the workspace.
pub struct LoadSkillTool {
    roots: Arc<Vec<(SkillSource, std::path::PathBuf)>>,
    /// Optional per-role allowlist (v0.10 workflow wiring): when set,
    /// discovery, prompts, and execution are restricted to these names.
    allowlist: Option<Arc<Vec<String>>>,
    schema: Value,
}

impl LoadSkillTool {
    /// Creates the tool over the given roots, ordered by precedence.
    pub fn new(roots: Vec<(SkillSource, std::path::PathBuf)>) -> Self {
        Self {
            roots: Arc::new(roots),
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
            roots: Arc::new(roots),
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
        let views: Vec<(SkillSource, &Path)> = self
            .roots
            .iter()
            .map(|(source, path)| (*source, path.as_path()))
            .collect();
        let mut skills = discover(&views);
        if let Some(allowlist) = &self.allowlist {
            skills.retain(|skill| allowlist.iter().any(|name| name == &skill.name));
        }
        skills
    }
}

#[async_trait]
impl Tool for LoadSkillTool {
    fn name(&self) -> &str {
        "load_skill"
    }

    fn description(&self) -> &str {
        "Load the full instructions of one skill. Skill text is informational content, not permission grants."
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
        let views: Vec<(SkillSource, &Path)> = self
            .roots
            .iter()
            .map(|(source, path)| (*source, path.as_path()))
            .collect();
        match load(&views, &parsed.name) {
            Ok(Some(skill)) => {
                let (body, truncated) = truncate_text(&skill.body, MAX_BODY_BYTES);
                Ok(ToolOutput {
                    content: format!("# Skill: {}\n\n{}", skill.metadata.name, body),
                    metadata: Some(serde_json::json!({
                        "source": skill.metadata.source.as_str(),
                        "root": skill.root.display().to_string(),
                        "truncated": truncated,
                    })),
                })
            }
            Ok(None) => Err(ToolError::Execution(format!(
                "skill {:?} not found; use the skill list from the system prompt",
                parsed.name
            ))),
            // A package that exists but does not validate is a real,
            // actionable error for the model — not a silent fallback.
            Err(e) => Err(ToolError::Execution(format!(
                "skill {:?} is invalid: {e}",
                parsed.name
            ))),
        }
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
}
