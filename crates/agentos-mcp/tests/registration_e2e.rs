//! Integration: shared MCP registration (ADR 0027) against the real
//! `Agent` build path, using this crate's fake-mcp-server binary. The LLM
//! step is exercised by the live eval scenarios under `benchmarks/live`.

use agentos::mcp_registration::register_configured;
use agentos_codemode::{AllowAllGate, DenyAllGate};
use agentos_core::{ToolContext, ToolOutput};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn workspace_with_fake_server() -> (PathBuf, PathBuf) {
    let dir_holder = tempfile::tempdir().expect("tmp");
    let dir = dir_holder.path().to_path_buf();
    std::fs::create_dir_all(dir.join(".agentos")).unwrap();
    std::fs::write(
        dir.join(".agentos").join("agentos.jsonc"),
        format!(
            r#"{{ "mcp": {{ "servers": {{ "echo": {{
                "transport": "stdio",
                "command": "{}"
            }} }} }} }}"#,
            env!("CARGO_BIN_EXE_fake-mcp-server").replace('\\', "/")
        ),
    )
    .unwrap();
    // The tempdir handle lives beyond the test by intentionally leaking;
    // returning it would drop the workspace while agents still reference it.
    std::mem::forget(dir_holder);
    (dir.clone(), dir)
}

fn tool_context(workspace: PathBuf) -> ToolContext {
    ToolContext {
        workspace,
        cancellation: CancellationToken::new(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn codemode_registration_installs_the_two_agent_facing_tools() {
    let (_dir, workspace) = workspace_with_fake_server();
    let (builder, loaded) = register_configured(
        agentos::Agent::builder(),
        &workspace,
        Arc::new(AllowAllGate),
    )
    .await
    .expect("registration works");
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    assert_eq!(loaded.execution_mode, "code");
    assert_eq!(loaded.clients.len(), 1);

    let agent = builder
        .with_mock_provider(Vec::new())
        .model("mock/mock")
        .build()
        .expect("agent builds");
    let names = agent.tool_names();
    assert!(names.iter().any(|n| n == "mcp_discover"), "{names:?}");
    assert!(names.iter().any(|n| n == "mcp_execute"), "{names:?}");
    // No per-tool MCP adapters in code mode.
    assert!(
        !names.iter().any(|n| n.starts_with("mcp_echo_")),
        "{names:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn registered_code_mode_tools_execute_over_the_real_server() {
    let (_dir, workspace) = workspace_with_fake_server();
    let (builder, _loaded) = register_configured(
        agentos::Agent::builder(),
        &workspace,
        Arc::new(AllowAllGate),
    )
    .await
    .expect("registration works");
    let agent = builder
        .workspace(&workspace)
        .with_mock_provider(Vec::new())
        .model("mock/mock")
        .build()
        .unwrap();
    let context = tool_context(workspace.clone());

    let tool = agent
        .registry_tool("mcp_execute")
        .expect("runner tool registered");
    let input = serde_json::json!({
        "code": "const t = await mcp.search({query: 'echo'}); const c = await t[0].id ? await mcp.call(t[0].id, {text:'hello'}) : ''; return [t[0].id, c];"
    });
    let out = tool.execute(&input, &context).await.expect("execute works");
    let ToolOutput { content, .. } = &out;
    assert!(
        content.contains("echo.echo"),
        "bridge surfaced the real tool: {content}"
    );
    assert!(
        content.contains("echo: hello"),
        "real MCP invocation ran: {content}"
    );

    let tool = agent
        .registry_tool("mcp_discover")
        .expect("discover tool registered");
    let out = tool
        .execute(&serde_json::json!({}), &context)
        .await
        .expect("discover");
    assert!(
        out.content.contains("echo.echo"),
        "discovery lists the real tool: {out:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn deny_gate_yields_permission_denied_as_data() {
    let (_dir, workspace) = workspace_with_fake_server();
    let (builder, _loaded) =
        register_configured(agentos::Agent::builder(), &workspace, Arc::new(DenyAllGate))
            .await
            .expect("registration works");
    let agent = builder
        .workspace(&workspace)
        .with_mock_provider(Vec::new())
        .model("mock/mock")
        .build()
        .unwrap();
    let context = tool_context(workspace.clone());
    let tool = agent.registry_tool("mcp_execute").unwrap();
    let input = serde_json::json!({
        "code": "try { await mcp.call('echo.echo', {text: 'x'}); return 'ran'; } catch (e) { return e.code; }"
    });
    let out = tool.execute(&input, &context).await.expect("execute works");
    assert!(
        out.content.contains("permission_denied"),
        "got: {:?}",
        out.content
    );
}
