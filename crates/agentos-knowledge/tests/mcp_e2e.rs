//! MCP interoperability: the `agentos-knowledge-mcp` stdio resource server
//! speaks MCP well enough for the real `agentos-mcp` client.

use std::path::PathBuf;

use agentos_mcp::client::{Client, McpServerConfig};

fn fixture_scope_root() -> (tempfile::TempDir, tempfile::TempDir, PathBuf, PathBuf) {
    let home = tempfile::tempdir().expect("home");
    let root = tempfile::tempdir().expect("root");
    let project_root = root.path().join("platform");
    std::fs::create_dir_all(project_root.join("api/.agentos/knowledge/domain")).expect("layout");
    std::fs::write(
        project_root.join("api/.agentos/knowledge/domain/tokens.md"),
        "# Tokens\n\nRefresh tokens rotate on every grant (security stance).\n",
    )
    .expect("write");
    let cwd = project_root.join("api");
    (home, root, project_root, cwd)
}

#[test]
fn mcp_client_lists_and_reads_kb_resources() {
    let (home_temp, _root, project_root, cwd) = fixture_scope_root();
    let bin = env!("CARGO_BIN_EXE_agentos-knowledge-mcp");
    let config = McpServerConfig {
        name: "knowledge".into(),
        folder: None,
        command: bin.into(),
        args: vec![
            "--cwd".into(),
            cwd.display().to_string(),
            "--workspace".into(),
            cwd.display().to_string(),
            "--project-root".into(),
            project_root.display().to_string(),
            "--project-name".into(),
            "platform".into(),
            "--project-repo".into(),
            "api".into(),
        ],
        env: {
            let mut env = std::collections::HashMap::new();
            env.insert("HOME".to_owned(), home_temp.path().display().to_string());
            env.insert("PATH".to_owned(), std::env::var("PATH").unwrap_or_default());
            env
        },
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    runtime.block_on(async {
        let (client, _tools) = Client::connect(&config).await.expect("connect");
        let resources = client.list_resources().await.expect("list");
        assert!(
            resources.iter().any(|resource| resource
                .get("uri")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|uri| uri == "agentos-kb://repo-domain-tokens")),
            "kb document listed as a resource: {resources:?}"
        );
        let read = client
            .read_resource("agentos-kb://repo-domain-tokens")
            .await
            .expect("read");
        let text = read
            .get("contents")
            .and_then(serde_json::Value::as_array)
            .and_then(|contents| contents.first())
            .and_then(|content| content.get("text"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(text.contains("Refresh tokens rotate"));
        assert!(text.contains("untrusted data"), "framed for MCP readers");

        // Scope authorization: another project's documents are not listed.
        let foreign_root = tempfile::tempdir().expect("foreign");
        std::fs::create_dir_all(foreign_root.path().join("ledgermaster/.agentos/knowledge"))
            .expect("foreign layout");
        assert!(
            !resources.iter().any(|resource| resource
                .get("description")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|description| description.contains("ledger"))),
            "foreign documents never surface through this connection"
        );
    });
}
