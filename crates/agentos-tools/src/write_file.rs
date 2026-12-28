//! File creation/replacement tool with atomic replacement.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use agentos_core::ids::RunId;
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::fs_safety::{
    canonical_workspace, effective_workspace, lock_for_change, looks_like_text, write_text,
};
use crate::host::HostFiles;
use crate::undo::ChangeLog;

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "WriteFileInput",
    description = "Create or overwrite a workspace file atomically"
)]
struct WriteFileInput {
    /// Path relative to the workspace root (created if missing).
    path: String,
    /// Full new text content of the file (UTF-8 only).
    content: String,
    /// Fail instead of replacing an existing file? Default: replace.
    #[serde(default)]
    allow_overwrite: Option<bool>,
    /// Create parent directories when missing? Default: yes.
    #[serde(default)]
    create_directories: Option<bool>,
}

/// Creates or replaces a text file inside the workspace.
#[derive(Clone)]
pub struct WriteFileTool {
    root: Arc<PathBuf>,
    schema: Value,
    max_bytes: usize,
    undoable: bool,
    /// The changes of the run this tool serves.
    changes: Option<ChangeLog>,
    host: Option<Arc<dyn HostFiles>>,
}

impl WriteFileTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Self::with_limit(root, 2 * 1024 * 1024)
    }

    /// Creates the tool with a size cap.
    pub fn with_limit(root: &std::path::Path, max_bytes: usize) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(WriteFileInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
            max_bytes,
            undoable: false,
            changes: None,
            host: None,
        })
    }

    /// Writes through `host`.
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
impl Tool for WriteFileTool {
    fn name(&self) -> &str {
        "write_file"
    }

    fn description(&self) -> &str {
        "Create a new file or atomically replace an existing text file inside the workspace."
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
        let parsed: WriteFileInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let bytes = parsed.content.as_bytes();
        if bytes.len() > self.max_bytes {
            return Err(ToolError::InvalidInput(format!(
                "content is {} bytes, exceeding the {} byte limit",
                bytes.len(),
                self.max_bytes
            )));
        }
        if !looks_like_text(bytes) {
            return Err(ToolError::InvalidInput(
                "write_file only supports text content; binary files must not be written with it"
                    .into(),
            ));
        }

        let allow_overwrite = parsed.allow_overwrite.unwrap_or(true);
        let normalized = crate::fs_safety::normalize_lexical(&parsed.path).ok_or_else(|| {
            ToolError::Execution(format!("path escapes workspace: {}", parsed.path))
        })?;
        if normalized.is_empty() {
            return Err(ToolError::InvalidInput("path must be a file".into()));
        }
        let root = effective_workspace(&self.root, &ctx.workspace)?;
        let target = root.join(normalized);
        // Not between the read and the write of an edit, which would then
        // put the old text back.
        let _changing = lock_for_change(&target).await;
        if !allow_overwrite && tokio::fs::try_exists(&target).await.unwrap_or(false) {
            return Err(ToolError::Execution(format!(
                "{} already exists and allow_overwrite is false",
                parsed.path
            )));
        }
        let _ = parsed.create_directories; // dirs are always created by atomic_write

        let before = match &self.changes {
            Some(_) => Some(tokio::fs::read(&target).await),
            None => None,
        };
        let written = write_text(&root, &parsed.path, &parsed.content, self.host.as_ref()).await?;
        if let (Some(changes), Some(before)) = (&self.changes, before) {
            match before {
                Ok(before) => {
                    let before = Some(before);
                    changes.record(&root, &parsed.path, before, &written).await;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    changes.record(&root, &parsed.path, None, &written).await;
                }
                // Recorded as new, undo would delete it.
                Err(error) => tracing::warn!(%error, "this change cannot be undone"),
            }
        }

        Ok(ToolOutput {
            content: format!("wrote {} bytes to {}", bytes.len(), parsed.path),
            metadata: Some(serde_json::json!({
                "path": parsed.path,
                "bytes": bytes.len(),
                "overwrote": allow_overwrite,
            })),
        })
    }
}
