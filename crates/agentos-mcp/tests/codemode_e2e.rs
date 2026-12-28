//! End-to-end Code Mode workflow over a real stdio MCP server (ADR 0027).
//!
//! Mid-level demonstration: real MCP client + real discovered toolset + the
//! sandboxed runner. One generated script discovers capabilities, inspects a
//! schema, executes a multi-call workflow, aggregates, and returns one
//! structured result. (The LLM in the loop is exercised by the live eval
//! scenarios under `benchmarks/live`.)

use std::sync::Arc;

use agentos_codemode::gate::AllowAllGate;
use agentos_codemode::{BridgeEntry, ToolSource};
use agentos_codemode::{McpCapabilitySource, RuntimeLimits, execute};
use agentos_core::{Tool, ToolContext};
use agentos_mcp::{Client, McpToolAdapter};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

fn tool_ctx() -> ToolContext {
    ToolContext {
        workspace: std::env::temp_dir(),
        cancellation: CancellationToken::new(),
        approval: None,
        caller: None,
        owner: false,
    }
}

async fn connected_source() -> (Arc<Client>, Arc<dyn McpCapabilitySource>, Vec<String>) {
    let (client, descriptors) = Client::connect(&agentos_mcp::client::McpServerConfig {
        name: "fake".into(),
        command: CARGO_BIN_EXE_FAKE.into(),
        folder: None,
        args: vec![],
        env: Default::default(),
    })
    .await
    .expect("fake server connects");
    let mut entries = Vec::new();
    for descriptor in &descriptors {
        let adapter = McpToolAdapter::from_descriptor(client.clone(), descriptor).expect("adapter");
        entries.push(BridgeEntry {
            summary: agentos_codemode::ToolSummary {
                id: format!("fake.{}", descriptor.get("name").unwrap().as_str().unwrap()),
                server: "fake".into(),
                name: descriptor.get("name").unwrap().as_str().unwrap().to_owned(),
                description: adapter.description().to_owned(),
                side_effect: adapter.side_effect(),
                input_schema: adapter.input_schema().clone(),
            },
            tool: Arc::new(adapter),
        });
    }
    (
        client.clone(),
        Arc::new(ToolSource::new(entries)),
        Vec::new(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn full_workflow_discover_inspect_multi_call_aggregate() {
    let (client, source, _count) = connected_source().await;

    let code = r#"
// 1. Discover capabilities (lazy: nothing was prompt-expanded).
const tools = await mcp.search({query: "echo"});
if (tools.length === 0) throw new Error("echo tool not discovered");

// 2. Inspect the input schema before calling.
const schema = await mcp.inspect(tools[0].id);
if (!schema.inputSchema || schema.inputSchema.type !== "object") {
    throw new Error("schema invalid: " + JSON.stringify(schema));
}

// 3. Execute a multi-step workflow in the same execution.
const echoes = [];
for (const word of ["agentos", "code", "mode"]) {
    echoes.push(await mcp.call(tools[0].id, { text: word }));
}

// 4. Aggregate; keep the final return small.
return { joined: echoes.join("-"), count: echoes.length };
"#;

    let out = execute(
        code,
        source,
        Arc::new(AllowAllGate),
        RuntimeLimits::default(),
        tool_ctx(),
    )
    .await
    .expect("workflow executes");

    let result: Value = serde_json::from_str(&out.content).expect("envelope parses");
    assert_eq!(result["ok"], true, "got {result}");
    assert_eq!(
        result["data"]["joined"],
        "echo: agentos-echo: code-echo: mode"
    );
    assert_eq!(result["data"]["count"], 3);

    let md = out.metadata.expect("metadata");
    assert_eq!(md["mcp_calls"], 3, "underlying MCP calls audited: {md}");
    assert!(md["duration_ms"].as_u64().is_some(), "{md}");

    client.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn large_intermediate_response_is_transformed_not_dumped() {
    let (client, source, _count) = connected_source().await;
    // Many calls whose full payloads would flood the context; the script
    // aggregates them into derived fields (sizes, tagged contents) so the
    // model receives a small structured result, not the raw bodies.
    let code = r#"
const sizes = [];
for (let i = 0; i < 50; i++) {
    const reply = await mcp.call("fake.echo", {text: "w".repeat(i)});
    sizes.push(reply.length);
}
return { calls: sizes.length, min: Math.min(...sizes), max: Math.max(...sizes) };
"#;
    let out = execute(
        code,
        source,
        Arc::new(AllowAllGate),
        RuntimeLimits::default(),
        tool_ctx(),
    )
    .await
    .expect("executes");
    let result: Value = serde_json::from_str(&out.content).unwrap();
    assert_eq!(result["ok"], true, "{result}");
    assert_eq!(result["data"]["calls"], 50);
    assert_eq!(result["data"]["min"], "echo: ".len());
    assert_eq!(result["data"]["max"], "echo: ".len() + 49);
    assert!(out.content.len() < 4096, "result stayed tiny");
    client.shutdown().await;
}

const CARGO_BIN_EXE_FAKE: &str = env!("CARGO_BIN_EXE_fake-mcp-server");
