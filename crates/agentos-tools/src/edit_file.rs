//! Precise text replacement tool ("string surgery") for code edits.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use agentos_core::ids::RunId;
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::fs_safety::{
    canonical_workspace, effective_workspace, lock_for_change, resolve_in_workspace, write_text,
};
use crate::host::HostFiles;
use crate::undo::ChangeLog;

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "EditFileInput",
    description = "Replace exact text in a workspace file"
)]
struct EditFileInput {
    /// Path relative to the workspace root.
    path: String,
    /// Exact existing text to replace (must match the file byte-for-byte).
    old_string: String,
    /// Replacement text.
    new_string: String,
    /// Replace every occurrence instead of exactly one? Default: false.
    #[serde(default)]
    replace_all: Option<bool>,
}

/// Applies an exact string replacement to a text file, atomically.
#[derive(Clone)]
pub struct EditFileTool {
    root: Arc<PathBuf>,
    schema: Value,
    undoable: bool,
    /// The changes of the run this tool serves.
    changes: Option<ChangeLog>,
    host: Option<Arc<dyn HostFiles>>,
}

impl EditFileTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(EditFileInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
            undoable: false,
            changes: None,
            host: None,
        })
    }

    /// Reads and writes through `host`.
    pub fn with_host(mut self, host: Option<Arc<dyn HostFiles>>) -> Self {
        self.host = host;
        self
    }

    /// Records changes, so that [`crate::undo::undo`] can take them back.
    pub fn undoable(mut self, enabled: bool) -> Self {
        self.undoable = enabled;
        self
    }
}

#[async_trait]
impl Tool for EditFileTool {
    fn name(&self) -> &str {
        "edit_file"
    }

    fn description(&self) -> &str {
        "Replace an exact string in a text file inside the workspace. old_string must occur exactly once unless replace_all is set."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::MutatesWorkspace
    }

    fn for_run(&self, run: RunId) -> Vec<Arc<dyn Tool>> {
        if !self.undoable {
            return Vec::new();
        }
        vec![Arc::new(Self {
            changes: Some(ChangeLog::new(run)),
            ..self.clone()
        })]
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed: EditFileInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        if parsed.old_string.is_empty() {
            return Err(ToolError::InvalidInput(
                "old_string must not be empty; for full replacement use write_file".into(),
            ));
        }
        if parsed.old_string == parsed.new_string {
            return Err(ToolError::InvalidInput(
                "old_string and new_string are identical; nothing to change".into(),
            ));
        }

        // Existence + containment via the read-path resolver.
        let root = effective_workspace(&self.root, &ctx.workspace)?;
        let path = resolve_in_workspace(&root, &parsed.path)?;
        let _changing = lock_for_change(&path).await;
        let bytes = tokio::fs::read(&path)
            .await
            .map_err(|e| ToolError::Execution(format!("{}: {e}", parsed.path)))?;
        if !crate::fs_safety::looks_like_text(&bytes) {
            return Err(ToolError::Execution(format!(
                "{} is a binary file and cannot be edited with edit_file",
                parsed.path
            )));
        }
        let bytes = crate::host::current(self.host.as_ref(), &path, bytes).await?;
        let content = String::from_utf8_lossy(&bytes);

        let occurrences = content.matches(&parsed.old_string).count();
        if occurrences == 0 {
            return Err(ToolError::Execution(format!(
                "old_string not found in {}; read the file first and retry with exact text",
                parsed.path
            )));
        }
        let replace_all = parsed.replace_all.unwrap_or(false);
        if occurrences > 1 && !replace_all {
            return Err(ToolError::Execution(format!(
                "old_string occurs {occurrences} times in {}; set replace_all or provide a longer, unique old_string",
                parsed.path
            )));
        }

        let updated = if replace_all {
            content.replace(&parsed.old_string, &parsed.new_string)
        } else {
            content.replacen(&parsed.old_string, &parsed.new_string, 1)
        };
        let replacements = if replace_all { occurrences } else { 1 };

        // Raw byte length may differ from the lossy view for invalid UTF-8,
        // but files are pre-validated as text above, so lossy == original.
        let written = write_text(&root, &parsed.path, &updated, self.host.as_ref()).await?;
        if let Some(changes) = &self.changes {
            changes
                .record(&root, &parsed.path, Some(bytes.clone()), &written)
                .await;
        }

        Ok(ToolOutput {
            content: format!(
                "edited {}: {} replacement(s), file now {} bytes",
                parsed.path,
                replacements,
                updated.len()
            ),
            metadata: Some(serde_json::json!({
                "path": parsed.path,
                "replacements": replacements,
                "bytes": updated.len(),
            })),
        })
    }
}
