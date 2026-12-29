//! The server's MCP actions reach the running agent: one agent is built at
//! startup (as `agentos serve` does) against a server that is down, and the
//! HTTP control surface alone brings its tools in and out of that same
//! agent's Code Mode catalog.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use agentos_codemode::AllowAllGate;
use agentos_core::ToolContext;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

/// A minimal Streamable HTTP MCP endpoint that refuses everything while down.
async fn mcp_endpoint(
    State(up): State<Arc<AtomicBool>>,
    Json(message): Json<Value>,
) -> axum::response::Response {
    if !up.load(Ordering::SeqCst) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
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
        "tools/call" => json!({"content": [{"type": "text", "text": "pong"}]}),
        other => panic!("unexpected method {other}"),
    };
    Json(json!({"jsonrpc": "2.0", "id": message["id"], "result": result})).into_response()
}

struct Harness {
    base: String,
    agent_workspace: tempfile::TempDir,
    state: Arc<agentos_server::ServerState>,
}

impl Harness {
    async fn run_script(&self, code: &str) -> Value {
        let tool = self
            .state
            .agent
            .registry_tool("mcp_execute")
            .expect("runner");
        let context = ToolContext {
            workspace: self.agent_workspace.path().to_path_buf(),
            cancellation: CancellationToken::new(),
            approval: None,
            caller: None,
            owner: false,
        };
        let out = tool
            .execute(&json!({ "code": code }), &context)
            .await
            .expect("script runs");
        serde_json::from_str(&out.content).expect("envelope parses")
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        reqwest::Client::new()
            .post(format!("{}{path}", self.base))
            .json(&body)
            .send()
            .await
            .expect("post")
            .json()
            .await
            .expect("json")
    }

    async fn server_status(&self) -> Value {
        let servers: Value = reqwest::get(format!("{}/api/v1/mcp/servers", self.base))
            .await
            .expect("get")
            .json()
            .await
            .expect("json");
        servers[0].clone()
    }
}

async fn start(up: Arc<AtomicBool>) -> Harness {
    // The servers of the person who runs the tests are not part of them.
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| unsafe { std::env::set_var("AGENTOS_USER_CONFIG", "") });
    let mcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let mcp_addr = mcp_listener.local_addr().expect("addr");
    let mcp_app = axum::Router::new()
        .route("/mcp", post(mcp_endpoint))
        .with_state(up);
    tokio::spawn(async move {
        axum::serve(mcp_listener, mcp_app).await.expect("mcp");
    });

    let dir = tempfile::tempdir().expect("workspace");
    std::fs::create_dir_all(dir.path().join(".agentos")).unwrap();
    std::fs::write(
        dir.path().join("agentos.jsonc"),
        json!({"mcp": {"servers": {"live": {"type": "http", "url": format!("http://{mcp_addr}/mcp")}}}})
            .to_string(),
    )
    .unwrap();

    let (builder, loaded) = agentos::mcp_registration::register_configured(
        agentos::Agent::builder()
            .name("server")
            .workspace(dir.path()),
        dir.path(),
        Arc::new(AllowAllGate),
        None,
    )
    .await
    .expect("registration");
    assert_eq!(loaded.unavailable, vec!["live".to_owned()]);
    let agent = builder
        .model("mock/text")
        .with_mock_provider(vec![agentos::MockTurn::Text("unused".into())])
        .build()
        .expect("agent");

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let store: Arc<agentos::session::memory::MemoryStore> =
        Arc::new(agentos::session::memory::MemoryStore::new());
    let db_path = dir.path().join(".agentos").join("executions.sqlite3");
    let config = agentos_server::ServerConfig::new(
        agent,
        store,
        db_path,
        agentos_server::ServerSettings::default(),
        Vec::new(),
    );
    let state = agentos_server::ServerState::start(config)
        .await
        .expect("server state");
    let app = agentos_server::routes::router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    Harness {
        base,
        agent_workspace: dir,
        state,
    }
}

const CALL: &str = r#"try { return await mcp.call("live.echo", {}); }
                      catch (e) { return {code: e.code, server: e.server}; }"#;

#[tokio::test(flavor = "multi_thread")]
async fn reconnect_and_toggle_act_on_the_running_agent() {
    let up = Arc::new(AtomicBool::new(false));
    let harness = start(up.clone()).await;

    // Down at startup: the running agent says so, with the real cause.
    let status = harness.server_status().await;
    assert_eq!(status["status"], "failed", "{status}");
    let result = harness.run_script(CALL).await;
    assert_eq!(result["data"]["code"], "disconnected", "{result}");
    assert_eq!(result["data"]["server"], "live", "{result}");

    // Reconnect brings the tools into that same agent, without a restart.
    up.store(true, Ordering::SeqCst);
    let reconnect = harness
        .post("/api/v1/mcp/servers/live/reconnect", json!({}))
        .await;
    assert_eq!(reconnect["status"], "connected", "{reconnect}");
    assert_eq!(reconnect["tool_count"], 1, "{reconnect}");
    assert_eq!(harness.run_script(CALL).await["data"], "pong");
    assert_eq!(harness.server_status().await["status"], "connected");

    // Toggle off stops calls at once.
    harness
        .post("/api/v1/mcp/servers/live/toggle", json!({"enabled": false}))
        .await;
    let result = harness.run_script(CALL).await;
    assert_eq!(result["data"]["code"], "disabled", "{result}");
    assert_eq!(harness.server_status().await["status"], "disabled");

    // Toggle on restores them with no reconnect command.
    harness
        .post("/api/v1/mcp/servers/live/toggle", json!({"enabled": true}))
        .await;
    assert_eq!(harness.run_script(CALL).await["data"], "pong");
    assert_eq!(harness.server_status().await["status"], "connected");
}
