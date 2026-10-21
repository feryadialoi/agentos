//! Minimal AgentOS example.
//!
//! With `ANTHROPIC_API_KEY` set the agent queries the real model; otherwise
//! it runs against the deterministic mock provider so the example works
//! offline.

use agentos::policies::{Decision, MapPolicy, SideEffectPolicy};
use agentos::prelude::*;
use std::collections::HashMap;
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let has_key = std::env::var("ANTHROPIC_API_KEY")
        .map(|v| !v.is_empty())
        .unwrap_or(false);

    let prompt = "List the files in this repository and describe its purpose.";
    let _ = prompt;

    if !has_key {
        eprintln!("note: ANTHROPIC_API_KEY not set; running against the mock provider");
        let agent = Agent::builder()
            .name("example-agent")
            .workspace(".")
            .model("mock/example-model")
            .with_default_tools()
            .with_mock_provider(vec![agentos::prelude::MockTurn::Text(
                "This offline response is produced by the mock provider. \
                 Set ANTHROPIC_API_KEY to run the real model."
                    .into(),
            )])
            .auto_approve_all()
            .build()?;

        let result = agent.run("Say something.").await?;
        println!("{}", result.text());
        return Ok(());
    }

    // Read-only tools run freely; shell requires approval via the terminal.
    let shell_ask = {
        let mut overrides = HashMap::new();
        overrides.insert("shell".to_owned(), Decision::Ask);
        Arc::new(MapPolicy::new(overrides, Arc::new(SideEffectPolicy)))
    };

    let agent = Agent::builder()
        .name("example-agent")
        .model("anthropic/claude-sonnet-4-5")
        .workspace(".")
        .with_default_tools()
        .with_policy(shell_ask)
        .build()?;

    // Streaming: dropping the stream cancels the run.
    let mut stream = agent
        .stream("List the files in this repository and describe its purpose.")
        .await?;

    use futures::StreamExt as _;
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::ModelResponseChunk { text } => print!("{text}"),
            AgentEvent::ToolCallRequested { call } => {
                println!("[tool: {}]", call.tool);
            }
            AgentEvent::RunCompleted { usage, .. } => {
                println!("\n[{} tokens]", usage.total());
            }
            AgentEvent::RunFailed { error, .. } => {
                anyhow::bail!("agent run failed: {error}");
            }
            _ => {}
        }
    }

    let result = stream.result().await?;
    let _ = result;
    Ok(())
}
