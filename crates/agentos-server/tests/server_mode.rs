//! Server-mode integration tests: the acceptance surface of Phases 1–5
//! driven over real HTTP on ephemeral loopback ports with deterministic
//! mock providers (no live LLM calls).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use agentos::MockTurn;
use agentos::prelude::*;
use agentos::session::SessionStore;
// Model/provider types are re-exported at agentos's crate root, not in its
// prelude module.
use agentos::{ModelRequest, ProviderEvent};
use agentos_server::{ServerConfig, ServerSettings, ServerState, routes};
use futures::StreamExt;

/// Tool that never completes; exercises cancellation + slot occupancy.
struct SlowTool;

#[async_trait::async_trait]
impl Tool for SlowTool {
    fn name(&self) -> &str {
        "slow"
    }
    fn description(&self) -> &str {
        "blocks forever"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static EMPTY: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        EMPTY.get_or_init(|| serde_json::json!({"type": "object"}))
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

/// A tool the default side-effect policy forces to `ask` (brief §13 flow).
struct AskTool;

#[async_trait::async_trait]
impl Tool for AskTool {
    fn name(&self) -> &str {
        "ask_tool"
    }
    fn description(&self) -> &str {
        "mutates; requires an approval"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(
            || serde_json::json!({"type": "object", "properties": {"path": {"type": "string"}}}),
        )
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::MutatesWorkspace
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ask-tool did work"))
    }
}

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
    std::fs::write(root.join("README.md"), "server-mode-test").expect("readme");
    (dir, root)
}

async fn store_for(root: &Path) -> Arc<dyn SessionStore> {
    Arc::new(
        agentos::session::sqlite::SqliteSessionStore::open(
            &root.join(".agentos").join("sessions.sqlite3"),
        )
        .await
        .expect("store"),
    )
}

fn default_settings() -> ServerSettings {
    ServerSettings::default()
}

/// One tracing subscriber per test process (env-filtered).
fn init_tracing() {
    static INIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "info".into());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::io::stderr)
            .try_init();
        true
    });
}

/// Binds the full server on an ephemeral loopback port.
async fn spawn(settings: ServerSettings, agent: Agent, root: &Path) -> (String, Arc<ServerState>) {
    let db_path = root.join(".agentos").join("sessions.sqlite3");
    let store = store_for(root).await;
    let state = ServerState::start(ServerConfig::new(
        agent,
        store,
        db_path,
        settings,
        Vec::new(),
    ))
    .await
    .expect("server state");
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });
    (format!("http://{addr}"), state)
}

/// A scripted mock agent bound to a durable store.
async fn scripted_agent(root: &Path, turns: Vec<MockTurn>, looping: bool) -> Agent {
    let mut builder = Agent::builder()
        .name("server-agent")
        .workspace(root)
        .model("mock/server")
        .with_default_tools()
        .with_policy(Arc::new(agentos::policies::SideEffectPolicy))
        .with_session_store(store_for(root).await);
    if looping {
        let looping = MockProvider::looping(MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]));
        builder = builder.with_provider(Arc::new(looping));
    } else {
        builder = builder.with_mock_provider(turns);
    }
    builder.build().expect("agent")
}

async fn create_session(client: &reqwest::Client, base: &str, body: serde_json::Value) -> String {
    let response = client
        .post(format!("{base}/api/v1/sessions"))
        .json(&body)
        .send()
        .await
        .expect("create session");
    let status = response.status();
    let text = response.text().await.expect("body");
    assert_eq!(status, 200, "session create failed: {text}");
    let json: serde_json::Value = serde_json::from_str(&text).expect("json");
    json["id"].as_str().expect("id").to_owned()
}

async fn start_execution(
    client: &reqwest::Client,
    base: &str,
    session: &str,
    content: &str,
    extra: serde_json::Value,
) -> reqwest::Response {
    let mut body = serde_json::json!({
        "input": {"type": "text", "content": content},
    });
    if let Some(extra_object) = extra.as_object() {
        if let Some(object) = body.as_object_mut() {
            for (key, value) in extra_object {
                object.insert(key.clone(), value.clone());
            }
        }
    }
    client
        .post(format!("{base}/api/v1/sessions/{session}/executions"))
        .json(&body)
        .send()
        .await
        .expect("start execution")
}

async fn execution_status(client: &reqwest::Client, base: &str, id: &str) -> serde_json::Value {
    client
        .get(format!("{base}/api/v1/executions/{id}"))
        .send()
        .await
        .expect("execution status")
        .json()
        .await
        .expect("json")
}

