use std::path::{Path, PathBuf};
use std::sync::Arc;

use agentos::Agent;
use agentos::prelude::*;
use agentos::session::SessionStore;
use agentos_server::{ServerState, routes};

/// Tool that never completes; used to exercise cancellation.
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

async fn store_for(root: &Path) -> Arc<dyn SessionStore> {
    Arc::new(
        agentos::session::sqlite::SqliteSessionStore::open(
            &root.join(".agentos").join("sessions.sqlite3"),
        )
        .await
        .expect("store"),
    )
}

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = std::fs::canonicalize(dir.path()).expect("canonicalize");
    std::fs::write(root.join("README.md"), "server-test-workspace").expect("readme");
    (dir, root)
}

/// Spawns the API server on a random loopback port. When `slow_tool` is
/// set, a never-completing tool is registered and the scripted first run
/// calls it (for cancellation tests).
async fn spawn_server(
    api_key: Option<String>,
    slow_tool: bool,
) -> (
    String,
    tempfile::TempDir,
    std::sync::Arc<agentos_server::ServerState>,
) {
    let (dir, root) = workspace();
    let turns = if slow_tool {
        vec![MockTurn::ToolUses(vec![(
            "slow".into(),
            serde_json::json!({}),
        )])]
    } else {
        vec![
            MockTurn::ToolUses(vec![(
                "read_file".into(),
                serde_json::json!({"path": "README.md"}),
            )]),
            MockTurn::Text("explanation ready".to_owned()),
        ]
    };
    let mut builder = Agent::builder()
        .name("server-agent")
        .workspace(&root)
        .model("mock/server")
        .with_default_tools()
        .with_mock_provider(turns)
        .with_policy(Arc::new(agentos::policies::AllowAll))
        .auto_approve_all();
    if slow_tool {
        builder = builder.with_tool(Arc::new(SlowTool));
    }
    let db_path = root.join(".agentos").join("sessions.sqlite3");
    let store = store_for(&root).await;
    // One SQLite store shared by the agent and the session endpoints —
    // the same instance the CLI serves with (single-pool server mode).
    let agent = builder
        .with_session_store(store.clone())
        .build()
        .expect("agent");
    let settings = agentos_server::ServerSettings {
        api_key,
        ..agentos_server::ServerSettings::default()
    };
    let state = ServerState::start(agentos_server::ServerConfig::new(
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
    (format!("http://{addr}"), dir, state)
}

#[tokio::test]
async fn health_reports_ok() {
    let (base, _dir, _state) = spawn_server(None, false).await;
    let response = reqwest::get(format!("{base}/v1/health"))
        .await
        .expect("request");
    assert_eq!(response.status(), 200);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn metrics_expose_prometheus_counters_after_a_run() {
    let (base, _dir, _state) = spawn_server(None, false).await;
    let client = reqwest::Client::new();

    // Baseline snapshot text.
    let before = reqwest::get(format!("{base}/v1/metrics"))
        .await
        .expect("metrics")
        .text()
        .await
        .expect("text");
    assert!(before.contains("agentos_runs_started_total"));

    // Create session + run.
    let response = client
        .post(format!("{base}/v1/sessions"))
        .json(&serde_json::json!({"title": "metrics"}))
        .send()
        .await
        .expect("create");
    let session: serde_json::Value = response.json().await.expect("json");
    let session_id = session["id"].as_str().expect("id").to_owned();
    let response = client
        .post(format!("{base}/v1/sessions/{session_id}/runs"))
        .json(&serde_json::json!({"prompt": "explain the repo"}))
        .send()
        .await
        .expect("start run");
    let run: serde_json::Value = response.json().await.expect("json");
    let run_id = run["id"].as_str().expect("run id").to_owned();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(65);
    while std::time::Instant::now() < deadline {
        let body: serde_json::Value = client
            .get(format!("{base}/v1/runs/{run_id}"))
            .send()
            .await
            .expect("status")
            .json()
            .await
            .expect("json");
        if body["status"] != "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let after = reqwest::get(format!("{base}/v1/metrics"))
        .await
        .expect("metrics")
        .text()
        .await
        .expect("text");
    // Counters advanced: a run and a tool call got counted.
    let extract = |text: &str, needle: &str| -> u64 {
        text.lines()
            .find(|line| line.starts_with(needle) && !line.starts_with('#'))
            .and_then(|line| line.split_whitespace().nth(1))
            .and_then(|n| n.parse().ok())
            .unwrap_or(0)
    };
    let before_runs = extract(&before, "agentos_runs_completed_total");
    let after_runs = extract(&after, "agentos_runs_completed_total");
    let after_tools = extract(&after, "agentos_tool_calls_total");
    assert!(after_runs > before_runs, "run counter must advance");
    assert!(after_tools >= 1, "tool call counter must advance: {after}");
}

#[tokio::test]
async fn metrics_gauges_reflect_an_active_execution() {
    let (base, _dir, state) = spawn_server(None, true).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/sessions"))
        .json(&serde_json::json!({"title": "gauges"}))
        .send()
        .await
        .expect("create session");
    let session: serde_json::Value = response.json().await.expect("json");
    let session_id = session["id"].as_str().expect("id").to_owned();
    let response = client
        .post(format!("{base}/v1/sessions/{session_id}/runs"))
        .json(&serde_json::json!({"prompt": "use the slow tool"}))
        .send()
        .await
        .expect("start run");
    let run: serde_json::Value = response.json().await.expect("json");
    let run_id = run["id"].as_str().expect("run id").to_owned();

    // Wait until the run is in flight (the never-completing tool keeps it
    // active), then scrape and read the gauges.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(35);
    while std::time::Instant::now() < deadline {
        let body: serde_json::Value = client
            .get(format!("{base}/v1/runs/{run_id}"))
            .send()
            .await
            .expect("status")
            .json()
            .await
            .expect("json");
        if body["status"] == "running" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let text = client
        .get(format!("{base}/v1/metrics"))
        .send()
        .await
        .expect("metrics")
        .text()
        .await
        .expect("text");
    // All four gauge lines must render with a TYPE entry (label-free).
    for name in [
        "agentos_executions_active",
        "agentos_executions_queued",
        "agentos_event_subscribers_active",
        "agentos_ws_connections",
    ] {
        assert!(text.contains(&format!("# TYPE {name} gauge\n")), "{text}");
        assert!(
            text.lines()
                .any(|line| line.starts_with(format!("{name} ").as_str())),
            "{text}"
        );
    }
    // The server's own supervision state must show the run in flight.
    let (active, queued) = state.supervisor.registry.counts().await;
    assert!(active + queued >= 1, "run must be in flight: {text}");

    // Unstick the never-completing run so the server task winds down.
    let _ = client
        .post(format!("{base}/v1/runs/{run_id}/cancel"))
        .send()
        .await;
}

#[tokio::test]
async fn session_then_run_lifecycle() {
    let (base, _dir, _state) = spawn_server(None, false).await;
    let client = reqwest::Client::new();

    // Create session.
    let response = client
        .post(format!("{base}/v1/sessions"))
        .json(&serde_json::json!({"title": "server test"}))
        .send()
        .await
        .expect("create session");
    assert_eq!(response.status(), 200);
    let session: serde_json::Value = response.json().await.expect("session json");
    let session_id = session["id"].as_str().expect("id").to_owned();

    // Start run.
    let response = client
        .post(format!("{base}/v1/sessions/{session_id}/runs"))
        .json(&serde_json::json!({"prompt": "explain the repo"}))
        .send()
        .await
        .expect("start run");
    assert_eq!(response.status(), 200);
    let run: serde_json::Value = response.json().await.expect("run json");
    let run_id = run["id"].as_str().expect("run id").to_owned();

    // Poll to completion.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(65);
    let mut final_json: Option<serde_json::Value> = None;
    while std::time::Instant::now() < deadline {
        let response = client
            .get(format!("{base}/v1/runs/{run_id}"))
            .send()
            .await
            .expect("run status");
        let body: serde_json::Value = response.json().await.expect("json");
        if body["status"] == "completed" || body["status"] == "failed" {
            final_json = Some(body);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    let final_json = final_json.expect("run must finish");
    assert_eq!(final_json["status"], "completed", "{final_json}");
    assert_eq!(final_json["text"], "explanation ready");
    assert_eq!(final_json["session_id"], session_id.as_str());

    // Session detail includes persisted messages.
    let response = client
        .get(format!("{base}/v1/sessions/{session_id}"))
        .send()
        .await
        .expect("detail");
    assert_eq!(response.status(), 200);
    let detail: serde_json::Value = response.json().await.expect("json");
    let count = detail["session"]["message_count"].as_u64().expect("count");
    assert!(count >= 4, "conversation persisted: {count}");
}

#[tokio::test]
async fn sse_stream_delivers_replay_and_closure() {
    let (base, _dir, _state) = spawn_server(None, false).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/sessions"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("create session");
    let session: serde_json::Value = response.json().await.expect("json");
    let session_id = session["id"].as_str().unwrap().to_owned();

    let response = client
        .post(format!("{base}/v1/sessions/{session_id}/runs"))
        .json(&serde_json::json!({"prompt": "go"}))
        .send()
        .await
        .expect("start run");
    let run: serde_json::Value = response.json().await.expect("json");
    let run_id = run["id"].as_str().unwrap().to_owned();

    // Give the run time to complete, then subscribe late: the replay buffer
    // must still deliver the full event set.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let response = client
        .get(format!("{base}/v1/runs/{run_id}/events"))
        .send()
        .await
        .expect("events");
    let text = response.text().await.expect("sse body");
    assert!(text.contains("event: run_started"), "{text}");
    assert!(
        text.contains("tool_execution_completed") || text.contains("tool_call_requested"),
        "{text}"
    );
    assert!(text.contains("event: run_completed"), "{text}");
    assert!(text.contains("event: closed"), "{text}");
}

#[tokio::test]
async fn cancel_terminates_a_running_run() {
    let (base, _dir, _state) = spawn_server(None, true).await;
    let client = reqwest::Client::new();

    let response = client
        .post(format!("{base}/v1/sessions"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("create session");
    let session: serde_json::Value = response.json().await.expect("json");
    let session_id = session["id"].as_str().unwrap();

    let response = client
        .post(format!("{base}/v1/sessions/{session_id}/runs"))
        .json(&serde_json::json!({"prompt": "run slow"}))
        .send()
        .await
        .expect("start run");
    let run: serde_json::Value = response.json().await.expect("json");
    let run_id = run["id"].as_str().unwrap().to_owned();

    // Let it enter the slow tool, then cancel.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let response = client
        .post(format!("{base}/v1/runs/{run_id}/cancel"))
        .send()
        .await
        .expect("cancel");
    assert_eq!(response.status(), 202);

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut status = String::new();
    while std::time::Instant::now() < deadline {
        let response = client
            .get(format!("{base}/v1/runs/{run_id}"))
            .send()
            .await
            .expect("status");
        let body: serde_json::Value = response.json().await.expect("json");
        status = body["status"].as_str().unwrap().to_owned();
        if status == "cancelled" || status == "failed" || status == "completed" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(status, "cancelled", "run must end via cancellation");
}

#[tokio::test]
async fn error_envelope_shape() {
    let (base, _dir, _state) = spawn_server(None, false).await;
    let client = reqwest::Client::new();

    // Invalid id.
    let response = client
        .get(format!("{base}/v1/runs/bogus"))
        .send()
        .await
        .expect("get");
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "invalid_id");

    // Unknown session on run start.
    let response = client
        .post(format!("{base}/v1/sessions/{}/runs", uuid::Uuid::now_v7()))
        .json(&serde_json::json!({"prompt": "x"}))
        .send()
        .await
        .expect("start");
    assert_eq!(response.status(), 404);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "not_found");

    // Empty prompt.
    let response = client
        .post(format!("{base}/v1/sessions"))
        .json(&serde_json::json!({}))
        .send()
        .await
        .expect("create");
    let session: serde_json::Value = response.json().await.expect("json");
    let id = session["id"].as_str().unwrap();
    let response = client
        .post(format!("{base}/v1/sessions/{id}/runs"))
        .json(&serde_json::json!({"prompt": "   "}))
        .send()
        .await
        .expect("start");
    assert_eq!(response.status(), 400);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "bad_request");
}

#[tokio::test]
async fn bearer_auth_enforced_when_configured() {
    let (base, _dir, _state) = spawn_server(Some("tokn-123".into()), false).await;
    let client = reqwest::Client::new();

    let response = client
        .get(format!("{base}/v1/sessions"))
        .send()
        .await
        .expect("no auth");
    assert_eq!(response.status(), 401);
    let body: serde_json::Value = response.json().await.expect("json");
    assert_eq!(body["error"]["code"], "unauthorized");

    let response = client
        .get(format!("{base}/v1/sessions"))
        .header("authorization", "Bearer tokn-123")
        .send()
        .await
        .expect("with auth");
    assert_eq!(response.status(), 200);
}

#[tokio::test]
async fn tools_endpoint_lists_registered_tools() {
    let (base, _dir, _state) = spawn_server(None, false).await;
    let response = reqwest::get(format!("{base}/v1/tools")).await.expect("get");
    assert_eq!(response.status(), 200);
    let tools: serde_json::Value = response.json().await.expect("json");
    let names: Vec<&str> = tools
        .as_array()
        .expect("array")
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"read_file"));
    assert!(names.contains(&"list_files"));
}
