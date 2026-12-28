//! Phase 4 acceptance: an external MCP tool participates in the full
//! model→tool→model loop under the same permission engine as built-ins.

use std::sync::Arc;

use agentos::policies::MapPolicy;
use agentos::prelude::*;
use agentos::session::SessionStore;
use agentos::{Agent, AgentEvent};
use agentos_core::message::ContentBlock;
use agentos_mcp::client::McpServerConfig;
use futures::StreamExt as _;

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
    std::fs::write(root.join("README.md"), "acceptance ws").expect("write");
    (dir, root)
}

async fn connect(
    server_name: &str,
) -> (Arc<agentos_mcp::Client>, agentos_mcp::tool::McpToolAdapter) {
    let config = McpServerConfig {
        name: server_name.to_owned(),
        command: env!("CARGO_BIN_EXE_fake-mcp-server").into(),
        args: vec![],
        env: Default::default(),
        folder: None,
    };
    let (client, descriptors) = agentos_mcp::Client::connect(&config)
        .await
        .expect("connect fake server");
    let adapter = agentos_mcp::tool::McpToolAdapter::from_descriptor(
        client.clone(),
        descriptors.first().expect("descriptor"),
    )
    .expect("adapter");
    (client, adapter)
}

/// Positive path: the MCP echo tool executes inside the loop under an
/// explicit operator allow, its result reaches the model, and the run
/// persists to the session.
#[tokio::test]
async fn mcp_tool_executes_in_full_loop_under_permissions() -> Result<(), Box<dyn std::error::Error>>
{
    let (_dir, root) = workspace();
    let (_client, adapter) = connect("loop").await;
    let tool_name = adapter.qualified_name().to_owned();
    let store = Arc::new(
        agentos::session::sqlite::SqliteSessionStore::open(
            &root.join(".agentos").join("sessions.sqlite3"),
        )
        .await?,
    );

    let mock = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            tool_name.clone(),
            serde_json::json!({"text": "through-permissions"}),
        )]),
        MockTurn::Text("echo result received".to_owned()),
    ]));
    let provider: Arc<dyn Provider> = mock.clone();

    // Allow only MCP tools explicitly; every MCP tool is classified as an
    // external process, so the DenyAll base keeps everything else closed —
    // mirroring an operator allowlist entry.
    let policy = Arc::new(MapPolicy::new(
        [(tool_name.clone(), Decision::Allow)].into(),
        Arc::new(agentos::policies::DenyAll),
    ));

    let agent = Agent::builder()
        .name("mcp-loop")
        .workspace(&root)
        .model("mock/mcp")
        .with_default_tools()
        .with_tool(Arc::new(adapter))
        .with_provider(provider)
        .with_policy(policy)
        .with_session_store(store.clone() as Arc<dyn SessionStore>)
        .build()?;

    let result = agent.run("call the echo tool").await?;
    assert_eq!(result.text(), "echo result received");

    let messages = store
        .load_messages(result.session_id.expect("session id"))
        .await?;
    // user + assistant(tool_use) + tool result + assistant text.
    assert_eq!(messages.len(), 4);
    let echoed_back = messages.iter().any(|m| {
        m.content.iter().any(
            |block| matches!(block, ContentBlock::ToolResult { content, .. } if content.contains("through-permissions")),
        )
    });
    assert!(echoed_back, "mcp tool result must reach the model");

    Ok(())
}

/// Denial path: an unattended agent with a DenyAll default never executes
/// the MCP tool; the denial surfaces to the model and the run continues.
#[tokio::test]
async fn mcp_tool_denied_never_executes() -> Result<(), Box<dyn std::error::Error>> {
    let (_dir, root) = workspace();
    let (_client, adapter) = connect("whodeny").await;
    let tool_name = adapter.qualified_name().to_owned();

    let mock = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            tool_name.clone(),
            serde_json::json!({"text": "should-not-run"}),
        )]),
        MockTurn::Text("noted the denial".to_owned()),
    ]));
    let provider: Arc<dyn Provider> = mock.clone();

    let agent = Agent::builder()
        .name("mcp-deny")
        .workspace(&root)
        .model("mock/mcp")
        .with_default_tools()
        .with_tool(Arc::new(adapter))
        .with_provider(provider)
        .with_policy(Arc::new(agentos::policies::DenyAll))
        .build()?;

    let mut stream = agent.stream("try it").await?;
    let mut executed = false;
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::ToolExecutionStarted { tool, .. } if tool == tool_name => {
                executed = true;
            }
            AgentEvent::RunFailed { error, .. } => panic!("run failed: {error}"),
            _ => {}
        }
    }
    let result = stream.result().await?;
    assert_eq!(result.tool_calls, 1);
    assert_eq!(result.text(), "noted the denial");
    assert!(!executed, "denied MCP tool must never execute");

    Ok(())
}
