//! Workflow HTTP surface (v0.10 §5): a real server on an ephemeral
//! loopback port drives a real workflow engine (scripted offline
//! provider), approvals are decided over HTTP, the durable event log
//! replays in order, and snapshot/list endpoints expose delivered
//! state.

use std::path::Path;
use std::sync::Arc;

use agentos::MockTurn;
use agentos::session::memory::MemoryStore;
use agentos_server::{ServerConfig, ServerSettings, ServerState, routes};
use agentos_team::approvals::PollingApprovals;
use agentos_team::{EngineConfig, WorkflowPlan};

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

/// Full server on an ephemeral loopback port.
async fn spawn(root: &Path, git_repo: bool) -> (String, Arc<ServerState>) {
    std::fs::write(root.join("workspace-guard.txt"), "server workflow test").expect("guard");
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root)
        .model("mock/text")
        .with_mock_provider(vec![MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let store = Arc::new(MemoryStore::new());
    let db_path = root.join(".agentos").join("executions.sqlite3");
    let state = ServerState::start(ServerConfig::new(
        agent,
        store,
        db_path,
        ServerSettings::default(),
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
    let _ = git_repo;
    (format!("http://{addr}"), state)
}

fn git(dir: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_AUTHOR_NAME", "e2e")
        .env("GIT_AUTHOR_EMAIL", "e2e@t")
        .env("GIT_COMMITTER_NAME", "e2e")
        .env("GIT_COMMITTER_EMAIL", "e2e@t")
        .output()
        .expect("git");
    assert!(output.status.success(), "git {args:?} failed");
}

const TEAM: &str = r#"{
  "name": "server-team",
  "defaultModel": "mock/x",
  "agents": [
    { "name": "dev", "role": "developer", "isolation": "git_worktree",
      "permissions": ["write_file", "git_commit", "read_file", "list_files"] },
    { "name": "rev", "role": "reviewer", "isolation": "shared" }
  ],
  "workflow": { "maxConcurrent": 2, "reworkRounds": 1,
    "approvals": ["deliver"] },
  "gates": [
    { "name": "marker", "type": "shell",
      "command": "test -f artifacts/done.md", "timeoutSecs": 30 }
  ]
}"#;

const PLAN: &str = r#"{
  "goal": "implement the feature",
  "tasks": [
    {"id":"t1","title":"implement","description":"produce artifacts/done.md","role":"developer",
     "acceptanceCriteria":["artifacts/done.md exists with delivered content"]}
  ]
}"#;

fn dev_script() -> Vec<Vec<MockTurn>> {
    vec![vec![
        MockTurn::ToolUses(vec![
            (
                "write_file".to_owned(),
                serde_json::json!({"path": "artifacts/done.md", "content": "delivered\n"}),
            ),
            (
                "git_commit".to_owned(),
                serde_json::json!({"message": "task work", "add_all": true}),
            ),
        ]),
        MockTurn::Text("implementation complete".to_owned()),
    ]]
}

fn reviewer_script() -> Vec<Vec<MockTurn>> {
    vec![vec![MockTurn::Text(
        "{\"verdict\": \"pass\", \"findings\": []}".to_owned(),
    )]]
}

#[tokio::test]
async fn workflow_approval_and_events_over_http() {
    init_tracing();
    let dir = tempfile::tempdir().expect("tmp");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("repo dir");
    git(&repo_root, &["init", "-qb", "main"]);
    std::fs::write(repo_root.join("README.md"), "base\n").expect("readme");
    git(&repo_root, &["add", "."]);
    git(&repo_root, &["commit", "-qm", "init"]);

    let (url, state) = spawn(dir.path(), true).await;

    // Start: offline scripted engine through the SDK entry (mock
    // scripts never go over HTTP — they are a test/embedding aid). All
    // observe/approve interactions below go through real HTTP.
    let scripts = std::collections::HashMap::from([
        ("dev".to_owned(), dev_script()),
        ("rev".to_owned(), reviewer_script()),
    ]);
    let plan: WorkflowPlan = serde_json::from_str(PLAN).expect("plan");
    let mut config = EngineConfig::new(repo_root.to_path_buf());
    config.mock_scripts = Some(Arc::new(scripts));
    config.approvals = Arc::new(PollingApprovals {
        store: state.workflows.store.clone(),
        poll: std::time::Duration::from_millis(200),
    });
    let api = state.workflows.clone();
    let id = api
        .start_with_config(&serde_json::json!(TEAM), plan, config)
        .await
        .expect("workflow starts");
    let id_text = id.to_string();

    // Poll until the engine parks on `deliver` and publishes the
    // durable approval request.
    let detail_url = format!("{url}/api/v1/workflows/{id_text}");
    let events_url = format!("{url}/api/v1/workflows/{id_text}/events");
    let mut fingerprint = None;
    for _ in 0..300 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let events: serde_json::Value = reqwest::get(&events_url)
            .await
            .expect("events")
            .json()
            .await
            .expect("json");
        for event in events.as_array().expect("array") {
            if event["event"]["type"] == "approval_requested" {
                fingerprint = Some(
                    event["event"]["fingerprint"]
                        .as_str()
                        .expect("fp")
                        .to_owned(),
                );
            }
        }
        if fingerprint.is_some() {
            break;
        }
    }
    let fingerprint = fingerprint.expect("delivery approval requested");

    // Operator decides over HTTP: approve the delivery.
    let approve_url = format!("{url}/api/v1/workflows/{id_text}/approvals/{fingerprint}");
    let approved: serde_json::Value = reqwest::Client::new()
        .post(&approve_url)
        .json(&serde_json::json!({ "approved": true }))
        .send()
        .await
        .expect("approve")
        .json()
        .await
        .expect("approve json");
    assert_eq!(approved["approved"], true);

    // Workflow completes; the working branch advanced.
    for _ in 0..300 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let snapshot: serde_json::Value = reqwest::get(&detail_url)
            .await
            .expect("detail")
            .json()
            .await
            .expect("json");
        if snapshot["phase"].as_str() == Some("completed") {
            break;
        }
    }
    let snapshot: serde_json::Value = reqwest::get(&detail_url)
        .await
        .expect("detail")
        .json()
        .await
        .expect("json");
    assert_eq!(snapshot["phase"], "completed", "snapshot {snapshot}");
    assert_eq!(
        snapshot["tasks"][0]["state"], "completed",
        "task reached delivery: {snapshot}"
    );
    let head = std::process::Command::new("git")
        .current_dir(&repo_root)
        .args(["rev-parse", "main"])
        .output()
        .expect("head");
    let main_tip = String::from_utf8_lossy(&head.stdout).trim().to_owned();
    let integrated = snapshot["report"]["integration_tip"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !integrated.is_empty() && main_tip == integrated,
        "delivered over HTTP: main={main_tip} integrated={integrated}"
    );
    assert!(
        repo_root.join("artifacts/done.md").exists(),
        "artifacts delivered"
    );

    // Replay: the durable event log ends with the approval decision
    // and terminal completion.
    let events: serde_json::Value = reqwest::get(&events_url)
        .await
        .expect("events")
        .json()
        .await
        .expect("json");
    let event_types: Vec<&str> = events
        .as_array()
        .expect("array")
        .iter()
        .map(|e| e["event"]["type"].as_str().unwrap_or_default())
        .collect();
    assert!(
        event_types.contains(&"approval_requested"),
        "approval recorded in the audit log: {event_types:?}"
    );
    assert!(event_types.contains(&"approval_decided"), "{event_types:?}");
    assert!(
        event_types.contains(&"workflow_terminal"),
        "terminal event: {event_types:?}"
    );
}
