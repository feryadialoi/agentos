//! Path matching tool (glob) over the workspace tree.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use glob::{MatchOptions, Pattern};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use walkdir::WalkDir;

use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};

use crate::fs_safety::{SKIPPED_DIRS, canonical_workspace, effective_workspace};

const MAX_CANDIDATES: usize = 20_000;
const MAX_MATCHES: usize = 500;
const MAX_DEPTH: usize = 16;

/// Component matcher options: shell-like (`*` stays within a directory,
/// leading-dot files are not matched by default.
const MATCH_OPTIONS: MatchOptions = MatchOptions {
    case_sensitive: true,
    require_literal_separator: false,
    require_literal_leading_dot: true,
};

/// Pattern segments: ordinary components or `**` (devouring any number of
/// directories, including none).
#[derive(Debug)]
enum Segment {
    Component(Pattern),
    DeepStar,
}

fn parse_pattern(pattern: &str) -> Result<Vec<Segment>, ToolError> {
    let mut segments = Vec::new();
    for part in pattern.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Err(ToolError::InvalidInput(
                "glob patterns must stay inside the workspace".into(),
            ));
        }
        if part == "**" {
            segments.push(Segment::DeepStar);
        } else {
            segments.push(Segment::Component(Pattern::new(part).map_err(|e| {
                ToolError::InvalidInput(format!("invalid glob pattern: {e}"))
            })?));
        }
    }
    if segments.is_empty() {
        return Err(ToolError::InvalidInput("empty glob pattern".into()));
    }
    Ok(segments)
}

/// Recursive matcher over path components (shell-like semantics).
fn matches_components(components: &[&str], segments: &[Segment]) -> bool {
    match segments.first() {
        None => components.is_empty(),
        Some(Segment::DeepStar) => {
            for skip in 0..=components.len() {
                if matches_components(&components[skip..], &segments[1..]) {
                    return true;
                }
            }
            false
        }
        Some(Segment::Component(pattern)) => match components.first() {
            Some(component) => {
                pattern.matches_with(component, MATCH_OPTIONS)
                    && matches_components(&components[1..], &segments[1..])
            }
            None => false,
        },
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    title = "GlobInput",
    description = "Match workspace paths against a glob pattern"
)]
struct GlobInput {
    /// Shell-style pattern relative to the workspace root, e.g. `src/**/*.rs`.
    pattern: String,
}

/// Matches workspace file paths against a glob pattern.
pub struct GlobTool {
    root: Arc<PathBuf>,
    schema: Value,
}

impl GlobTool {
    /// Creates the tool rooted at `root` (canonicalized).
    pub fn new(root: &std::path::Path) -> Result<Self, ToolError> {
        Ok(Self {
            root: Arc::new(canonical_workspace(root)?),
            schema: serde_json::to_value(schemars::schema_for!(GlobInput))
                .unwrap_or_else(|_| Value::Object(Default::default())),
        })
    }
}

#[async_trait]
impl Tool for GlobTool {
    fn name(&self) -> &str {
        "glob"
    }

    fn description(&self) -> &str {
        "Find workspace files matching a glob pattern (supports **). Returns relative paths, most recently useful first."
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
        let parsed: GlobInput = serde_json::from_value(input.clone())
            .map_err(|e| ToolError::InvalidInput(e.to_string()))?;
        let segments = parse_pattern(&parsed.pattern)?;

        let root = Arc::new(effective_workspace(&self.root, &ctx.workspace)?);
        let (matches, truncated) = tokio::task::spawn_blocking(move || glob_walk(&root, &segments))
            .await
            .map_err(|e| ToolError::Execution(format!("glob task failed: {e}")))?
            .map_err(ToolError::from)?;

        let content = if matches.is_empty() {
            "(no matches)".to_owned()
        } else {
            matches.join("\n")
        };
        Ok(ToolOutput {
            content,
            metadata: Some(serde_json::json!({
                "count": matches.len(),
                "truncated": truncated,
                "pattern": parsed.pattern,
            })),
        })
    }
}

fn glob_walk(
    root: &std::path::Path,
    segments: &[Segment],
) -> Result<(Vec<String>, bool), std::io::Error> {
    let mut matches: Vec<String> = Vec::new();
    let mut truncated = false;
    let mut candidates = 0;

    for entry in WalkDir::new(root)
        .max_depth(MAX_DEPTH)
        .follow_links(false)
        .sort_by_file_name()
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
        candidates += 1;
        if candidates > MAX_CANDIDATES {
            truncated = true;
            break;
        }
        let rel = match entry.path().strip_prefix(root) {
            Ok(p) => p,
            Err(_) => continue,
        };
        let components: Vec<String> = rel
            .iter()
            .map(|c| c.to_string_lossy().into_owned())
            .collect();
        let views: Vec<&str> = components.iter().map(String::as_str).collect();
        if matches_components(&views, segments) {
            matches.push(rel.to_string_lossy().into_owned());
            if matches.len() >= MAX_MATCHES {
                truncated = true;
                break;
            }
        }
    }
    Ok((matches, truncated))
}
