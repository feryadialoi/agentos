//! File reading tool with workspace containment and binary detection.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::fs_safety::{canonical_workspace, resolve_in_workspace};
use crate::trunc::truncate_bytes;

const DEFAULT_MAX_BYTES: usize = 200 * 1024;
/// Read slightly past the cap so truncation can be detected in one read.
const READ_MARGIN: usize = 1;

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "ReadFileInput",
    description = "Read a file inside the workspace"
)]
struct ReadFileInput {
    /// Path relative to the workspace root (e.g. `src/main.rs`).
    path: String,
}

/// Reads a workspace file and returns its text content.
pub struct ReadFileTool {
    root: Arc<PathBuf>,
    schema: Value,
    max_bytes: usize,
}

impl ReadFileTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Self::with_limit(root, DEFAULT_MAX_BYTES)
    }

    /// Creates the tool with a custom output size cap.
    pub fn with_limit(root: &std::path::Path, max_bytes: usize) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(ReadFileInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
            max_bytes,
        })
    }
}

#[async_trait]
impl Tool for ReadFileTool {
    fn name(&self) -> &str {
        "read_file"
    }

    fn description(&self) -> &str {
        "Read the text content of a file inside the workspace. Returns an error for binary files."
    }

    fn input_schema(&self) -> &Value {
        &self.schema
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    async fn execute(&self, input: &Value, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed: ReadFileInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let path = resolve_in_workspace(&self.root, &parsed.path)?;

        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|e| ToolError::Execution(format!("{}: {e}", parsed.path)))?;
        if meta.is_dir() {
            return Err(ToolError::Execution(format!(
                "{} is a directory",
                parsed.path
            )));
        }

        let file = tokio::fs::File::open(&path)
            .await
            .map_err(|e| ToolError::Execution(format!("{}: {e}", parsed.path)))?;

        use tokio::io::AsyncReadExt;
        let mut buf = Vec::with_capacity(self.max_bytes.min(1 << 20));
        file.take((self.max_bytes + READ_MARGIN) as u64)
            .read_to_end(&mut buf)
            .await
            .map_err(|e| ToolError::Execution(format!("{}: {e}", parsed.path)))?;

        if buf.iter().take(8 * 1024).any(|&b| b == 0) {
            return Err(ToolError::Execution(format!(
                "{} is a binary file and cannot be displayed as text",
                parsed.path
            )));
        }

        let (text, truncated) = truncate_bytes(&buf, self.max_bytes);
        let mut metadata = serde_json::Map::new();
        metadata.insert("path".into(), Value::String(parsed.path.clone()));
        if truncated {
            metadata.insert("truncated".into(), Value::Bool(true));
        }
        Ok(ToolOutput {
            content: text,
            metadata: Some(Value::Object(metadata)),
        })
    }
}
