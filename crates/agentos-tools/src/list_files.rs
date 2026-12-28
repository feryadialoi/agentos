//! File discovery tool over the workspace tree.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use walkdir::WalkDir;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::fs_safety::{
    SKIPPED_DIRS, canonical_workspace, effective_workspace, resolve_in_workspace,
};

const DEFAULT_DEPTH: usize = 4;
const MAX_ENTRIES: usize = 2000;

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(title = "ListFilesInput", description = "List files in the workspace")]
struct ListFilesInput {
    /// Optional subdirectory to list from, relative to the workspace root.
    #[serde(default)]
    path: Option<String>,
    /// Maximum directory depth (default 4).
    #[serde(default)]
    depth: Option<u32>,
}

/// Lists files in the workspace, skipping build artifacts.
pub struct ListFilesTool {
    root: Arc<PathBuf>,
    schema: Value,
}

impl ListFilesTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(ListFilesInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        })
    }
}

#[async_trait]
impl Tool for ListFilesTool {
    fn name(&self) -> &str {
        "list_files"
    }

    fn description(&self) -> &str {
        "List file paths in the workspace (or a subdirectory), up to a depth limit. Skips .git, target, node_modules and similar directories."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    fn repeatable(&self) -> bool {
        true
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed: ListFilesInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let depth = parsed.depth.unwrap_or(DEFAULT_DEPTH as u32).max(1) as usize;
        let root = effective_workspace(&self.root, &ctx.workspace)?;
        let base = match parsed.path.as_deref() {
            Some(sub) => resolve_in_workspace(&root, sub)?,
            None => root,
        };

        let mut entries: Vec<String> = Vec::new();
        let mut truncated = false;
        for entry in WalkDir::new(&base)
            .max_depth(depth)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                crate::fs_safety::host_protected_lexical(e.path()).is_none()
                    && (e.file_type().is_file()
                        || !e
                            .file_name()
                            .to_str()
                            .map(|n| SKIPPED_DIRS.contains(&n))
                            .unwrap_or(true))
            })
        {
            let entry = match entry {
                Ok(e) => e,
                Err(_) => continue,
            };
            if !entry.file_type().is_file() {
                continue;
            }
            match entry.path().strip_prefix(&base) {
                Ok(rel) => entries.push(rel.to_string_lossy().into_owned()),
                Err(_) => continue,
            }
            if entries.len() >= MAX_ENTRIES {
                truncated = true;
                break;
            }
        }

        entries.sort();
        let mut content = entries.join("\n");
        if truncated {
            content.push_str("\n[list truncated at 2000 entries]");
        }
        if content.is_empty() {
            content = "(no files found)".to_owned();
        }

        Ok(ToolOutput {
            content,
            metadata: Some(serde_json::json!({ "count": entries.len() })),
        })
    }
}
