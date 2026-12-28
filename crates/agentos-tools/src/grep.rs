//! Content search tool (grep) over the workspace tree.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use regex::RegexBuilder;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use walkdir::WalkDir;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::fs_safety::{
    SKIPPED_DIRS, canonical_workspace, effective_workspace, is_protected_path, resolve_in_workspace,
};

const MAX_FILE_BYTES: u64 = 1024 * 1024;
const DEFAULT_MAX_MATCHES: usize = 50;
const MAX_MAX_MATCHES: usize = 500;
const MAX_DEPTH: usize = 12;

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(title = "GrepInput", description = "Search file contents with a regex")]
struct GrepInput {
    /// Rust regex pattern to search for.
    pattern: String,
    /// Optional subdirectory to search from, relative to the root.
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    ignore_case: Option<bool>,
    /// Maximum matched lines reported (default 50, hard cap 500).
    #[serde(default)]
    max_matches: Option<u32>,
}

/// Regex content search across text files in the workspace.
pub struct GrepTool {
    root: Arc<PathBuf>,
    schema: Value,
}

impl GrepTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(GrepInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        })
    }
}

#[async_trait]
impl Tool for GrepTool {
    fn name(&self) -> &str {
        "grep"
    }

    fn description(&self) -> &str {
        "Search file contents with a regular expression. Returns 'path:line: text' for each matched line, skipping binary files and build artifacts."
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
        let parsed: GrepInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let max_matches = parsed
            .max_matches
            .unwrap_or(DEFAULT_MAX_MATCHES as u32)
            .clamp(1, MAX_MAX_MATCHES as u32) as usize;
        let regex = RegexBuilder::new(&parsed.pattern)
            .case_insensitive(parsed.ignore_case.unwrap_or(false))
            .build()
            .map_err(|e| ToolError::InvalidInput(format!("invalid pattern: {e}")))?;

        let root = Arc::new(effective_workspace(&self.root, &ctx.workspace)?);
        let base = match parsed.path.as_deref().filter(|p| !p.is_empty()) {
            Some(sub) => resolve_in_workspace(&root, sub)?,
            None => (*root).clone(),
        };

        // Blocking directory traversal + file reads run off the async core.
        let walk_span = tracing::trace_span!("grep", base = %base.display());
        let collected = tokio::task::spawn_blocking(move || {
            let _guard = walk_span.enter();
            grep_walk(&base, &root, &regex, max_matches)
        })
        .await
        .map_err(|e| ToolError::Execution(format!("grep task failed: {e}")))?
        .map_err(ToolError::from)?;

        let (lines, files_searched, truncated) = collected;
        if lines.is_empty() {
            return Ok(ToolOutput {
                content: "(no matches)".into(),
                metadata: Some(serde_json::json!({
                    "files_searched": files_searched,
                    "truncated": truncated,
                })),
            });
        }
        Ok(ToolOutput {
            content: lines.join("\n"),
            metadata: Some(serde_json::json!({
                "files_searched": files_searched,
                "truncated": truncated,
            })),
        })
    }
}

type GrepResult = (Vec<String>, usize, bool);

fn grep_walk(
    base: &std::path::Path,
    root: &std::path::Path,
    regex: &regex::Regex,
    max_matches: usize,
) -> Result<GrepResult, std::io::Error> {
    let mut matched_lines: Vec<String> = Vec::new();
    let mut files_searched: usize = 0;
    let mut truncated = false;

    for entry in WalkDir::new(base)
        .max_depth(MAX_DEPTH)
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
        if !entry.file_type().is_file() || is_protected_path(entry.path()) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if meta.len() > MAX_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        if bytes.contains(&0) {
            continue; // binary
        }
        files_searched += 1;

        let rel = entry
            .path()
            .strip_prefix(root)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| entry.path().to_string_lossy().into_owned());

        for (index, line) in bytes.split(|b| *b == b'\n').enumerate() {
            if matched_lines.len() >= max_matches {
                truncated = true;
                break;
            }
            let text = String::from_utf8_lossy(line);
            if regex.is_match(&text) {
                let shown: String = text.trim_end_matches(['\r']).chars().take(200).collect();
                matched_lines.push(format!("{rel}:{}: {shown}", index + 1));
            }
        }
        if truncated {
            break;
        }
    }
    Ok((matched_lines, files_searched, truncated))
}
