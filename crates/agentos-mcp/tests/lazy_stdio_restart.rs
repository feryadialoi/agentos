//! Lazy stdio restart (Claude Code-convention lifecycle): a server process
//! killed by the client's conservative timeout kill is revived on the next
//! call instead of leaving the server dead for the session.

use agentos_mcp::client::{Client, McpServerConfig};
use std::collections::HashMap;

fn fake_server_config() -> McpServerConfig {
    McpServerConfig {
        name: "fake".to_owned(),
        command: env!("CARGO_BIN_EXE_fake-mcp-server").to_owned(),
        args: Vec::new(),
        env: HashMap::new(),
        folder: None,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn dead_stdio_server_revives_on_the_next_request() {
    let (client, tools) = Client::connect(&fake_server_config())
        .await
        .expect("connect works");
    assert_eq!(tools.len(), 1, "fake server exposes the echo tool");

    // Shrink the deadline so a `hang` tool call forces the conservative
    // kill (ambiguous outcome: the child dies, connection marks closed).
    let client = client.with_request_timeout(std::time::Duration::from_millis(200));
    let outcome = client
        .request(
            "tools/call",
            serde_json::json!({"name": "hang", "arguments": {}}),
        )
        .await
        .expect_err("hang never replies; the deadline must fire");
    assert!(
        matches!(outcome, agentos_mcp::McpError::Timeout),
        "expected the request deadline: {outcome:?}"
    );
    assert!(!client.is_connected(), "the kill must mark the client dead");

    // The next call restarts the server lazily and completes.
    let reply = client
        .request("tools/list", serde_json::json!({}))
        .await
        .expect("the next request revives the server");
    assert!(
        reply
            .get("tools")
            .and_then(serde_json::Value::as_array)
            .map(|t| !t.is_empty())
            .unwrap_or(false),
        "revived server serves its tool catalog: {reply}"
    );
    assert!(
        client.is_connected(),
        "the revived connection is usable again"
    );

    // And it is the *new* process: another hang call now times out the
    // same way on the fresh child, instead of failing with Closed.
    let outcome = client
        .request(
            "tools/call",
            serde_json::json!({"name": "hang", "arguments": {}}),
        )
        .await
        .expect_err("hang on the revived server still must time out");
    assert!(
        matches!(outcome, agentos_mcp::McpError::Timeout),
        "expected the request deadline on the revived child: {outcome:?}"
    );

    client.shutdown().await;
}
