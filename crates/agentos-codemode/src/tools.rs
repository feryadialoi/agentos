//! Model-facing Code Mode tools: lazy discovery plus the sandboxed runner.
//!
//! `mcp_discover` is read-only catalog surfacing; `mcp_execute` runs generated
//! JavaScript in the restricted runtime of `crate::runtime`. Neither exposes
//! more capability than the session's permission gate allows: the runner
//! re-checks every underlying MCP call, so a permissive `mcp_execute` grant
//! still cannot exceed the underlying tool policies (ADR 0027).

use std::sync::Arc;
use std::time::Duration;

use agentos_core::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use serde_json::{Value, json};

use crate::gate::{GateRef, McpCapabilitySource};
use crate::runtime::RuntimeLimits;

pub const DISCOVER_TOOL_NAME: &str = "mcp_discover";
pub const EXECUTE_TOOL_NAME: &str = "mcp_execute";

fn discover_schema() -> &'static Value {
    static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| {
        json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Optional keyword filter; omit to list every tool."
                }
            },
            "$schema": "https://json-schema.org/draft/2020-12/schema"
        })
    })
}

fn execute_schema() -> &'static Value {
    static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| json!({
        "type": "object",
        "properties": {
            "code": {
                "type": "string",
                "description": "JavaScript source executed in the sandbox; the final `return` value becomes the result."
            }
        },
        "required": ["code"],
        "$schema": "https://json-schema.org/draft/2020-12/schema"
    }))
}

/// Read-only tool listing available MCP tools (optionally keyword-filtered).
/// This is the lazy-discovery entry point; there is no prompt-time expansion.
pub struct McpDiscoverTool {
    source: Arc<dyn McpCapabilitySource>,
}

/// The sandboxed JavaScript runner. Every underlying MCP call is
/// permission-checked inside the runtime bridge; this tool's own classification
/// is deliberately `ExternalProcess` because MCP servers are external
/// processes and/or network services.
pub struct McpExecuteTool {
    source: Arc<dyn McpCapabilitySource>,
    gate: GateRef,
    limits: RuntimeLimits,
}

impl McpDiscoverTool {
    pub fn new(source: Arc<dyn McpCapabilitySource>) -> Self {
        Self { source }
    }

    /// Catalog lines for prompt-time summaries (no tool schemas leaked).
    pub async fn catalog_lines(&self, query: Option<&str>) -> Vec<String> {
        let mut tools = self.source.list().await;
        if let Some(query) = query {
            let needle = query.to_lowercase();
            tools.retain(|t| {
                format!("{} {} {}", t.id, t.name, t.description)
                    .to_lowercase()
                    .contains(&needle)
            });
        }
        tools
            .into_iter()
            .map(|t| format!("{} — {}", t.id, t.description))
            .collect()
    }
}

impl McpExecuteTool {
    pub fn new(source: Arc<dyn McpCapabilitySource>, gate: GateRef, limits: RuntimeLimits) -> Self {
        Self {
            source,
            gate,
            limits,
        }
    }
}

const RUNNER_GUIDE: &str = "Run a sandboxed JavaScript workflow over MCP tool calls. One call to this tool executes a whole workflow (sequential or concurrent) and returns one structured result. The sandbox exposes exactly these globals: `mcp` with `mcp.list()` (all tools incl. input schemas), `mcp.search({query})` (relevant subset), `mcp.inspect(id)` (one tool, with inputSchema), `mcp.call(id, arguments)` (execute a tool), plus JSON, standard ES2023, and a `console.log` whose lines return in metadata. Write your script last: `(async){ ... }` semantics — top-level `await` and `return` as the final statement are both allowed. Attempt tool errors materialize as thrown errors with `.code` (`permission_denied`, `invalid_input`, `mcp_call_failed`); catch them and continue. Neither filesystem, network, timers, processes, nor environment exist here; do not attempt them. Aggregate results yourself to keep the final `return` small.";