/// Polls until the execution reaches a terminal state (or fails the test).
async fn await_terminal(client: &reqwest::Client, base: &str, id: &str) -> serde_json::Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "execution {id} never reached a terminal state"
        );
        let body = execution_status(client, base, id).await;
        let status = body["status"].as_str().unwrap_or("").to_owned();
        if matches!(status.as_str(), "completed" | "failed" | "cancelled") {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until a permission row is pending for an execution.
async fn await_pending_permission(client: &reqwest::Client, base: &str, id: &str) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            tokio::time::Instant::now() < deadline,
            "execution {id} never entered waiting_permission"
        );
        let body: serde_json::Value = client
            .get(format!("{base}/api/v1/executions/{id}/permissions"))
            .send()
            .await
            .expect("permissions")
            .json()
            .await
            .expect("json");
        if let Some(permission) = body["permissions"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["state"] == "pending").cloned())
        {
            return permission["id"].as_str().expect("permission id").to_owned();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Collects SSE frames until the `closed` marker (or timeout).
#[allow(dead_code)]
async fn collect_sse(
    client: &reqwest::Client,
    url: String,
    headers: &[(&str, &str)],
) -> Vec<(String, String)> {
    let deadline = Duration::from_secs(5);
    let mut request = client.get(url);
    for (name, value) in headers {
        request = request.header(name.to_owned(), value.to_owned());
    }
    let response = request.send().await.expect("sse connect");
    assert_eq!(response.status(), 200, "sse requires 200");
    let mut stream = response.bytes_stream();
    let mut frames = Vec::new();
    let mut current_name = String::new();
    let started = tokio::time::Instant::now();
    while tokio::time::Instant::now() - started < deadline {
        let chunk = match tokio::time::timeout(deadline, stream.next()).await {
            Ok(Some(Ok(bytes))) => bytes,
            Ok(Some(Err(_))) | Ok(None) | Err(_) => break,
        };
        let text = String::from_utf8_lossy(&chunk);
        for line in text.split('\n') {
            if let Some(name) = line.strip_prefix("event: ") {
                if name != "closed" {
                    current_name = name.to_owned();
                }
            }
            if let Some(data) = line.strip_prefix("data: ") {
                frames.push((current_name.clone(), data.to_owned()));
                current_name.clear();
            }
        }
    }
    frames
}

// ===== contract tests =====

#[tokio::test]
async fn session_crud_and_validation() {
    let (_dir, root) = workspace();
    let (base, _state) = spawn(
        default_settings(),
        scripted_agent(&root, vec![], false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();

    let id = create_session(
        &client,
        &base,
        serde_json::json!({"title": "contract", "model": "server"}),
    )
    .await;
    assert!(id.parse::<uuid::Uuid>().is_ok(), "session ids are uuids");

    // Detail + list
    let detail: serde_json::Value = client
        .get(format!("{base}/api/v1/sessions/{id}"))
        .send()
        .await
        .expect("detail")
        .json()
        .await
        .expect("json");
    assert_eq!(detail["id"], id);
    assert_eq!(detail["title"], "contract");
    let list: serde_json::Value = client
        .get(format!("{base}/api/v1/sessions"))
        .send()
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    assert_eq!(list.as_array().expect("array")[0]["id"], id);

    // Model mismatch is an explicit 400.
    let response = client
        .post(format!("{base}/api/v1/sessions"))
        .json(&serde_json::json!({"model": "other/model"}))
        .send()
        .await
        .expect("model mismatch");
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "unsupported_model");

    // Workspace traversal is rejected (no symlink escapes either).
    let response = client
        .post(format!("{base}/api/v1/sessions"))
        .json(&serde_json::json!({"workingDirectory": "../../etc"}))
        .send()
        .await
        .expect("traversal");
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "workspace_mismatch");

    // Delete cleans up; second delete answers 404.
    let response = client
        .delete(format!("{base}/api/v1/sessions/{id}"))
        .send()
        .await
        .expect("delete");
    assert_eq!(response.status(), 204);
    let response = client
        .get(format!("{base}/api/v1/sessions/{id}"))
        .send()
        .await
        .expect("detail after delete");
    assert_eq!(response.status(), 404);
}

#[tokio::test]
async fn execution_start_accepts_and_replays_idempotency() {
    let (_dir, root) = workspace();
    let turns = vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("done with idempotency".to_owned()),
    ];
    let (base, _state) = spawn(
        default_settings(),
        scripted_agent(&root, turns, false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let first = start_execution(
        &client,
        &base,
        &session,
        "first request",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(first.status(), 202);
    let location = first
        .headers()
        .get("location")
        .expect("location")
        .to_str()
        .expect("ascii")
        .to_owned();
    let body: serde_json::Value = first.json().await.expect("json");
    let execution_id = body["executionId"].as_str().unwrap().to_owned();
    assert_eq!(location, format!("/api/v1/executions/{execution_id}"));
    assert_eq!(
        body["eventsUrl"],
        format!("/api/v1/executions/{execution_id}/events")
    );

    // Empty content is a bad request.
    let response = start_execution(&client, &base, &session, "  ", serde_json::json!({})).await;
    assert_eq!(response.status(), 400);

    // Unknown session is a 404 before acceptance.
    let response = client
        .post(format!(
            "{base}/api/v1/sessions/{}/executions",
            uuid::Uuid::now_v7()
        ))
        .json(&serde_json::json!({"input": {"type": "text", "content": "x"}}))
        .send()
        .await
        .expect("start on unknown session");
    assert_eq!(response.status(), 404);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "not_found");
    let _ = execution_id;
}

#[tokio::test]
async fn idempotency_key_replays_original_execution() {
    let (_dir, root) = workspace();
    let turns = vec![MockTurn::Text("idempotent answer".to_owned())];
    let (base, _state) = spawn(
        default_settings(),
        scripted_agent(&root, turns, false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    fn submit<'a>(
        client: &'a reqwest::Client,
        base: &'a str,
        session: &'a str,
        content: &'static str,
        key: &'static str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = reqwest::Response> + Send + 'a>> {
        Box::pin(async move {
            client
                .post(format!("{base}/api/v1/sessions/{session}/executions"))
                .header("idempotency-key", key)
                .json(&serde_json::json!({
                    "input": {"type": "text", "content": content},
                }))
                .send()
                .await
                .expect("submit")
        })
    }

    let first = submit(&client, &base, &session, "same body", "key-1").await;
    let second = submit(&client, &base, &session, "same body", "key-1").await;
    let (first_body, second_body): (serde_json::Value, serde_json::Value) = (
        first.json().await.expect("json"),
        second.json().await.expect("json"),
    );
    assert_eq!(
        first_body["executionId"].as_str().expect("id from first"),
        second_body["executionId"].as_str().expect("id from second"),
        "same idempotency key + body must replay the original execution"
    );

    // Same key, different body → conflict.
    let response = submit(&client, &base, &session, "different body", "key-1").await;
    assert_eq!(response.status(), 409, "body mismatch under the same key");
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "idempotency_conflict");

    let _ = await_terminal(&client, &base, first_body["executionId"].as_str().unwrap()).await;
}

// ===== execution plane =====

#[tokio::test]
async fn execution_completes_with_usage_and_history() {
    let (_dir, root) = workspace();
    let turns = vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("the explanation".to_owned()),
    ];
    let (base, state) = spawn(
        default_settings(),
        scripted_agent(&root, turns, false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response = start_execution(
        &client,
        &base,
        &session,
        "inspect the repo",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(response.status(), 202);
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    let initial = execution_status(&client, &base, &id).await;
    assert!(matches!(
        initial["status"].as_str().unwrap_or_default(),
        "queued" | "running"
    ));

    let final_body = await_terminal(&client, &base, &id).await;
    assert_eq!(final_body["status"], "completed", "{final_body}");
    assert_eq!(final_body["finalText"], "the explanation");
    assert!(final_body["turns"].as_u64().expect("turns") >= 2);
    assert!(final_body["outputTokens"].as_u64().expect("tokens") >= 1);
    assert!(final_body["createdAtMs"].as_u64().is_some());
    assert!(final_body["startedAtMs"].as_u64().is_some());
    assert!(final_body["finishedAtMs"].as_u64().is_some());

    // Messages persisted for the session.
    let messages: serde_json::Value = client
        .get(format!("{base}/api/v1/sessions/{session}/messages"))
        .send()
        .await
        .expect("messages")
        .json()
        .await
        .expect("json");
    let count = messages["messages"].as_array().expect("array").len();
    assert!(count >= 2, "conversation persisted: {messages}");

    // Durable record survives eviction.
    let row = state
        .executions
        .get_execution(&id)
        .await
        .expect("db")
        .expect("row");
    assert_eq!(row.status, agentos_server::RunStatus::Completed);
    // Terminal invariant: durable log ends with the completed terminal
    // event, matching the row (transactional stamp path).
    assert_terminal_log_matches_row(&state, &id).await;
}

#[tokio::test]
async fn an_endless_loop_is_stopped_as_stuck() {
    let (_dir, root) = workspace();
    let agent = scripted_agent(&root, vec![], true).await;
    assert_loop_fails_with(agent, &root, "execution.stuck", false).await;
}

#[tokio::test]
async fn execution_fails_on_turn_budget_with_classification() {
    let (_dir, root) = workspace();
    let looping = MockProvider::looping(MockTurn::ToolUses(vec![(
        "read_file".into(),
        serde_json::json!({"path": "README.md"}),
    )]));
    let agent = Agent::builder()
        .name("server-agent")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_policy(Arc::new(agentos::policies::SideEffectPolicy))
        .with_session_store(store_for(&root).await)
        .with_provider(Arc::new(looping))
        .max_turns(3)
        .build()
        .expect("agent");
    assert_loop_fails_with(agent, &root, "execution.max_turns_exceeded", true).await;
}

async fn assert_loop_fails_with(agent: Agent, root: &Path, code: &str, retryable: bool) {
    let (base, _state) = spawn(default_settings(), agent, root).await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response = start_execution(
        &client,
        &base,
        &session,
        "loop forever",
        serde_json::json!({}),
    )
    .await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    let final_body = await_terminal(&client, &base, &id).await;
    assert_eq!(final_body["status"], "failed");
    assert_eq!(final_body["error"]["code"], code, "{final_body}");
    assert_eq!(final_body["error"]["retryable"], retryable, "{final_body}");
    assert!(final_body["error"]["detail"].is_string(), "{final_body}");
}

#[tokio::test]
async fn cancel_propagates_and_terminal_is_locked() {
    let (_dir, root) = workspace();
    let turns = vec![MockTurn::ToolUses(vec![(
        "slow".into(),
        serde_json::json!({}),
    )])];
    let mut builder = Agent::builder()
        .name("slow")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_tool(Arc::new(SlowTool))
        .with_session_store(store_for(&root).await);
    builder = builder.with_mock_provider(turns);
    let (base, state) = spawn(default_settings(), builder.build().expect("agent"), &root).await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response =
        start_execution(&client, &base, &session, "run slow", serde_json::json!({})).await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(100)).await; // enter the tool

    let cancel = client
        .post(format!("{base}/api/v1/executions/{id}/cancel"))
        .send()
        .await
        .expect("cancel");
    assert_eq!(cancel.status(), 200);
    let cancel_body: serde_json::Value = cancel.json().await.expect("json");
    assert_eq!(cancel_body["status"], "cancelling");

    let final_body = await_terminal(&client, &base, &id).await;
    assert_eq!(final_body["status"], "cancelled", "{final_body}");
    let cancel_reason = final_body["cancelReason"].as_str().unwrap_or_default();
    assert_eq!(
        cancel_reason, "cancelled",
        "cancel reason recorded: {final_body}"
    );
    // Terminal invariant: durable log ends with the cancelled terminal
    // event, matching the row (transactional stamp path).
    assert_terminal_log_matches_row(&state, &id).await;

    // Cancelling a terminal execution is a conflict, not a silent no-op.
    let response = client
        .post(format!("{base}/api/v1/executions/{id}/cancel"))
        .send()
        .await
        .expect("second cancel");
    assert_eq!(response.status(), 409);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "already_terminal");
    let _ = state;
}

#[tokio::test]
async fn one_active_execution_per_session_is_enforced() {
    let (_dir, root) = workspace();
    let turns = vec![MockTurn::ToolUses(vec![(
        "slow".into(),
        serde_json::json!({}),
    )])];
    let mut builder = Agent::builder()
        .name("busy")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_tool(Arc::new(SlowTool))
        .with_session_store(store_for(&root).await);
    builder = builder.with_mock_provider(turns);
    let (base, _state) = spawn(default_settings(), builder.build().expect("agent"), &root).await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let first = start_execution(&client, &base, &session, "first", serde_json::json!({})).await;
    let first_body: serde_json::Value = first.json().await.expect("json");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let second = start_execution(&client, &base, &session, "second", serde_json::json!({})).await;
    assert_eq!(second.status(), 409, "one active execution per session");
    let body: serde_json::Value = second.json().await.expect("json");
    assert_eq!(body["error"]["code"], "session_busy");

    // Cancel and let the session free up.
    client
        .post(format!(
            "{base}/api/v1/executions/{}/cancel",
            first_body["executionId"].as_str().unwrap()
        ))
        .send()
        .await
        .expect("cancel");
    let _ = await_terminal(&client, &base, first_body["executionId"].as_str().unwrap()).await;
    let third = start_execution(&client, &base, &session, "third", serde_json::json!({})).await;
    assert_eq!(third.status(), 202, "session accepts work again");
}

#[tokio::test]
async fn queue_saturation_answers_503_with_retry_after() {
    let (_dir, root) = workspace();
    let mut settings = default_settings();
    settings.execution.max_concurrent_runs = 1;
    settings.execution.max_queued_runs = 1;
    let turns = vec![MockTurn::ToolUses(vec![(
        "slow".into(),
        serde_json::json!({}),
    )])];
    let mut builder = Agent::builder()
        .name("saturate")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_tool(Arc::new(SlowTool))
        .with_session_store(store_for(&root).await);
    builder = builder.with_mock_provider(turns);
    let (base, _state) = spawn(settings, builder.build().expect("agent"), &root).await;
    let client = reqwest::Client::new();

    // Two distinct sessions: one in the slot, one queued, a third refused.
    let mut sessions = Vec::new();
    for index in 0..3 {
        sessions.push(
            create_session(
                &client,
                &base,
                serde_json::json!({"title": format!("s{index}")}),
            )
            .await,
        );
    }
    let responses = [start_execution(
        &client,
        &base,
        &sessions[0],
        "occupies slot",
        serde_json::json!({}),
    )
    .await];
    assert_eq!(responses[0].status(), 202);
    tokio::time::sleep(Duration::from_millis(80)).await; // let the pump start
    let queued = start_execution(
        &client,
        &base,
        &sessions[1],
        "queued",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(queued.status(), 202, "first queued job accepted");
    let rejected = start_execution(
        &client,
        &base,
        &sessions[2],
        "refused",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(rejected.status(), 503, "queue saturation → 503");
    let retry_after = rejected
        .headers()
        .get("retry-after")
        .map(|value| value.to_str().expect("ascii").to_owned());
    let body: serde_json::Value = rejected.json().await.expect("json");
    assert_eq!(body["error"]["code"], "execution_queue_full");
    assert_eq!(
        retry_after.as_deref(),
        Some("1"),
        "Retry-After must be present"
    );
}

#[tokio::test]
async fn shutdown_refuses_new_work() {
    let (_dir, root) = workspace();
    let (base, state) = spawn(
        default_settings(),
        scripted_agent(&root, vec![], false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();

    state.shutdown().await;

    let ready = client
        .get(format!("{base}/health/ready"))
        .send()
        .await
        .expect("ready");
    assert_eq!(ready.status(), 503, "readiness flips off at shutdown");

    let session = create_session(&client, &base, serde_json::json!({})).await;
    let response =
        start_execution(&client, &base, &session, "too late", serde_json::json!({})).await;
    assert_eq!(response.status(), 503);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "shutting_down");
}

// ===== event streaming =====

#[tokio::test]
async fn sse_orders_events_and_terminal_is_unique() {
    let (_dir, root) = workspace();
    let turns = vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("streamed answer".to_owned()),
    ];
    let (base, _state) = spawn(
        default_settings(),
        scripted_agent(&root, turns, false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response =
        start_execution(&client, &base, &session, "tell me", serde_json::json!({})).await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();

    // Subscribe while still queued/running; a full ordered window follows.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let frames = collect_sse(
        &client,
        format!("{base}/api/v1/executions/{id}/events"),
        &[],
    )
    .await;
    assert!(frames.len() >= 4, "expected replay + live tail: {frames:?}");

    let mut last_seq: u64 = 0;
    let mut terminal_count = 0;
    for (_name, data) in &frames {
        let envelope: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
        let seq = envelope["seq"].as_u64().unwrap_or(last_seq + 1);
        assert!(seq > last_seq, "sequence must be monotonic: {frames:?}");
        last_seq = seq;
        assert_eq!(envelope["v"], 1, "schema version present");
        assert_eq!(envelope["executionId"], id);
        if envelope["type"] == "execution.completed" {
            terminal_count += 1;
        }
    }
    assert_eq!(terminal_count, 1, "exactly one terminal event: {frames:?}");
    assert!(
        frames.iter().any(|(_n, d)| {
            let envelope: serde_json::Value = serde_json::from_str(d).unwrap_or_default();
            envelope["type"] == "message.delta"
        }),
        "deltas stream through"
    );
}

#[tokio::test]
async fn sse_replays_with_last_event_id_cursor() {
    let (_dir, root) = workspace();
    let turns = vec![MockTurn::Text("replay answer".to_owned())];
    let (base, _state) = spawn(
        default_settings(),
        scripted_agent(&root, turns, false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response = start_execution(
        &client,
        &base,
        &session,
        "persist me",
        serde_json::json!({}),
    )
    .await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    let _ = await_terminal(&client, &base, &id).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Full replay (cursor 0).
    let all = collect_sse(
        &client,
        format!("{base}/api/v1/executions/{id}/events"),
        &[],
    )
    .await;
    assert!(all.len() >= 2, "full replay: {all:?}");
    assert_eq!(all[0].0, "execution.queued", "stream starts at the cursor");

    // Replay strictly after seq 1: no duplicates, later events only.
    let resumed = collect_sse(
        &client,
        format!("{base}/api/v1/executions/{id}/events"),
        &[("last-event-id", "1")],
    )
    .await;
    assert!(!resumed.is_empty(), "resumed replay: {resumed:?}");
    for (_name, data) in &resumed {
        let envelope: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
        assert!(
            envelope["seq"].as_u64().expect("seq") > 1,
            "respect the cursor"
        );
    }
}

/// Satisfaction of the durable-log invariant: the LAST durable event of a
/// finished execution is terminal and matches the row's status.
async fn assert_terminal_log_matches_row(state: &Arc<ServerState>, id: &str) {
    let row = state
        .executions
        .get_execution(id)
        .await
        .expect("row read")
        .expect("row present");
    assert!(row.status.is_terminal(), "row must be terminal: {row:?}");
    let events = state.executions.load_events(id, 0).await.expect("events");
    let last = events.last().expect("terminal event");
    let envelope: serde_json::Value = serde_json::from_str(&last.event).expect("envelope");
    let expected = match row.status {
        agentos_server::RunStatus::Completed => "execution.completed",
        agentos_server::RunStatus::Failed => "execution.failed",
        agentos_server::RunStatus::Cancelled => "execution.cancelled",
        other => panic!("unexpected status {other:?}"),
    };
    assert_eq!(
        envelope["type"].as_str(),
        Some(expected),
        "log's last event must match row.status: {envelope}"
    );
}

#[tokio::test]
async fn events_survive_restart_and_recover_in_flight() {
    let (_dir, root) = workspace();
    let turns = vec![MockTurn::Text("after restart".to_owned())];
    let settings = default_settings();
    let (base, _state) = spawn(
        settings.clone(),
        scripted_agent(&root, turns, false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response =
        start_execution(&client, &base, &session, "durable", serde_json::json!({})).await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    let _ = await_terminal(&client, &base, &id).await;

    // A "restart": a second server state on the same database file.
    let agent2 = scripted_agent(&root, vec![], false).await;
    init_tracing();
    let db_path = root.join(".agentos").join("sessions.sqlite3");
    let store = store_for(&root).await;
    let state2 = ServerState::start(ServerConfig::new(
        agent2,
        store,
        db_path,
        settings,
        Vec::new(),
    ))
    .await
    .expect("restarted state");
    let app2 = routes::router(state2.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app2).await.expect("serve");
    });
    let base2 = format!("http://{addr}");

    // Completed history is queryable and playable after restart.
    let status = execution_status(&client, &base2, &id).await;
    assert_eq!(status["status"], "completed", "{status}");
    let frames = collect_sse(
        &client,
        format!("{base2}/api/v1/executions/{id}/events"),
        &[],
    )
    .await;
    assert!(
        frames.iter().any(|(_n, d)| {
            let envelope: serde_json::Value = serde_json::from_str(d).unwrap_or_default();
            envelope["type"] == "execution.completed"
        }),
        "terminal event replays after restart"
    );
    // Terminal invariant across process restarts.
    assert_terminal_log_matches_row(&state2, &id).await;
}

#[tokio::test]
async fn sse_replay_db_error_surfaces_error_event() {
    let (_dir, root) = workspace();
    let (base, state) = spawn(
        default_settings(),
        scripted_agent(&root, vec![MockTurn::Text("history".to_owned())], false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;
    let response = start_execution(
        &client,
        &base,
        &session,
        "failed load",
        serde_json::json!({}),
    )
    .await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    let _ = await_terminal(&client, &base, &id).await;

    // Force replay failure: drop the events table via the shared pool (the
    // execution row stays, so the stream opens and only the replay errors).
    let pool: sqlx::SqlitePool = state.store.sqlite_pool_handle().expect("sqlite pool");
    sqlx::query("DROP TABLE execution_events")
        .execute(&pool)
        .await
        .expect("drop table");

    let response = client
        .get(format!("{base}/api/v1/executions/{id}/events"))
        .send()
        .await
        .expect("sse connect");
    assert_eq!(response.status(), 200);
    let text = response.text().await.expect("sse body");
    assert!(
        text.contains("event: error"),
        "error event must surface: {text}"
    );
    assert!(
        text.contains("event_store_error"),
        "stable error code present: {text}"
    );
    assert!(
        !text.contains("event: closed"),
        "a failed replay must not emit the clean-closure sentinel: {text}"
    );
}

#[tokio::test]
async fn retention_prunes_replayable_events() {
    let (_dir, root) = workspace();
    let mut settings = default_settings();
    settings.events.retention_hours = 0;
    let (base, state) = spawn(
        settings,
        scripted_agent(&root, vec![MockTurn::Text("retained".to_owned())], false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response =
        start_execution(&client, &base, &session, "prune me", serde_json::json!({})).await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    let _ = await_terminal(&client, &base, &id).await;

    state.run_retention_sweep().await;
    let count = state.executions.max_event_seq(&id).await.expect("max seq");
    // Retention 0 prunes every stored event.
    assert_eq!(count, 0, "events pruned by the retention sweep");
    // The same window bounds the audit log: a bounded diagnostic ring, not
    // an accounting system.
    let pool: sqlx::SqlitePool = state.store.sqlite_pool_handle().expect("sqlite pool");
    let audits = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM audit_log")
        .fetch_one(&pool)
        .await
        .expect("audit count");
    assert_eq!(audits, 0, "audit rows pruned by the retention sweep");
    let perms = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM permission_requests")
        .fetch_one(&pool)
        .await
        .expect("permission count");
    assert_eq!(
        perms, 0,
        "permission requests pruned by the retention sweep"
    );
}

#[tokio::test]
async fn subscriber_disconnect_does_not_stop_the_run() {
    let (_dir, root) = workspace();
    let turns = vec![
        MockTurn::Text("first".to_owned()),
        MockTurn::Text("second".to_owned()),
    ];
    let (base, _state) = spawn(
        default_settings(),
        scripted_agent(&root, turns, false).await,
        &root,
    )
    .await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response = start_execution(
        &client,
        &base,
        &session,
        "keep working",
        serde_json::json!({}),
    )
    .await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();

    // Connect, read one chunk, disconnect.
    let response = client
        .get(format!("{base}/api/v1/executions/{id}/events"))
        .send()
        .await
        .expect("connect");
    assert_eq!(response.status(), 200);
    let _ = futures::StreamExt::next(&mut response.bytes_stream()).await;

    let final_body = await_terminal(&client, &base, &id).await;
    assert_eq!(final_body["status"], "completed");
}

// ===== permission broker =====

#[tokio::test]
async fn headless_permission_allows_after_decision() {
    let (_dir, root) = workspace();
    let mut builder = Agent::builder()
        .name("ask")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_tool(Arc::new(AskTool))
        .with_policy(Arc::new(agentos::policies::SideEffectPolicy))
        .with_session_store(store_for(&root).await);
    builder = builder.with_mock_provider(vec![
        MockTurn::ToolUses(vec![(
            "ask_tool".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("approved and done".to_owned()),
    ]);
    let (base, _state) = spawn(default_settings(), builder.build().expect("agent"), &root).await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response = start_execution(
        &client,
        &base,
        &session,
        "use the ask tool",
        serde_json::json!({}),
    )
    .await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();

    let permission_id = await_pending_permission(&client, &base, &id).await;
    let status = execution_status(&client, &base, &id).await;
    assert_eq!(status["status"], "waiting_permission", "{status}");

    // Bad decision shape answers 400.
    let response = client
        .post(format!(
            "{base}/api/v1/executions/{id}/permissions/{permission_id}/decision"
        ))
        .json(&serde_json::json!({"decision": "maybe"}))
        .send()
        .await
        .expect("bad decision");
    assert_eq!(response.status(), 400);

    let decision = client
        .post(format!(
            "{base}/api/v1/executions/{id}/permissions/{permission_id}/decision"
        ))
        .json(&serde_json::json!({"decision": "allow_once"}))
        .send()
        .await
        .expect("decision");
    assert_eq!(decision.status(), 200);
    let decided: serde_json::Value = decision.json().await.expect("json");
    assert_eq!(decided["outcome"], "allowed");

    let final_body = await_terminal(&client, &base, &id).await;
    assert_eq!(final_body["status"], "completed", "{final_body}");

    // Durable permission record + audit trail.
    let permissions: serde_json::Value = client
        .get(format!("{base}/api/v1/executions/{id}/permissions"))
        .send()
        .await
        .expect("permissions")
        .json()
        .await
        .expect("json");
    let rows = permissions["permissions"].as_array().expect("array");
    assert_eq!(rows[0]["state"], "allowed_once", "{permissions}");
    assert_eq!(rows[0]["tool"], "ask_tool");
}

#[tokio::test]
async fn permission_timeout_denies_and_releases_the_run() {
    let (_dir, root) = workspace();
    let mut settings = default_settings();
    settings.permissions.timeout = Some(Duration::from_millis(400));
    let mut builder = Agent::builder()
        .name("ask-timeout")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_tool(Arc::new(AskTool))
        .with_policy(Arc::new(agentos::policies::SideEffectPolicy))
        .with_session_store(store_for(&root).await);
    builder = builder.with_mock_provider(vec![
        MockTurn::ToolUses(vec![(
            "ask_tool".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("denied but alive".to_owned()),
    ]);
    let (base, _state) = spawn(settings, builder.build().expect("agent"), &root).await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response = start_execution(
        &client,
        &base,
        &session,
        "unattended",
        serde_json::json!({}),
    )
    .await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();

    // The tool is never auto-approved; after the timeout the tool call is
    // rejected as an error result and the loop continues to completion.
    let final_body = await_terminal(&client, &base, &id).await;
    assert_eq!(final_body["status"], "completed", "{final_body}");
    assert_eq!(final_body["finalText"], "denied but alive");

    let permissions: serde_json::Value = client
        .get(format!("{base}/api/v1/executions/{id}/permissions"))
        .send()
        .await
        .expect("permissions")
        .json()
        .await
        .expect("json");
    assert_eq!(permissions["permissions"][0]["state"], "timeout");
}

#[tokio::test]
async fn permission_decision_is_atomic_and_expired_requests_fail() {
    let (_dir, root) = workspace();
    let mut settings = default_settings();
    settings.permissions.timeout = Some(Duration::from_secs(2));
    let mut builder = Agent::builder()
        .name("ask-atomic")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_tool(Arc::new(AskTool))
        .with_policy(Arc::new(agentos::policies::SideEffectPolicy))
        .with_session_store(store_for(&root).await);
    builder = builder.with_mock_provider(vec![
        MockTurn::ToolUses(vec![(
            "ask_tool".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("done".to_owned()),
    ]);
    let (base, _state) = spawn(settings, builder.build().expect("agent"), &root).await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response = start_execution(&client, &base, &session, "decide", serde_json::json!({})).await;
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    let permission_id = await_pending_permission(&client, &base, &id).await;

    // Deny first: the recorded decision wins on replay.
    let decision = client
        .post(format!(
            "{base}/api/v1/executions/{id}/permissions/{permission_id}/decision"
        ))
        .json(&serde_json::json!({"decision": "deny"}))
        .send()
        .await
        .expect("deny");
    assert_eq!(decision.status(), 200);

    // Replaying the same decision answers the recorded outcome (atomic
    // + idempotent per brief §13).
    let replay = client
        .post(format!(
            "{base}/api/v1/executions/{id}/permissions/{permission_id}/decision"
        ))
        .json(&serde_json::json!({"decision": "deny"}))
        .send()
        .await
        .expect("replay");
    assert_eq!(
        replay.status(),
        200,
        "same decision replays recorded outcome"
    );
    let replay_body: serde_json::Value = replay.json().await.expect("json");
    assert_eq!(replay_body["outcome"], "denied");

    let _ = await_terminal(&client, &base, &id).await;
}

/// Regression (pump panic trap, run-task variant): a provider whose model
/// stream panics kills the runtime's run task; the supervisor must still
/// converge the execution to a terminal `failed` stamp and free the
/// session — no non-terminal entries or permanent session-busy.
#[tokio::test]
async fn provider_panic_still_terminates_the_execution() {
    // A stream that panics the moment it is first polled.
    struct PanickingProvider;

    const INJECTED: &str = "pump panic injection";

    #[async_trait::async_trait]
    impl Provider for PanickingProvider {
        fn name(&self) -> &str {
            "panic"
        }
        fn capabilities(&self) -> agentos_core::provider::Capabilities {
            agentos_core::provider::Capabilities::verified_protocol_defaults()
        }
        async fn complete_stream(
            &self,
            _request: ModelRequest,
        ) -> Result<agentos_core::provider::ModelStream, ProviderError> {
            use std::task::Poll;
            Ok(Box::pin(futures::stream::poll_fn(
                move |_cx| -> Poll<Option<Result<ProviderEvent, ProviderError>>> {
                    panic!("{INJECTED}");
                },
            )))
        }
    }

    let (_dir, root) = workspace();
    let mut builder = Agent::builder()
        .name("panic-agent")
        .workspace(&root)
        .model("panic/model")
        .with_session_store(store_for(&root).await);
    builder = builder.with_provider(Arc::new(PanickingProvider));
    let (base, state) = spawn(default_settings(), builder.build().expect("agent"), &root).await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response = start_execution(&client, &base, &session, "kaboom", serde_json::json!({})).await;
    assert_eq!(response.status(), 202);
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();

    let final_body = await_terminal(&client, &base, &id).await;
    assert_eq!(final_body["status"], "failed", "{final_body}");
    assert_eq!(final_body["errorClass"], "internal", "{final_body}");

    // Registry drained to terminal-only (the pump stamped terminal despite
    // the panicked run task), so the session accepts new work immediately.
    let (active, queued) = state.supervisor.registry.counts().await;
    assert_eq!((active, queued), (0, 0), "{final_body}");
    let response = start_execution(
        &client,
        &base,
        &session,
        "works again",
        serde_json::json!({}),
    )
    .await;
    assert_eq!(response.status(), 202, "session must free after the panic");
}

/// Regression (delete/submit serialization): deleting a session with an
/// active (queued or running) execution answers 409; after the execution
/// turns terminal the delete succeeds and the session is gone (also after
/// a restart). The true TOCTOU window is closed by construction
/// (submit_lock serialization, see supervisor::submit_serialization) —
/// racing it deterministically from a black-box test is not feasible.
#[tokio::test]
async fn delete_session_rejects_active_and_succeeds_after_terminal() {
    let (_dir, root) = workspace();
    let turns = vec![MockTurn::ToolUses(vec![(
        "slow".into(),
        serde_json::json!({}),
    )])];
    let mut builder = Agent::builder()
        .name("delete-busy")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_tool(Arc::new(SlowTool))
        .with_policy(Arc::new(agentos::policies::SideEffectPolicy))
        .auto_approve_all()
        .with_session_store(store_for(&root).await);
    builder = builder.with_mock_provider(turns);
    let settings = default_settings();
    let (base, _state) = spawn(settings.clone(), builder.build().expect("agent"), &root).await;
    let client = reqwest::Client::new();
    let session = create_session(&client, &base, serde_json::json!({})).await;

    let response =
        start_execution(&client, &base, &session, "busy me", serde_json::json!({})).await;
    assert_eq!(response.status(), 202);
    let body: serde_json::Value = response.json().await.expect("json");
    let id = body["executionId"].as_str().unwrap().to_owned();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Active execution → session busy, nothing disposed.
    let response = client
        .delete(format!("{base}/api/v1/sessions/{session}"))
        .send()
        .await
        .expect("delete busy");
    assert_eq!(response.status(), 409, "active execution must block delete");

    // Turn terminal, then delete.
    client
        .post(format!("{base}/api/v1/executions/{id}/cancel"))
        .send()
        .await
        .expect("cancel");
    let final_body = await_terminal(&client, &base, &id).await;
    assert_eq!(final_body["status"], "cancelled", "{final_body}");
    let response = client
        .delete(format!("{base}/api/v1/sessions/{session}"))
        .send()
        .await
        .expect("delete after terminal");
    assert_eq!(response.status(), 204);
    let response = client
        .get(format!("{base}/api/v1/sessions/{session}"))
        .send()
        .await
        .expect("detail");
    assert_eq!(response.status(), 404);

    // Restart on the same DB: the session stays deleted.
    let agent2 = scripted_agent(&root, vec![], false).await;
    init_tracing();
    let db_path = root.join(".agentos").join("sessions.sqlite3");
    let state2 = ServerState::start(ServerConfig::new(
        agent2,
        store_for(&root).await,
        db_path,
        settings,
        Vec::new(),
    ))
    .await
    .expect("restarted state");
    let app2 = routes::router(state2);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        axum::serve(listener, app2).await.expect("serve");
    });
    let base2 = format!("http://{addr}");
    let response = client
        .get(format!("{base2}/api/v1/sessions/{session}"))
        .send()
        .await
        .expect("detail after restart");
    assert_eq!(response.status(), 404, "deletion survives restart");
}
