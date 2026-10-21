//! Integration tests for the MCP stdio client against the in-tree fake
//! server.

use std::sync::Arc;

use agentos_core::tool::{Tool, ToolContext, ToolError};
use agentos_mcp::client::McpServerConfig;
use agentos_mcp::{Client, McpToolAdapter};
use tokio_util::sync::CancellationToken;

async fn connect_prefix(prefix: &str) -> (Arc<Client>, Vec<McpToolAdapter>) {
    let config = McpServerConfig {
        name: format!("fake_{prefix}"),
        command: env!("CARGO_BIN_EXE_fake-mcp-server").into(),
        args: vec![],
        env: Default::default(),
    };
    let (client, descriptors) = Client::connect(&config)
        .await
        .expect("connect + list tools");
    let adapters = descriptors
        .iter()
        .map(|d| McpToolAdapter::from_descriptor(client.clone(), d).expect("adapter"))
        .collect();
    (client, adapters)
}

fn ctx() -> ToolContext {
    ToolContext {
        workspace: std::path::PathBuf::default(),
        cancellation: CancellationToken::new(),
    }
}

#[tokio::test]
async fn discovers_tools_and_calls_them() {
    let (_handle, adapters) = connect_prefix("1").await;
    assert_eq!(adapters.len(), 1);
    let echo = &adapters[0];
    assert_eq!(
        echo.name(),
        "mcp_fake_1_echo",
        "qualified name exposes uniquely"
    );
    assert_eq!(echo.qualified_name(), "mcp_fake_1_echo");
    assert_eq!(
        echo.side_effect(),
        agentos_core::tool::SideEffect::ExternalProcess
    );

    let out = echo
        .execute(&serde_json::json!({"text": "hello mcp"}), &ctx())
        .await
        .expect("call");
    assert_eq!(out.content, "echo: hello mcp");
    assert!(out.metadata.is_some());
}

#[tokio::test]
async fn schema_validation_and_error_path() {
    use agentos_tools::registry::validate_arguments;

    let (_handle, adapters) = connect_prefix("2").await;
    let echo = &adapters[0];

    // Schema validation (the executor runs this before execute()) requires
    // `text`.
    let err = validate_arguments(echo.input_schema(), &serde_json::json!({}))
        .expect_err("missing argument");
    assert!(matches!(err, ToolError::InvalidInput(_)));
    validate_arguments(echo.input_schema(), &serde_json::json!({"text": "x"}))
        .expect("valid around the schema");

    // Unknown tool name → server error → Execution error (never silent).
    let (client, _) = connect_prefix("3").await;
    let unknown = agentos_mcp::tool::McpToolAdapter::from_descriptor(
        client,
        &serde_json::json!({
            "name": "nope",
            "description": "missing tool",
            "inputSchema": {"type": "object"},
        }),
    )
    .expect("adapter");
    let err = unknown
        .execute(&serde_json::json!({}), &ctx())
        .await
        .expect_err("server reports unknown tool");
    assert!(matches!(err, ToolError::Execution(_)));
}

#[tokio::test]
async fn tool_error_results_surface_as_errors() {
    let (_handle, adapters) = connect_prefix("boom").await;
    let echo = &adapters[0];
    let err = echo
        .execute(&serde_json::json!({"text": "boom"}), &ctx())
        .await
        .expect_err("isError must fail the call");
    assert!(matches!(err, ToolError::Execution(ref m) if m.contains("reported error")));
}

#[tokio::test]
async fn adapters_register_with_qualified_names() {
    let (_handle, adapters) = connect_prefix("reg").await;
    let mut registry = agentos_tools::ToolRegistry::new();
    for adapter in &adapters {
        registry
            .register(Arc::new(adapter.clone()))
            .expect("register with qualified name");
    }
    assert_eq!(registry.names(), vec!["mcp_fake_reg_echo".to_owned()]);
    // Definitions carry the qualified name so the model calls back the
    // same string.
    assert_eq!(registry.definitions()[0].name, "mcp_fake_reg_echo");
}
