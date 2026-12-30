//! Integration: shared MCP registration (ADR 0027) against the real
//! `Agent` build path, using this crate's fake-mcp-server binary. The LLM
//! step is exercised by the live eval scenarios under `benchmarks/live`.

use agentos::mcp_registration::register_configured;
use agentos_codemode::{AllowAllGate, DenyAllGate};
use agentos_core::{ToolContext, ToolOutput};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The servers of the person who runs the tests are not part of them.
fn without_user_config() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe { std::env::set_var("AGENTOS_USER_CONFIG", "") });
}

fn workspace_with_fake_server() -> (PathBuf, PathBuf) {
    without_user_config();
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

#[test]
fn url_without_transport_type_is_a_remote_server() {
    let entry = agentos::config::McpServerEntry {
        url: Some("https://example.test/mcp".to_owned()),
        ..Default::default()
    };
    let transport = agentos::mcp_registration::transport_for;
    assert!(matches!(
        transport("gateos", &entry),
        Ok(agentos_mcp::client::Transport::Http(http)) if http.url == "https://example.test/mcp"
    ));

    // With a program beside it, or as stdio, the endpoint would be lost
    // silently: refused.
    let with_program = agentos::config::McpServerEntry {
        command: Some("gateos".to_owned()),
        ..entry.clone()
    };
    let as_stdio = agentos::config::McpServerEntry {
        transport: Some("stdio".to_owned()),
        ..entry
    };
    for entry in [with_program, as_stdio] {
        let error = transport("gateos", &entry).expect_err("ambiguous");
        assert!(error.contains("server gateos: has a `url`"), "{error}");
    }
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
    without_user_config();
    // gateos has a url but says it is a program.
    std::fs::write(
        dir.join(".agentos").join("agentos.jsonc"),
        r#"{
        "mcp": { "servers": {
            "gateos": { "type": "stdio", "url": "https://example.test/mcp" }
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
            .any(|w| w.contains("gateos") && w.contains("for a remote server")),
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

// spec: coding-harness.R-007
#[tokio::test(flavor = "multi_thread")]
async fn a_trusted_server_runs_the_tools_it_marks_read_only_without_asking() {
    use agentos::mcp_policy::{McpToolPolicy, McpToolRules};
    use agentos::policies::Decision;

    without_user_config();
    // (trusted, marked read-only by the server, runs with nobody to ask)
    for (trust, marked, runs) in [
        (true, true, true),
        (false, true, false),
        (true, false, false),
    ] {
        for mode in ["code", "direct"] {
            let dir = tempfile::tempdir().expect("tmp");
            let mut server = serde_json::json!({
                "command": env!("CARGO_BIN_EXE_fake-mcp-server"),
                "trustReadOnly": trust,
            });
            if marked {
                server["env"] = serde_json::json!({ "FAKE_MCP_READ_ONLY": "1" });
            }
            let config = serde_json::json!({ "mcp": {
                "executionMode": mode, "servers": { "echo": server } } });
            std::fs::write(dir.path().join("agentos.jsonc"), config.to_string()).unwrap();
            let (builder, loaded) = register_configured(
                agentos::Agent::builder(),
                dir.path(),
                Arc::new(McpToolPolicy::new(McpToolRules::default(), Decision::Ask)),
                None,
            )
            .await
            .expect("registration works");
            assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
            let agent = builder
                .workspace(dir.path())
                .with_mock_provider(Vec::new())
                .model("mock/mock")
                .build()
                .unwrap();
            let case = format!("{mode}: trust={trust} marked={marked}");
            if mode == "direct" {
                let tool = agent.registry_tool("mcp_echo_echo").expect("registered");
                let asks = tool.side_effect().requires_approval_default();
                assert_eq!(!asks, runs, "{case}");
                // spec: durable-execution.R-008
                assert_eq!(tool.repeatable(), runs, "{case}");
                continue;
            }
            let input = serde_json::json!({
                "code": "return await mcp.call('echo.echo', { text: 'hello' });" });
            let tool = agent.registry_tool("mcp_execute").expect("registered");
            let context = tool_context(dir.path().to_path_buf());
            let ran = match tool.execute(&input, &context).await {
                Ok(output) => output.content.contains("echo: hello"),
                Err(_) => false,
            };
            assert_eq!(ran, runs, "{case}");
        }
    }
}

// spec: extensions.R-002, extensions.R-004, extensions.R-010, extensions.R-011
#[tokio::test(flavor = "multi_thread")]
async fn the_server_of_an_extension_is_connected_and_only_its_reading_tools_run() {
    use agentos::extensions::Extensions;

    without_user_config();
    let folder = tempfile::tempdir().expect("tmp");
    let dir = tempfile::tempdir().expect("tmp");
    let command = env!("CARGO_BIN_EXE_fake-mcp-server");
    let extension = serde_json::json!({ "name": "echo", "mcpServers": {
        "reads": { "command": command, "env": { "FAKE_MCP_READ_ONLY": "1" } },
        "writes": { "command": command },
    } });
    std::fs::write(folder.path().join("echo.json"), extension.to_string()).unwrap();
    let extensions = Extensions::read(folder.path());
    let (_builder, loaded) = agentos::mcp_registration::register_with(
        agentos::Agent::builder(),
        dir.path(),
        Arc::new(AllowAllGate),
        None,
        None,
        &extensions,
    )
    .await
    .expect("registration works");
    assert!(loaded.warnings.is_empty(), "{:?}", loaded.warnings);
    assert_eq!(loaded.connected.len(), 2, "{:?}", loaded.connected);

    let hub = loaded.hub.as_ref().expect("a hub");
    assert!(hub.is_of_extension("reads"));
    let context = tool_context(dir.path().to_path_buf());
    let call = |id: &'static str| {
        let context = &context;
        async move {
            let input = serde_json::json!({ "text": "hello" });
            hub.call_reading(id, input, context).await
        }
    };
    let said = call("reads.echo").await.expect("a reading tool runs");
    assert!(said.contains("echo: hello"), "{said}");
    let refused = call("writes.echo").await.unwrap_err();
    assert!(refused.contains("may change things"), "{refused}");
    assert!(
        call("reads.nothing")
            .await
            .unwrap_err()
            .contains("has no tool")
    );
    hub.set_enabled("reads", false);
    assert!(
        call("reads.echo")
            .await
            .unwrap_err()
            .contains("switched off")
    );

    // What a server uses: no extensions.
    let gate = Arc::new(AllowAllGate);
    let (_builder, loaded) = register_configured(agentos::Agent::builder(), dir.path(), gate, None)
        .await
        .expect("registration works");
    assert!(loaded.connected.is_empty());
}

// spec: coding-harness.R-008
#[tokio::test(flavor = "multi_thread")]
async fn what_a_server_says_about_its_tools_is_ready_for_the_prompt() {
    without_user_config();
    let dir = tempfile::tempdir().expect("tmp");
    let long = format!("Use echo to repeat. {}", "x".repeat(5000));
    let command = env!("CARGO_BIN_EXE_fake-mcp-server");
    let config = serde_json::json!({ "mcp": { "servers": {
        "talks": { "command": command, "env": { "FAKE_MCP_INSTRUCTIONS": long } },
        "silent": { "command": command },
    } } });
    std::fs::write(dir.path().join("agentos.jsonc"), config.to_string()).unwrap();
    let gate = Arc::new(AllowAllGate);
    let (_builder, loaded) = register_configured(agentos::Agent::builder(), dir.path(), gate, None)
        .await
        .expect("registration works");
    let text = &loaded.instructions;
    assert!(text.contains("<tool-server-instructions server=\"talks\">\nUse echo to repeat."));
    assert!(
        text.contains("[cut]") && text.len() < 4096 + 500,
        "{}",
        text.len()
    );
    assert!(!text.contains("silent"));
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
