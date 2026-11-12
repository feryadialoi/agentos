//! The MCP HTTP routes return the same bytes after the action layer moved
//! its prose into the gateway message catalog (ADR 0039): the HTTP edge
//! renders the typed outcomes with `Catalog::english()`, so these bodies
//! were captured from the server before that refactor and must not drift.
//! The Discord `/mcp` replies render the same outcomes with the deployment's
//! catalog, so operator `templates` reword them there and only there.

use std::sync::Arc;

use agentos::MockTurn;
use agentos::session::memory::MemoryStore;
use agentos_server::{GatewaySettings, ServerConfig, ServerSettings, ServerState, routes};
use axum::Json;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};

/// A minimal Streamable HTTP MCP endpoint with one tool.
async fn mcp_endpoint(Json(message): Json<Value>) -> axum::response::Response {
    let method = message["method"].as_str().unwrap_or_default().to_owned();
    if method.starts_with("notifications/") {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match method.as_str() {
        "initialize" => json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "live", "version": "1"},
        }),
        "tools/list" => json!({"tools": [{"name": "echo", "description": "echoes"}]}),
        other => panic!("unexpected method {other}"),
    };
    Json(json!({"jsonrpc": "2.0", "id": message["id"], "result": result})).into_response()
}

struct Server {
    base: String,
    workspace: tempfile::TempDir,
}