/// Tool ids a script declares in `mcp.call("id", …)` literals, in
/// first-use order, deduplicated. Dynamic inputs are invisible here by
/// design: this feeds the *operator's* approval card, so it reports what
/// the operator can see, not everything the sandbox could reach.
pub fn declared_tool_ids(script: &str) -> Vec<String> {
    const CALL_MARKER: &str = "mcp.call(";
    let mut declared = Vec::new();
    let mut tail = script;
    while let Some(offset) = tail.find(CALL_MARKER) {
        tail = &tail[offset + CALL_MARKER.len()..];
        let first_argument = tail.trim_start();
        let (quote, quoted) = match first_argument.chars().next() {
            Some(quote @ ('"' | '\'')) => (quote, &first_argument[1..]),
            _ => continue,
        };
        if let Some(end) = quoted.find(quote) {
            let id = &quoted[..end];
            if !id.is_empty() && !declared.iter().any(|seen| seen == id) {
                declared.push(id.to_owned());
            }
        }
    }
    declared
}

#[async_trait::async_trait]
impl Tool for McpDiscoverTool {
    fn name(&self) -> &str {
        DISCOVER_TOOL_NAME
    }

    fn description(&self) -> &str {
        "List MCP tools currently reachable in this session (across every connected server), optionally filtered by keyword. Each entry covers `id`, human description, and side-effect class; use mcp_execute to inspect schemas or call tools. Cheap and read-only."
    }

    fn input_schema(&self) -> &Value {
        discover_schema()
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(30)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if ctx.cancellation.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let query = input.get("query").and_then(Value::as_str);
        let lines = self.catalog_lines(query).await;
        let body = json!({ "tools": lines, "count": lines.len() });
        Ok(ToolOutput::text(
            serde_json::to_string(&body).unwrap_or_else(|_| "{}".into()),
        ))
    }
}

#[async_trait::async_trait]
impl Tool for McpExecuteTool {
    fn name(&self) -> &str {
        EXECUTE_TOOL_NAME
    }

    fn description(&self) -> &str {
        RUNNER_GUIDE
    }

    fn input_schema(&self) -> &Value {
        execute_schema()
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ExternalProcess
    }

    fn timeout(&self) -> Duration {
        Duration::from_millis(self.limits.timeout_ms + 5_000)
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let code = input
            .get("code")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidInput("missing required string field `code`".into()))?
            .to_owned();
        let code = code.trim().strip_suffix(';').unwrap_or(&code).trim();
        let code = strip_markdown_fence(code);
        crate::runtime::execute(
            code,
            self.source.clone(),
            self.gate.clone(),
            self.limits.clone(),
            ctx.clone(),
        )
        .await
    }
}

/// Raw ```-fence tolerance: some models wrap code in markdown fences.
pub fn strip_markdown_fence(code: &str) -> &str {
    let code = code.trim();
    if let Some(stripped) = code.strip_prefix("```") {
        let stripped = stripped.trim_start_matches(|c: char| c.is_ascii_alphanumeric());
        let stripped = stripped.strip_prefix('\n').unwrap_or(stripped);
        return stripped
            .strip_suffix("```")
            .map(str::trim_end)
            .unwrap_or(stripped)
            .trim();
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fences_are_stripped() {
        assert_eq!(strip_markdown_fence("```js\nreturn 1;\n```"), "return 1;");
        assert_eq!(strip_markdown_fence("return 1;"), "return 1;");
    }

    #[test]
    fn declared_ids_report_first_use_order_without_duplicates() {
        let script = r#"const a = await mcp.call("gateos.jev__jev_health", {});
                      const b = await mcp.call('gateos.jev__tool_list', {});
                      await mcp.call("gateos.jev__jev_health", {});
                      const dynamic = mcp.call(id);"#;
        assert_eq!(
            declared_tool_ids(script),
            vec!["gateos.jev__jev_health", "gateos.jev__tool_list"]
        );
    }

    #[test]
    fn scripts_without_literal_calls_declare_nothing() {
        assert!(declared_tool_ids("const w = mcp.wait();\nreturn mcp.search(q);").is_empty());
        assert!(declared_tool_ids("").is_empty());
    }
}
