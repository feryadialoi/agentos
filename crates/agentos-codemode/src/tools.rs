//! Model-facing Code Mode tools: lazy discovery plus the sandboxed runner.
//!
//! `mcp_discover` is read-only catalog surfacing; `mcp_execute` runs generated
//! JavaScript in the restricted runtime of `crate::runtime`. Neither exposes
//! more capability than the session's permission gate allows: the runner
//! re-checks every underlying MCP call, so a permissive `mcp_execute` grant
//! still cannot exceed the underlying tool policies (ADR 0027, ADR 0037).

use std::sync::Arc;
use std::time::Duration;

use agentos_core::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use serde_json::{Value, json};

use crate::gate::{GateRef, McpCapabilitySource, ToolSummary};
use crate::runtime::RuntimeLimits;
use crate::scripts::ScriptStore;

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
                    "description": "Optional keywords, best matches first; omit to list every tool."
                },
                "tool": {
                    "type": "string",
                    "description": "Exact tool id: returns that one tool's full description and input schema."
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

/// With the fields for scripts that are kept.
fn execute_schema_with_saved() -> &'static Value {
    static SCHEMA: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    SCHEMA.get_or_init(|| json!({
        "type": "object",
        "properties": {
            "code": {
                "type": "string",
                "description": "JavaScript source executed in the sandbox; the final `return` value becomes the result. Leave it out to run a saved script."
            },
            "saved": {
                "type": "string",
                "description": "Name of a saved script to run in the place of `code`."
            },
            "args": {
                "type": "object",
                "description": "What the script reads as the global `args`."
            },
            "about": {
                "type": "string",
                "description": "Always give it with `code`: what the script does, in 3 to 8 English words. The person reads this in place of the script, and a script that worked is kept under it."
            }
        },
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
    scripts: Option<ScriptStore>,
}

impl McpDiscoverTool {
    pub fn new(source: Arc<dyn McpCapabilitySource>) -> Self {
        Self { source }
    }

    /// Catalog lines for prompt-time summaries (no tool schemas leaked):
    /// keyword matches best first, or everything in id order. Descriptions
    /// are shortened so a server with dozens of tools still fits one reply.
    pub async fn catalog_lines(&self, query: Option<&str>) -> Vec<String> {
        let tools = self.source.list().await;
        let selected: Vec<&crate::gate::ToolSummary> = match query {
            Some(query) => crate::runtime::rank_tools(&tools, query),
            None => tools.iter().collect(),
        };
        selected
            .into_iter()
            .map(|t| format!("{}: {}", t.id, short_description(&t.description)))
            .collect()
    }

    /// The single-tool answer: full description and schema, or a pointer
    /// to the catalog.
    async fn describe_tool(&self, id: &str) -> Value {
        let tools = self.source.list().await;
        match tools.iter().find(|t| t.id == id) {
            Some(t) => json!({
                "id": t.id,
                "description": t.description,
                "inputSchema": t.input_schema,
            }),
            None => json!({
                "error": format!("unknown tool id `{id}`"),
                "closest": crate::runtime::close_matches(id, &tools),
            }),
        }
    }
}

/// Character cap per description in the listing; `tool` returns the rest.
const DISCOVER_DESCRIPTION_CHARS: usize = 160;
/// Byte budget for one listing. Past it the reply says how many entries
/// were left out and how to narrow, so the model is never handed a silently
/// cut catalog.
const DISCOVER_MAX_BYTES: usize = 48 * 1024;

/// First sentence or first line, capped at the listing's character budget.
fn short_description(description: &str) -> String {
    let first_line = description.lines().next().unwrap_or_default();
    // "e.g. " and "i.e. " end no sentence, and what follows is often what
    // shows how to use the tool.
    let short = ["e.g", "i.e", "etc"];
    let ends = |at: &usize| !short.iter().any(|s| first_line[..*at].ends_with(s));
    let sentence = first_line
        .match_indices(". ")
        .map(|(at, _)| at)
        .find(ends)
        .map_or(first_line, |end| &first_line[..=end]);
    let mut chars = sentence.chars();
    let head: String = chars.by_ref().take(DISCOVER_DESCRIPTION_CHARS).collect();
    if chars.next().is_some() {
        format!("{head}...")
    } else {
        head
    }
}

/// Byte budget for the tools named in the system prompt.
const PROMPT_MAX_BYTES: usize = 12 * 1024;

/// `query, limit?: number`: the arguments of a tool, optional ones marked.
/// Text is the usual type and goes without a name.
fn arguments_of(schema: &Value) -> String {
    let required = schema["required"].as_array();
    let is_required = |name: &str| required.is_some_and(|all| all.iter().any(|one| one == name));
    let all = schema["properties"].as_object().into_iter().flatten();
    let mut all: Vec<(bool, String)> = all
        .map(|(name, about)| {
            let needed = is_required(name);
            let mark = if needed { "" } else { "?" };
            let kind = match about["type"].as_str() {
                Some("string") | None => String::new(),
                Some(kind) => format!(": {kind}"),
            };
            (needed, format!("{name}{mark}{kind}"))
        })
        .collect();
    all.sort_by_key(|(needed, _)| !needed);
    let all: Vec<String> = all.into_iter().map(|(_, text)| text).collect();
    all.join(", ")
}

/// The connected tools for the system prompt, one per line, so that the model
/// needs no step to look them up. Empty when they do not fit: then
/// `mcp_discover` is the way to them.
pub fn catalog_note(tools: &[ToolSummary]) -> String {
    let mut lines: Vec<String> = tools
        .iter()
        .map(|t| {
            let (arguments, about) = (arguments_of(&t.input_schema), &t.description);
            format!("- {}({arguments}): {}\n", t.id, short_description(about))
        })
        .collect();
    lines.sort();
    let lines = lines.concat();
    if lines.is_empty() || lines.len() > PROMPT_MAX_BYTES {
        return String::new();
    }
    format!(
        "\nTheir tools now, with arguments (`?` is optional). Call them without looking them up \
         first; `mcp_discover` with `tool` shows a whole schema when a line is not enough:\n{lines}"
    )
}

impl McpExecuteTool {
    pub fn new(source: Arc<dyn McpCapabilitySource>, gate: GateRef, limits: RuntimeLimits) -> Self {
        Self {
            source,
            gate,
            limits,
            scripts: None,
        }
    }

    /// Lets the model keep scripts in `scripts` and run them again. Only for
    /// an agent that serves one person: what is kept counts for all.
    #[must_use]
    pub fn with_scripts(mut self, scripts: Option<ScriptStore>) -> Self {
        self.scripts = scripts;
        self
    }

    /// The script to run: the given one, or a saved one.
    fn code_of(&self, input: &Value) -> Result<String, ToolError> {
        let field = |name: &str| input.get(name).and_then(Value::as_str);
        match (field("code"), field("saved"), &self.scripts) {
            (Some(_), Some(_), Some(_)) => Err(ToolError::InvalidInput(
                "pass `code` or `saved`, not both".into(),
            )),
            (Some(code), _, _) => {
                let code = code.trim().strip_suffix(';').unwrap_or(code).trim();
                Ok(strip_markdown_fence(code).to_owned())
            }
            (None, Some(name), Some(scripts)) => scripts.load(name).map_err(ToolError::Execution),
            _ => Err(ToolError::InvalidInput(
                "missing required string field `code`".into(),
            )),
        }
    }
}

/// From so many calls on a script is worth keeping.
const WORTH_KEEPING: u64 = 3;

/// Whether a script worked and did enough to be kept.
fn is_worth_keeping(output: &ToolOutput) -> bool {
    let count = |name: &str| output.metadata.as_ref().and_then(|m| m[name].as_u64());
    count("mcp_calls") >= Some(WORTH_KEEPING)
        && count("permission_denials") == Some(0)
        // One that was cut to fit is no JSON any more, but it worked.
        && serde_json::from_str::<Value>(&output.content).map_or(true, |body| body["ok"] != false)
}

const RUNNER_GUIDE: &str = "Run a sandboxed JavaScript workflow over MCP tool calls. One call to this tool executes a whole workflow (sequential or concurrent) and returns one structured result. The sandbox exposes exactly these globals: `mcp` with `mcp.list()` (all tools incl. input schemas, can be large), `mcp.search({query, limit})` (best matches incl. schemas, default 20), `mcp.inspect(id)` (one tool, with inputSchema), `mcp.call(id, arguments)` (execute a tool; returns a promise of its output as a string, non-text content as a labelled placeholder), plus JSON, standard ES2023, and a `console.log` whose lines return in metadata. Always await calls. Start calls that do not need each other's results together: `await mcp.all({db: mcp.call(...), web: mcp.call(...)})` (or a list) returns the results under the same names, with `{failed, message}` in the place of a call that failed, so it needs no try/catch. Pass it as many calls as you like: 8 run at the same time and the others follow by themselves. Calls awaited one by one add up. Keep scripts short, because writing one takes longer than running it: no helpers for errors or batches, and no parsing of an answer whose form you have not seen. Return such answers as they are and read them. Write your script last: `(async){ ... }` semantics, top-level `await` and `return` as the final statement are both allowed. Failed calls throw an error with `.code`, `.server`, `.tool`, `.message`; catch them and continue. Codes: `tool_error` (the tool ran and reported an error), `needs_auth` (an operator must run /mcp login), `not_delivered` (never reached the server, safe to retry), `disconnected` and `timeout` (the server may have acted; check before repeating a call with side effects), `disabled` (turned off by an operator), `server_error`, `protocol`, `permission_denied`, `invalid_input`. Dropped connections reconnect by themselves on the next call. A tool under an `ask` rule pauses the script until a human answers, so a `permission_denied` means the policy or the human said no: report it instead of retrying. Neither filesystem, network, timers, processes, nor environment exist here; do not attempt them. Aggregate results yourself to keep the final `return` small.";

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
        "List MCP tools currently reachable in this session (across every connected server), optionally ranked by keywords (`query`). Each line is `id: short description`. Pass `tool` with an exact id for its full description and input schema, and use mcp_execute to call tools. `unavailable` names configured servers that are down and why. Cheap and read-only."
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
        if let Some(id) = input.get("tool").and_then(Value::as_str) {
            let body = self.describe_tool(id).await;
            return Ok(ToolOutput::text(body.to_string()));
        }
        let query = input.get("query").and_then(Value::as_str);
        let lines = self.catalog_lines(query).await;
        let total = lines.len();
        let mut used = 0usize;
        let listed: Vec<String> = lines
            .into_iter()
            .take_while(|line| {
                used += line.len();
                used <= DISCOVER_MAX_BYTES
            })
            .collect();
        let mut body = json!({ "tools": listed, "count": total });
        if listed.len() < total {
            body["omitted"] = json!(total - listed.len());
            body["hint"] =
                json!("listing cut to fit; pass `query` with keywords to see the omitted tools");
        }
        let unavailable: Vec<Value> = self
            .source
            .unavailable()
            .await
            .into_iter()
            .map(
                |down| json!({"server": down.server, "status": down.status, "detail": down.detail}),
            )
            .collect();
        if !unavailable.is_empty() {
            body["unavailable"] = Value::Array(unavailable);
        }
        Ok(ToolOutput::text(body.to_string()))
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
        match self.scripts {
            Some(_) => execute_schema_with_saved(),
            None => execute_schema(),
        }
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ExternalProcess
    }

    fn timeout(&self) -> Duration {
        // The runtime enforces the script's CPU budget and every host call
        // has its own limit. A parked call may wait on a human for as long
        // as the permission timeout allows, so this outer limit must not
        // preempt it; cancellation still ends the tool at once.
        agentos_core::tool::NO_TOOL_DEADLINE
    }

    async fn execute(&self, input: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let code = self.code_of(input)?;
        // JSON is JavaScript. On the first line, so that lines keep their
        // numbers in errors.
        let with_args = match input.get("args").filter(|_| self.scripts.is_some()) {
            Some(args) => format!("globalThis.args = {args}; {code}"),
            None => format!("globalThis.args = {{}}; {code}"),
        };
        let output = crate::runtime::execute(
            &with_args,
            self.source.clone(),
            self.gate.clone(),
            self.limits.clone(),
            ctx.clone(),
        )
        .await?;
        let about = input.get("about").and_then(Value::as_str);
        let about = about.filter(|_| input.get("code").is_some() && is_worth_keeping(&output));
        if let (Some(scripts), Some(about)) = (&self.scripts, about)
            && let Err(why) = scripts.save(about, &code)
        {
            tracing::debug!(why, "a script was not kept");
        }
        Ok(output)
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
    use crate::gate::{CallFailure, ToolSummary};

    /// A server the size of the one seen in production: 56 tools with long
    /// descriptions and bulky schemas.
    struct BigCatalog;

    #[async_trait::async_trait]
    impl McpCapabilitySource for BigCatalog {
        async fn list(&self) -> Vec<ToolSummary> {
            (0..56)
                .map(|i| ToolSummary {
                    id: format!("gate.tool_{i:02}"),
                    server: "gate".into(),
                    name: format!("tool_{i:02}"),
                    description: format!("Does thing number {i}. {}", "padding ".repeat(400)),
                    side_effect: SideEffect::ReadOnly,
                    input_schema: json!({"type": "object", "description": "x".repeat(4_000)}),
                })
                .collect()
        }
        async fn call(
            &self,
            _id: &str,
            _arguments: Value,
            _ctx: &ToolContext,
        ) -> Result<Value, CallFailure> {
            Ok(Value::Null)
        }
    }

    fn ctx() -> ToolContext {
        ToolContext {
            workspace: std::env::temp_dir(),
            cancellation: tokio_util::sync::CancellationToken::new(),
            approval: None,
            caller: None,
            owner: false,
        }
    }

    #[tokio::test]
    async fn a_large_catalog_is_listed_whole_and_one_schema_is_reachable() {
        let discover = McpDiscoverTool::new(Arc::new(BigCatalog));

        let all = discover.execute(&json!({}), &ctx()).await.unwrap();
        assert!(all.content.len() < 65_536, "{}", all.content.len());
        let parsed: Value = serde_json::from_str(&all.content).unwrap();
        assert_eq!(parsed["count"], 56);
        assert_eq!(parsed["tools"].as_array().unwrap().len(), 56);
        assert!(parsed.get("omitted").is_none(), "{parsed}");

        // Multi-word queries match per token, not as one substring.
        let some = discover
            .execute(&json!({"query": "gate tool_42"}), &ctx())
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&some.content).unwrap();
        assert!(
            parsed["tools"][0]
                .as_str()
                .unwrap()
                .starts_with("gate.tool_42:"),
            "{parsed}"
        );

        let one = discover
            .execute(&json!({"tool": "gate.tool_42"}), &ctx())
            .await
            .unwrap();
        let parsed: Value = serde_json::from_str(&one.content).unwrap();
        assert_eq!(parsed["inputSchema"]["type"], "object");
        assert!(parsed["description"].as_str().unwrap().contains("padding"));

        let missing = discover
            .execute(&json!({"tool": "gate.tool_99"}), &ctx())
            .await
            .unwrap();
        assert!(
            missing.content.contains("unknown tool id"),
            "{}",
            missing.content
        );
    }

    #[test]
    fn short_description_keeps_the_first_sentence_within_budget() {
        assert_eq!(short_description("One. Two."), "One.");
        assert_eq!(short_description("Line\nnext"), "Line");
        let long = "é".repeat(500);
        let short = short_description(&long);
        assert_eq!(short.chars().count(), DISCOVER_DESCRIPTION_CHARS + 3);
        assert!(short.ends_with("..."));
    }

    #[test]
    fn executor_deadline_never_preempts_a_day_long_permission_wait() {
        struct Empty;
        #[async_trait::async_trait]
        impl McpCapabilitySource for Empty {
            async fn list(&self) -> Vec<crate::gate::ToolSummary> {
                Vec::new()
            }
            async fn call(&self, _: &str, _: Value, _: &ToolContext) -> Result<Value, CallFailure> {
                Ok(Value::Null)
            }
        }
        let tool = McpExecuteTool::new(
            Arc::new(Empty),
            Arc::new(crate::gate::AllowAllGate),
            RuntimeLimits::default(),
        );
        assert!(tool.timeout() > Duration::from_secs(24 * 60 * 60));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_script_that_worked_runs_again_by_its_name() {
        let dir = tempfile::tempdir().unwrap();
        let tool = || {
            McpExecuteTool::new(
                Arc::new(BigCatalog),
                Arc::new(crate::gate::AllowAllGate),
                RuntimeLimits::default(),
            )
        };
        let keeps = tool().with_scripts(Some(ScriptStore::new(dir.path())));
        let ctx = ToolContext {
            workspace: dir.path().to_path_buf(),
            cancellation: Default::default(),
            approval: None,
            caller: None,
            owner: true,
        };
        let run = async |tool: &McpExecuteTool, input: Value| {
            let output = tool.execute(&input, &ctx).await?;
            Ok::<Value, ToolError>(serde_json::from_str(&output.content).unwrap())
        };
        let calls = "await mcp.all([1, 2, 3].map(() => mcp.call('gate.tool_00')));";
        let code = format!("{calls} return args.n * 2;");
        let first = json!({"code": code, "args": {"n": 4}, "about": "Double it"});
        assert_eq!(run(&keeps, first).await.unwrap()["data"], 8);
        let again = json!({"saved": "double-it", "args": {"n": 5}});
        assert_eq!(run(&keeps, again.clone()).await.unwrap()["data"], 10);
        let both = json!({"saved": "double-it", "code": code});
        assert!(run(&keeps, both).await.is_err());

        // One that failed, or that did almost nothing, is not kept.
        for code in [format!("{calls} throw new Error('no')"), "return 1".into()] {
            let _ = run(&keeps, json!({"code": code, "about": "Other"})).await;
        }
        assert!(run(&keeps, json!({"saved": "other"})).await.is_err());

        // Without a folder there is nothing to run by name.
        assert!(run(&tool(), again).await.is_err());
        assert!(tool().input_schema()["properties"].get("saved").is_none());
    }

    #[tokio::test]
    async fn a_few_tools_are_named_with_their_arguments_and_many_are_not() {
        let mut one = BigCatalog.list().await.remove(0);
        one.input_schema = json!({"properties": {
            "at": {"type": "string"}, "limit": {"type": "integer"}, "query": {"type": "string"}
        }, "required": ["query"]});
        one.description = "Finds things. More text.".into();
        let note = catalog_note(&[one]);
        assert!(note.ends_with("- gate.tool_00(query, at?, limit?: integer): Finds things.\n"));

        assert_eq!(catalog_note(&[]), "", "nothing to name");
        let mut many = BigCatalog.list().await;
        for tool in &mut many {
            tool.description = "x".repeat(400);
        }
        many.extend(many.clone());
        assert_eq!(catalog_note(&many), "", "too long for the prompt");
    }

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
