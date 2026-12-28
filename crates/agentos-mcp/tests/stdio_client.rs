//! Integration tests for the MCP stdio client against the in-tree fake
//! server.

use std::sync::Arc;

use agentos_core::tool::{Tool, ToolContext, ToolError};
use agentos_mcp::client::McpServerConfig;
use agentos_mcp::{Client, McpError, McpToolAdapter};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

async fn connect_prefix(prefix: &str) -> (Arc<Client>, Vec<McpToolAdapter>) {
    let config = McpServerConfig {
        name: format!("fake_{prefix}"),
        command: env!("CARGO_BIN_EXE_fake-mcp-server").into(),
        args: vec![],
        env: Default::default(),
        folder: None,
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
        approval: None,
        caller: None,
        owner: false,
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

fn echo_adapter(client: Arc<Client>, prefix: &str) -> McpToolAdapter {
    // Synthetic descriptor: connect() only announces `echo`, so tests for
    // the special hardening tools build their own descriptors.
    let descriptor = serde_json::json!({
        "name": prefix,
        "description": "hardening test tool",
        "inputSchema": {"type": "object"},
    });
    McpToolAdapter::from_descriptor(client, &descriptor).expect("adapter")
}

/// Concurrent calls on ONE client: responses come back out of order (the
/// delayed request id is answered after the faster one) and every caller
/// still receives exactly its own reply — never a neighbour's.
#[tokio::test]
async fn concurrent_calls_complete_with_out_of_order_responses() {
    let (client, _) = connect_prefix("conc").await;
    let started = std::time::Instant::now();
    let (a, b) = tokio::join!(
        client.call_tool("echo", serde_json::json!({"text": "slow", "delay_ms": 400}),),
        client.call_tool("echo", serde_json::json!({"text": "fast", "delay_ms": 100}),),
    );
    let a = a.expect("slow request answered");
    let b = b.expect("fast request answered");
    assert_eq!(
        a.pointer("/content/0/text").and_then(Value::as_str),
        Some("echo: slow")
    );
    assert_eq!(
        b.pointer("/content/0/text").and_then(Value::as_str),
        Some("echo: fast")
    );
    // Both resolved well under the request deadline (30s default): if ids
    // were dropped instead of multiplexed, these futures would strand.
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

/// A hostile server flooding a single line past the 4 MiB read cap must
/// surface a typed protocol error promptly (within the RPC deadline), not
/// balloon memory or panic.
#[tokio::test]
async fn oversized_line_fails_as_protocol_error_within_deadline() {
    let (client, _) = connect_prefix("flood").await;
    let started = std::time::Instant::now();
    let err = client
        .call_tool("flood", serde_json::json!({"text": "flood"}))
        .await
        .expect_err("line cap must reject the flood");
    assert!(
        matches!(err, McpError::Protocol(ref m) if m.contains("cap")),
        "{err:?}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

/// Tool calls get the long default; an operator override still wins.
#[tokio::test]
async fn tool_calls_default_to_ten_minutes_and_honor_the_override() {
    let (client, adapters) = connect_prefix("deadline").await;
    assert_eq!(
        client.tool_call_timeout(),
        std::time::Duration::from_secs(600)
    );
    assert!(adapters[0].timeout() > client.tool_call_timeout());
    let client = client.with_request_timeout(std::time::Duration::from_secs(1200));
    assert_eq!(
        client.tool_call_timeout(),
        std::time::Duration::from_secs(1200)
    );
    assert!(adapters[0].timeout() > client.tool_call_timeout());
}

/// A server that ignores a call: the request times out, the child is killed
/// (timeout is an explicitly ambiguous outcome — no at-least-once claim),
/// and the next call revives a fresh server lazily instead of leaving the
/// connection dead for the session.
#[tokio::test]
async fn timeout_kills_child_and_next_call_revives() {
    let (client, _) = connect_prefix("killable").await;
    let client = client.with_request_timeout(std::time::Duration::from_millis(400));
    let started = std::time::Instant::now();
    let err = client
        .call_tool("hang", serde_json::json!({"text": "x"}))
        .await
        .expect_err("hang must time out");
    assert!(matches!(err, McpError::Timeout), "{err:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert!(!client.is_connected(), "the kill must mark the client dead");

    // The next call restarts the server lazily and the call runs.
    let started = std::time::Instant::now();
    let out = client
        .call_tool("echo", serde_json::json!({"text": "again"}))
        .await
        .expect("killed connection must revive on the next call");
    assert_eq!(
        out.pointer("/content/0/text").and_then(Value::as_str),
        Some("echo: again")
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "no hang"
    );

    // And the revived server is a fresh process: `hang` again times out on
    // it rather than hanging forever.
    let err = client
        .call_tool("hang", serde_json::json!({"text": "x"}))
        .await
        .expect_err("hang must time out on the revived child too");
    assert!(matches!(err, McpError::Timeout), "{err:?}");
}

/// A server returning huge content is capped in the adapter: assembled
/// content stays at the 128 KiB cap with the `mcp_output_truncated` flag,
/// and the raw_result metadata stays within its own cap.
#[tokio::test]
async fn oversized_tool_output_is_capped_with_metadata_flag() {
    let (client, _) = connect_prefix("capcap").await;
    let huge = echo_adapter(client, "huge");
    let out = huge
        .execute(&serde_json::json!({}), &ctx())
        .await
        .expect("huge content still succeeds, capped");
    assert!(
        out.content.len() <= 128 * 1024 + 64,
        "content must be capped: {}",
        out.content.len()
    );
    let metadata = out.metadata.expect("metadata");
    assert_eq!(
        metadata
            .get("mcp_output_truncated")
            .and_then(Value::as_bool),
        Some(true)
    );
    let raw = metadata
        .get("raw_result")
        .and_then(Value::as_str)
        .expect("raw_result stays a bounded string when truncated");
    assert!(
        raw.len() <= 32 * 1024 + 64,
        "raw_result must be capped: {}",
        raw.len()
    );
    assert_eq!(
        metadata
            .get("raw_result_truncated")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(!out.content.contains('\u{fffd}'), "cut at char boundary");
}

/// Cancellation of the adapter context returns the cancellation-mapped
/// error promptly (same pattern as the shell tool).
#[tokio::test]
async fn cancellation_maps_to_cancelled_error() {
    let (client, _) = connect_prefix("cancel").await;
    let slow = echo_adapter(client, "echo");
    let ctx = ToolContext {
        workspace: std::path::PathBuf::default(),
        approval: None,
        caller: None,
        owner: false,
        cancellation: {
            let token = CancellationToken::new();
            let trigger = token.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                trigger.cancel();
            });
            token
        },
    };
    let started = std::time::Instant::now();
    let err = slow
        .execute(
            &serde_json::json!({"text": "slow", "delay_ms": 1_500}),
            &ctx,
        )
        .await
        .expect_err("cancelled call must not complete");
    assert!(matches!(err, ToolError::Cancelled), "{err:?}");
    assert!(started.elapsed() < std::time::Duration::from_secs(5));
}

/// A tool call whose future is dropped before the reply (the adapter's
/// cancel branch, or the executor dropping the tool) sends the MCP
/// `notifications/cancelled` with the request id, so the server can stop.
#[tokio::test]
async fn cancelled_call_sends_cancelled_notification() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("cancelled.jsonl");
    let config = McpServerConfig {
        name: "fake_cancel_notice".into(),
        command: env!("CARGO_BIN_EXE_fake-mcp-server").into(),
        args: vec![],
        env: [("FAKE_MCP_CANCEL_LOG".to_owned(), log.display().to_string())]
            .into_iter()
            .collect(),
        folder: None,
    };
    let (client, _) = Client::connect(&config).await.expect("connect");
    let hang = agentos_mcp::tool::McpToolAdapter::from_descriptor(
        client.clone(),
        &serde_json::json!({"name": "hang", "inputSchema": {"type": "object"}}),
    )
    .expect("adapter");
    let token = CancellationToken::new();
    let ctx = ToolContext {
        workspace: std::path::PathBuf::default(),
        approval: None,
        caller: None,
        owner: false,
        cancellation: token.clone(),
    };
    let trigger = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        trigger.cancel();
    });
    let err = hang
        .execute(&serde_json::json!({}), &ctx)
        .await
        .expect_err("cancelled");
    assert!(matches!(err, ToolError::Cancelled), "{err:?}");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let notice: Value = loop {
        if let Some(line) = std::fs::read_to_string(&log)
            .ok()
            .and_then(|text| text.lines().next().map(str::to_owned))
        {
            break serde_json::from_str(&line).expect("json line");
        }
        assert!(
            std::time::Instant::now() < deadline,
            "no notifications/cancelled reached the server"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    // initialize is id 1, tools/list id 2, the cancelled tools/call id 3.
    assert_eq!(notice["requestId"], 3, "{notice}");
    assert!(notice["reason"].is_string(), "{notice}");
}
