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
        approval: None,
        caller: None,
        owner: false,
    }
}

const URL_WITHOUT_TYPE_HELP: &str = "add \"type\": \"http\"";

#[test]
fn url_without_transport_type_fails_with_the_reference_help() {
    // Claude Code message parity: a `url` with no `type`/`transport`
    // reads as stdio (the default) and silently loses the endpoint;
    // refuse it instead.
    let entry = agentos::config::McpServerEntry {
        url: Some("https://example.test/mcp".to_owned()),
        ..Default::default()
    };
    let error = agentos::mcp_registration::transport_for("gateos", &entry)
        .expect_err("a bare url must be rejected");
    assert!(error.contains(URL_WITHOUT_TYPE_HELP), "{error}");
    assert!(error.contains("gateos"), "names the server: {error}");
}

#[test]
fn http_type_alias_selects_the_streamable_http_transport() {
    for key in ["type", "transport"] {
        let entry: agentos::config::McpServerEntry = serde_json::from_value(serde_json::json!({
            key: "http",
            "url": "https://example.test/mcp"
        }))
        .expect("entry parses");
        match agentos::mcp_registration::transport_for("remote", &entry) {
            Ok(agentos_mcp::client::Transport::Http(config)) => {
                assert_eq!(config.url, "https://example.test/mcp");
            }
            other => panic!("{key}: expected the http transport, got {other:?}"),
        }
    }
}

#[test]
fn unknown_fields_are_rejected() {
    let parsed: Result<agentos::config::McpServerEntry, _> =
        serde_json::from_value(serde_json::json!({"command": "x", "typo_field": true}));
    assert!(parsed.is_err(), "typo'd entry fields must fail loudly");
}

#[tokio::test(flavor = "multi_thread")]
async fn bad_server_entries_surface_as_warnings_not_failures() {
    let dir_holder = tempfile::tempdir().expect("tmp");
    let dir = dir_holder.path().to_path_buf();
    std::fs::create_dir_all(dir.join(".agentos")).unwrap();
    // gateos has a url but no transport type; playwright is fine.
    std::fs::write(
        dir.join(".agentos").join("agentos.jsonc"),
        r#"{
        "mcp": { "servers": {
            "gateos": { "url": "https://example.test/mcp" }
        } }
    }"#,
    )
    .unwrap();
    let (builder, loaded) = register_configured(
        agentos::Agent::builder(),
        &dir,
        Arc::new(AllowAllGate),
        None,
    )
    .await
    .expect("registration continues past the broken server");
    assert_eq!(loaded.clients.len(), 0);
    assert!(
        loaded
            .warnings
            .iter()
            .any(|w| w.contains("gateos") && w.contains(URL_WITHOUT_TYPE_HELP)),
        "the broken server is reported with the fix hint: {:?}",
        loaded.warnings
    );
    let names = builder
        .with_mock_provider(Vec::new())
        .model("mock/mock")
        .build()
        .unwrap()
        .tool_names();
    // The two agent-facing tools always exist in code mode.
    assert!(names.iter().any(|n| n == "mcp_execute"), "{names:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn codemode_registration_installs_the_two_agent_facing_tools() {
    let (_dir, workspace) = workspace_with_fake_server();
    let (builder, loaded) = register_configured(
        agentos::Agent::builder(),
        &workspace,
        Arc::new(AllowAllGate),
        None,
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
        None,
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
    let (builder, _loaded) = register_configured(
        agentos::Agent::builder(),
        &workspace,
        Arc::new(DenyAllGate),
        None,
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
