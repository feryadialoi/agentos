//! AgentOS example: a custom tool registered through the SDK.
//!
//! Demonstrates the extensibility surface an external Rust application
//! gets: implement `Tool`, register it with the builder, override its
//! permission decision, and stream the run.

use std::collections::HashMap;
use std::sync::Arc;

use agentos::policies::{Decision, MapPolicy, SideEffectPolicy};
use agentos::prelude::*;

/// Query the current system time — a custom read-only tool an application
/// might expose to the agent.
struct ClockTool;

#[async_trait::async_trait]
impl Tool for ClockTool {
    fn name(&self) -> &str {
        "clock"
    }

    fn description(&self) -> &str {
        "Returns the current UTC time in ISO-8601-ish form."
    }

    fn input_schema(&self) -> &serde_json::Value {
        static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| serde_json::json!({"type": "object"}))
    }

    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }

    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let elapsed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        Ok(ToolOutput::text(format!(
            "unix-time: {}",
            elapsed.as_secs()
        )))
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Shell is denied outright for this demo agent; read-only tools run
    // freely; everything else (write/edit/git_commit) would ask.
    let shell_denied: HashMap<String, Decision> = [("shell".to_owned(), Decision::Deny)].into();
    let policy = Arc::new(MapPolicy::new(shell_denied, Arc::new(SideEffectPolicy)));

    let has_key = std::env::var("ANTHROPIC_API_KEY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);

    let builder = Agent::builder()
        .name("custom-tool-demo")
        .workspace(".")
        .with_default_tools()
        // Custom tool:
        .with_tool(Arc::new(ClockTool))
        // Permission assembly: per-tool overrides over the side-effect base.
        .with_policy(policy);

    let agent = if has_key {
        builder.model("anthropic/claude-sonnet-4-5").build()?
    } else {
        eprintln!("note: ANTHROPIC_API_KEY not set; using the mock provider");
        builder
            .model("mock/demo")
            .auto_approve_all()
            .with_mock_provider(vec![
                agentos::MockTurn::ToolUses(vec![
                    ("clock".into(), serde_json::json!({})),
                    ("list_files".into(), serde_json::json!({"depth": 1})),
                ]),
                agentos::MockTurn::Text(
                    "Mocked summary. Real runs read files; the clock value comes from ClockTool."
                        .to_owned(),
                ),
            ])
            .build()?
    };
    let _ = &agent;

    println!(
        "agent '{}' ({}); tools: {:?}",
        agent.name(),
        agent.model(),
        agent
            .tool_definitions()
            .iter()
            .map(|t| t.name.as_str())
            .collect::<Vec<_>>()
    );

    let mut stream = agent
        .stream("What time is it, and what files are in the workspace?")
        .await?;

    while let Some(event) = futures::StreamExt::next(&mut stream).await {
        match event {
            AgentEvent::ModelResponseChunk { text } => print!("{text}"),
            AgentEvent::ToolCallRequested { call, .. } => println!("[tool: {}]", call.tool),
            AgentEvent::RunFailed { error, .. } => anyhow::bail!("run failed: {error}"),
            AgentEvent::RunCancelled { .. } => println!("[cancelled]"),
            _ => {}
        }
    }
    let result = stream.result().await?;
    println!(
        "\n[{} turns, {} tokens]",
        result.turns,
        result.usage.total()
    );
    Ok(())
}
