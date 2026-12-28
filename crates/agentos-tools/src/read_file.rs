//! File reading tool with workspace containment, binary detection, and
//! optional unchanged-read elision (v0.7).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::fs_safety::{canonical_workspace, effective_workspace, resolve_in_workspace};
use crate::host::HostFiles;
use crate::trunc::truncate_bytes;

const DEFAULT_MAX_BYTES: usize = 200 * 1024;
/// Read slightly past the cap so truncation can be detected in one read.
const READ_MARGIN: usize = 1;
/// Upper bound on ledgered files so a long-lived tool cannot grow without
/// bound. Paths beyond the cap simply never elide.
const LEDGER_MAX_ENTRIES: usize = 256;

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
///
/// With `elide_unchanged` enabled, a re-read whose content is byte-identical
/// to an earlier, untruncated read of the same path in this run returns a
/// short note instead of duplicating content the model already holds.
/// The comparison is exact (full byte read-back), not mtime-based, so a
/// changed file is always returned in full.
pub struct ReadFileTool {
    root: Arc<PathBuf>,
    schema: Value,
    max_bytes: usize,
    /// Returns an "unchanged" note for byte-identical re-reads (v0.7,
    /// default off). Ledger state is per tool instance, which the builder
    /// creates once per run.
    elide_unchanged: bool,
    /// Workspace-relative path → exact bytes of the last untruncated read.
    ledger: Mutex<HashMap<PathBuf, Arc<Vec<u8>>>>,
    host: Option<Arc<dyn HostFiles>>,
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
            elide_unchanged: false,
            ledger: Mutex::new(HashMap::new()),
            host: None,
        })
    }

    /// Reads through `host` where it has the file.
    pub fn with_host(mut self, host: Option<Arc<dyn HostFiles>>) -> Self {
        self.host = host;
        self
    }

    /// Enables unchanged-read elision (default off).
    pub fn with_elide_unchanged(mut self, enabled: bool) -> Self {
        self.elide_unchanged = enabled;
        self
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

    fn repeatable(&self) -> bool {
        true
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let parsed: ReadFileInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let root = effective_workspace(&self.root, &ctx.workspace)?;
        let path = resolve_in_workspace(&root, &parsed.path)?;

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

        let buf = crate::host::current(self.host.as_ref(), &path, buf).await?;
        let (text, truncated) = truncate_bytes(&buf, self.max_bytes);
        if self.elide_unchanged && !truncated {
            let raw = Arc::new(buf);
            let key = PathBuf::from(&parsed.path);
            let ledger = &mut self.ledger.lock().expect("read-ledger mutex");
            match ledger.get(&key) {
                Some(previous) if *previous == raw => {
                    return Ok(Self::elided_output(&parsed.path, raw.len()));
                }
                _ => {
                    if ledger.len() < LEDGER_MAX_ENTRIES {
                        ledger.insert(key, raw);
                    }
                }
            }
        }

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

impl ReadFileTool {
    /// Short replacement for a byte-identical re-read: the earlier read of
    /// this file (same exact bytes) is already present in the conversation,
    /// so the full content would be pure duplication.
    fn elided_output(path: &str, bytes: usize) -> ToolOutput {
        let mut metadata = serde_json::Map::new();
        metadata.insert("path".into(), Value::String(path.to_owned()));
        metadata.insert("elided_unchanged".into(), Value::Bool(true));
        ToolOutput {
            content: format!(
                "[file unchanged: {path} is byte-identical to an earlier read in \
                 this session ({bytes} bytes); that content is already in this \
                 conversation — re-read it there rather than reissueing a read \
                 if only a reload was meant.]"
            ),
            metadata: Some(Value::Object(metadata)),
        }
    }
}
