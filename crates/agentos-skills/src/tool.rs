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

use crate::{SkillSource, discover, load};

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
    schema: Value,
}

impl LoadSkillTool {
    /// Creates the tool over the given roots, ordered by precedence.
    pub fn new(roots: Vec<(SkillSource, std::path::PathBuf)>) -> Self {
        Self {
            roots: Arc::new(roots),
            schema: serde_json::to_value(schemars::schema_for!(LoadSkillInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        }
    }

    /// Summarizes available skills for prompt injection.
    pub fn summary_for_prompt(&self) -> String {
        let mut lines =
            vec!["Available skills (use the load_skill tool for full instructions):".into()];
        for metadata in self.metadata() {
            lines.push(format!(
                "- {} ({}): {}",
                metadata.name,
                metadata.source.as_str(),
                metadata.description
            ));
        }
        lines.join("\n")
    }

    /// Current skill metadata in precedence order.
    pub fn metadata(&self) -> Vec<crate::SkillMetadata> {
        let views: Vec<(SkillSource, &Path)> = self
            .roots
            .iter()
            .map(|(source, path)| (*source, path.as_path()))
            .collect();
        discover(&views)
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
        let views: Vec<(SkillSource, &Path)> = self
            .roots
            .iter()
            .map(|(source, path)| (*source, path.as_path()))
            .collect();
        match load(&views, &parsed.name) {
            Some(skill) => Ok(ToolOutput {
                content: format!("# Skill: {}\n\n{}", skill.metadata.name, skill.body),
                metadata: Some(serde_json::json!({ "source": skill.metadata.source.as_str() })),
            }),
            None => Err(ToolError::Execution(format!(
                "skill {:?} not found; use the skill list from the system prompt",
                parsed.name
            ))),
        }
    }
}