async fn start(settings: ServerSettings) -> Server {
    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let mcp_addr = mcp_listener.local_addr().expect("addr");
    let mcp_app = axum::Router::new().route("/mcp", post(mcp_endpoint));
    tokio::spawn(async move {
        axum::serve(mcp_listener, mcp_app).await.expect("mcp");
    });

    let workspace = tempfile::tempdir().expect("workspace");
    std::fs::create_dir_all(workspace.path().join(".agentos")).unwrap();
    std::fs::write(
        workspace.path().join("agentos.jsonc"),
        json!({"mcp": {"servers": {
            "live": {"type": "http", "url": format!("http://{mcp_addr}/mcp")},
            "local": {"command": "agentos-test-missing-binary"},
        }}})
        .to_string(),
    )
    .unwrap();
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(workspace.path())
        .model("mock/text")
        .with_mock_provider(vec![MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let db_path = workspace.path().join(".agentos").join("executions.sqlite3");
    let config = ServerConfig::new(
        agent,
        Arc::new(MemoryStore::new()),
        db_path,
        settings,
        Vec::new(),
    );
    let state = ServerState::start(config).await.expect("server state");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let app = routes::router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    Server { base, workspace }
}

async fn get(server: &Server, path: &str) -> (u16, String) {
    let response = reqwest::get(format!("{}{path}", server.base))
        .await
        .expect("get");
    let status = response.status().as_u16();
    (status, response.text().await.expect("body"))
}

async fn post_json(server: &Server, path: &str, body: Value) -> (u16, String) {
    let response = reqwest::Client::new()
        .post(format!("{}{path}", server.base))
        .json(&body)
        .send()
        .await
        .expect("post");
    let status = response.status().as_u16();
    (status, response.text().await.expect("body"))
}

fn server_entry(list: &str, name: &str) -> Value {
    let servers: Value = serde_json::from_str(list).expect("json");
    servers
        .as_array()
        .expect("array")
        .iter()
        .find(|server| server["name"] == name)
        .cloned()
        .expect("server listed")
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_http_status_and_error_text_is_unchanged() {
    let server = start(ServerSettings::default()).await;

    let (status, body) = get(&server, "/api/v1/mcp/servers/nope/verify").await;
    assert_eq!(status, 404);
    assert_eq!(
        body,
        r#"{"error":{"code":"not_found","message":"mcp server nope not found"}}"#
    );

    let (status, body) = get(&server, "/api/v1/mcp/servers/live/verify").await;
    assert_eq!(status, 200);
    let verify: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(verify["status"], "connected", "{body}");
    assert_eq!(verify["detail"], "1 tool(s); protocol 2025-03-26", "{body}");
    assert_eq!(verify["tool_count"], 1, "{body}");

    let (status, body) = post_json(&server, "/api/v1/mcp/servers/local/login", json!({})).await;
    assert_eq!(status, 409);
    assert_eq!(
        body,
        r#"{"error":{"code":"conflict","message":"mcp server local: oauth applies to transport \"http\" servers with a url"}}"#
    );

    let (status, _) = post_json(
        &server,
        "/api/v1/mcp/servers/local/toggle",
        json!({"enabled": false}),
    )
    .await;
    assert_eq!(status, 200);
    let (status, list) = get(&server, "/api/v1/mcp/servers").await;
    assert_eq!(status, 200);
    let local = server_entry(&list, "local");
    assert_eq!(local["status"], "disabled", "{local}");
    assert_eq!(local["error"], "disabled at runtime", "{local}");
    let live = server_entry(&list, "live");
    assert_eq!(live["status"], "connected", "{live}");
    assert_eq!(live["error"], Value::Null, "{live}");

    let (status, body) = post_json(&server, "/api/v1/mcp/servers/local/reconnect", json!({})).await;
    assert_eq!(status, 409);
    assert_eq!(
        body,
        r#"{"error":{"code":"conflict","message":"mcp server local is disabled; enable it before reconnecting"}}"#
    );

    // A config file that stops parsing: the cause stays in the server log.
    std::fs::write(server.workspace.path().join("agentos.jsonc"), "{").unwrap();
    let (status, body) = get(&server, "/api/v1/mcp/servers").await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        r#"{"error":{"code":"internal","message":"internal server error"}}"#
    );
}

fn signing() -> SigningKey {
    SigningKey::from_bytes(&[42u8; 32])
}

/// Gateway settings with one bound user (`4242`) and operator templates.
fn gateway_settings(signer: &SigningKey, templates: &[(&str, &str)]) -> ServerSettings {
    ServerSettings {
        gateway: GatewaySettings {
            discord: Some(agentos_server::DiscordGatewaySettings {
                application_id: Some("app-1".into()),
                public_key: Some(hex::encode(signer.verifying_key().as_bytes())),
                bot_token: None,
                guild_allowlist: Vec::new(),
                channel_allowlist: Vec::new(),
                user_bindings: vec![("".to_owned(), "4242".to_owned(), "operator-A".to_owned())],
                principal_tools: Default::default(),
                peer_bots: Vec::new(),
                shared_thread_sessions: false,
                extra_bots: Vec::new(),
                studio_base_url: None,
                transport: None,
                notify_channel: None,
                chat_channels: Vec::new(),
                busy_input_mode: None,
                quiet_hours: None,
                locale: None,
                templates: templates
                    .iter()
                    .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
                    .collect(),
            }),
        },
        ..Default::default()
    }
}

/// Posts a signed `/mcp show name:<server>` interaction; returns the reply.
async fn mcp_show(server: &Server, signer: &SigningKey, name: &str) -> Value {
    let body = json!({
        "id": format!("int-show-{name}"),
        "type": 2,
        "token": "interaction-token",
        "channel_id": "chan-1",
        "channel": { "type": 0, "id": "chan-1" },
        "member": { "user": { "id": "4242", "username": "opus" } },
        "data": {
            "name": "mcp",
            "options": [{
                "name": "show",
                "type": 1,
                "options": [{ "name": "name", "value": name }],
            }],
        },
    });
    let raw = serde_json::to_vec(&body).expect("body");
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        .to_string();
    let mut message = ts.as_bytes().to_vec();
    message.extend_from_slice(&raw);
    let response = reqwest::Client::new()
        .post(format!(
            "{}/api/v1/gateway/discord/interactions",
            server.base
        ))
        .header("X-Signature-Timestamp", &ts)
        .header(
            "X-Signature-Ed25519",
            hex::encode(signer.sign(&message).to_bytes()),
        )
        .body(raw)
        .send()
        .await
        .expect("post");
    assert_eq!(response.status().as_u16(), 200);
    response.json().await.expect("json")
}

#[tokio::test(flavor = "multi_thread")]
async fn templates_reword_discord_mcp_replies_but_not_http() {
    let signer = signing();
    let server = start(gateway_settings(
        &signer,
        &[
            ("mcp.detail.disabled", "switched off by an operator"),
            ("mcp.error.not_configured", "no server named {server} here"),
        ],
    ))
    .await;
    let (status, _) = post_json(
        &server,
        "/api/v1/mcp/servers/local/toggle",
        json!({"enabled": false}),
    )
    .await;
    assert_eq!(status, 200);

    let reply = mcp_show(&server, &signer, "local").await;
    let fields = format!("{}", reply["data"]["embeds"][0]["fields"]);
    assert!(fields.contains("switched off by an operator"), "{reply}");
    assert!(!fields.contains("disabled at runtime"), "{reply}");

    let reply = mcp_show(&server, &signer, "nope").await;
    assert!(
        format!("{reply}").contains("no server named nope here"),
        "{reply}"
    );

    // The HTTP API keeps the English text whatever the templates say.
    let (_, list) = get(&server, "/api/v1/mcp/servers").await;
    assert_eq!(
        server_entry(&list, "local")["error"],
        "disabled at runtime",
        "{list}"
    );
}
