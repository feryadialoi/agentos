//! `agentos mcp` with a server that wants a sign-in.

use std::path::Path;

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use serde_json::{Value, json};

/// Has one tool, for whoever signed in.
async fn server(headers: HeaderMap, Json(asked): Json<Value>) -> axum::response::Response {
    let sent = headers.get("authorization");
    if sent.is_none_or(|sent| sent != "Bearer good") {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let result = match asked["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-06-18", "capabilities": { "tools": {} },
            "serverInfo": { "name": "x", "version": "1" },
        }),
        Some("tools/list") => {
            json!({ "tools": [{ "name": "find", "inputSchema": { "type": "object" } }] })
        }
        _ => return StatusCode::ACCEPTED.into_response(),
    };
    Json(json!({ "jsonrpc": "2.0", "id": asked["id"], "result": result })).into_response()
}

async fn status(project: &Path, user: &Path) -> String {
    let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_agentos"))
        .args(["mcp", "status"])
        .current_dir(project)
        .env("HOME", user)
        .env("AGENTOS_USER_CONFIG", user.join("agentos.jsonc"))
        .env("RUST_LOG", "off")
        .env_remove("AGENTOS_DATABASE_URL")
        .output()
        .await
        .unwrap();
    String::from_utf8(output.stdout).unwrap()
}

// spec: agentos-code.R-017
#[tokio::test]
async fn one_sign_in_counts_in_every_project() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(axum::routing::post(server));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let dir = tempfile::tempdir().unwrap();
    let folder = |name: &str| {
        let folder = dir.path().join(name);
        std::fs::create_dir_all(&folder).unwrap();
        folder
    };
    let (user, one, two) = (folder("user"), folder("one"), folder("two"));
    let config = json!({ "mcpServers": { "remote": { "type": "http", "url": url } } });
    std::fs::write(user.join("agentos.jsonc"), config.to_string()).unwrap();
    let before = status(&one, &user).await;
    assert!(before.contains("remote: not signed in"), "{before}");

    let token = json!({ "access_token": "good", "client_id": "c", "url": url });
    let stored = json!({ "tokens": { &url: token } });
    std::fs::write(user.join("mcp-auth.json"), stored.to_string()).unwrap();
    for project in [&one, &two] {
        let now = status(project, &user).await;
        assert!(now.contains("remote: connected, 1 tool(s)"), "{now}");
    }

    // Another server that a project gives the same name gets nothing of it.
    let other = json!({ "mcpServers": { "remote": { "url": format!("{url}/other") } } });
    std::fs::write(two.join("agentos.jsonc"), other.to_string()).unwrap();
    let now = status(&two, &user).await;
    assert!(now.contains("remote: not signed in"), "{now}");
}
