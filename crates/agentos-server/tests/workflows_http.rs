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
use futures::StreamExt;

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

#[tokio::test]
async fn cancel_over_http_ends_a_workflow_parked_on_an_approval() {
    init_tracing();
    let dir = tempfile::tempdir().expect("tmp");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("repo dir");
    git(&repo_root, &["init", "-qb", "main"]);
    std::fs::write(repo_root.join("README.md"), "base\n").expect("readme");
    git(&repo_root, &["add", "."]);
    git(&repo_root, &["commit", "-qm", "init"]);

    let (url, state) = spawn(dir.path(), true).await;
    let scripts = std::collections::HashMap::from([
        ("dev".to_owned(), dev_script()),
        ("rev".to_owned(), reviewer_script()),
    ]);
    let plan: WorkflowPlan = serde_json::from_str(PLAN).expect("plan");
    let mut config = EngineConfig::new(repo_root.to_path_buf());
    config.mock_scripts = Some(Arc::new(scripts));
    // A long poll: only the cancel can end the wait promptly.
    config.approvals = Arc::new(PollingApprovals {
        store: state.workflows.store.clone(),
        poll: std::time::Duration::from_secs(30),
    });
    let id = state
        .workflows
        .start_with_config(&serde_json::json!(TEAM), plan, config)
        .await
        .expect("workflow starts");
    let id_text = id.to_string();

    // Wait for the parked delivery approval.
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
        fingerprint = events
            .as_array()
            .expect("array")
            .iter()
            .find(|event| event["event"]["type"] == "approval_requested")
            .and_then(|event| event["event"]["fingerprint"].as_str())
            .map(str::to_owned);
        if fingerprint.is_some() {
            break;
        }
    }
    let fingerprint = fingerprint.expect("delivery approval requested");

    let client = reqwest::Client::new();
    let cancel = client
        .post(format!("{url}/api/v1/workflows/{id_text}/cancel"))
        .send()
        .await
        .expect("cancel");
    assert_eq!(cancel.status(), 202);

    // Terminal Cancelled well inside the 30 s approval poll.
    let detail_url = format!("{url}/api/v1/workflows/{id_text}");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    let snapshot = loop {
        let snapshot: serde_json::Value = reqwest::get(&detail_url)
            .await
            .expect("detail")
            .json()
            .await
            .expect("json");
        if snapshot["phase"] == "cancelled" {
            break snapshot;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "cancel did not end the approval wait: {snapshot}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    assert_eq!(snapshot["phase"], "cancelled");

    // Durably closed as cancelled, and gone from the pending inbox.
    let closed = state
        .workflows
        .store
        .get_approval(&id, &fingerprint)
        .await
        .expect("read")
        .expect("row")
        .decision
        .expect("closed");
    assert!(closed.cancelled && !closed.approved, "{closed:?}");
    let pending: serde_json::Value = reqwest::get(format!("{url}/api/v1/approvals"))
        .await
        .expect("approvals")
        .json()
        .await
        .expect("json");
    assert!(
        !pending.to_string().contains(&fingerprint),
        "closed approval left the inbox: {pending}"
    );

    // A late decision (either way) is refused.
    for approved in [true, false] {
        let late = client
            .post(format!(
                "{url}/api/v1/workflows/{id_text}/approvals/{fingerprint}"
            ))
            .json(&serde_json::json!({ "approved": approved }))
            .send()
            .await
            .expect("late decide");
        assert_eq!(late.status(), 409);
        let body: serde_json::Value = late.json().await.expect("json");
        assert_eq!(body["error"]["code"], "approval_cancelled", "{body}");
    }

    let events: serde_json::Value = reqwest::get(&events_url)
        .await
        .expect("events")
        .json()
        .await
        .expect("json");
    let terminal = events
        .as_array()
        .expect("array")
        .iter()
        .rev()
        .find(|event| event["event"]["type"] == "workflow_terminal")
        .expect("terminal event");
    assert_eq!(terminal["event"]["phase"], "cancelled", "{terminal}");
}

/// Collects SSE frames from the workflow event stream until the server
/// closes it. Returns `(seq, event)` pairs in delivery order.
async fn drain_sse(url: String, last_event_id: Option<u64>) -> Vec<(u64, serde_json::Value)> {
    let mut request = reqwest::Client::new().get(&url);
    if let Some(cursor) = last_event_id {
        request = request.header("last-event-id", cursor.to_string());
    }
    let response = request.send().await.expect("sse connect");
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.headers().get("content-type").expect("ct"),
        "text/event-stream",
        "SSE content type"
    );
    let mut stream = response.bytes_stream();
    let mut buffer = String::new();
    let mut frames = Vec::new();
    while let Some(chunk) = tokio::time::timeout(std::time::Duration::from_secs(30), stream.next())
        .await
        .ok()
        .flatten()
    {
        buffer.push_str(&String::from_utf8_lossy(&chunk.expect("chunk")));
        // Frames separate on a blank line; parse complete ones.
        while let Some(boundary) = buffer.find("\n\n") {
            let frame_text: String = buffer.drain(..boundary + 2).collect();
            let mut data_lines = Vec::new();
            for line in frame_text.lines() {
                if let Some(data) = line.strip_prefix("data: ") {
                    data_lines.push(data);
                }
            }
            if data_lines.is_empty() {
                continue; // heartbeat comment
            }
            let payload: serde_json::Value =
                serde_json::from_str(&data_lines.join("\n")).expect("frame json");
            frames.push((
                payload["seq"].as_u64().expect("seq"),
                payload["event"].clone(),
            ));
        }
    }
    frames
}

/// The workflow SSE stream (`/events/stream`): live tail from subscribe
/// time, sequence-deduped frames, Last-Event-ID reconnection replay, and
/// clean closure on the terminal event.
#[tokio::test]
async fn workflow_event_stream_replays_and_tails() {
    init_tracing();
    let dir = tempfile::tempdir().expect("tmp");
    let repo_root = dir.path().join("repo");
    std::fs::create_dir_all(&repo_root).expect("repo dir");
    git(&repo_root, &["init", "-qb", "main"]);
    std::fs::write(repo_root.join("README.md"), "base\n").expect("readme");
    git(&repo_root, &["add", "."]);
    git(&repo_root, &["commit", "-qm", "init"]);

    let (url, state) = spawn(dir.path(), true).await;

    // Engine that parks on the `deliver` approval so the stream has a
    // live phase to tail.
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
    let stream_url = format!("{url}/api/v1/workflows/{id_text}/events/stream");

    // Subscribe while the workflow runs. The stream must deliver at
    // least the replayed prefix and then the live approval-decision and
    // terminal frames once the operator approves below.
    let stream_task = tokio::spawn(drain_sse(stream_url.clone(), None));

    // Wait for the durable approval request, then approve over HTTP.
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
    reqwest::Client::new()
        .post(format!(
            "{url}/api/v1/workflows/{id_text}/approvals/{fingerprint}"
        ))
        .json(&serde_json::json!({ "approved": true }))
        .send()
        .await
        .expect("approve");

    let frames = tokio::time::timeout(std::time::Duration::from_secs(60), stream_task)
        .await
        .expect("stream finishes")
        .expect("join");
    assert!(!frames.is_empty(), "stream delivered frames");
    let types: Vec<&str> = frames
        .iter()
        .map(|(_, e)| e["type"].as_str().unwrap_or_default())
        .collect();
    assert!(
        types.contains(&"workflow_started"),
        "workflow_started replayed: {types:?}"
    );
    let last = frames.last().expect("frames");
    assert_eq!(
        last.1["type"], "workflow_terminal",
        "closes on terminal: {frames:?}"
    );
    // Strictly increasing sequences: the bus tail never duplicates a
    // replayed frame (subscribe-before-replay overlap is deduped). Gaps
    // are legal — the counter is shared with transitions/messages audit
    // streams.
    for pair in frames.windows(2) {
        assert!(pair[1].0 > pair[0].0, "seq monotonic: {frames:?}");
    }
    assert!(types.contains(&"approval_decided"), "live tail: {types:?}");

    // Reconnection: Last-Event-ID replays only frames after the cursor,
    // and a finished workflow's stream closes cleanly after the replay.
    let resume_cursor = frames[frames.len() / 2].0;
    let resumed = drain_sse(stream_url, Some(resume_cursor)).await;
    assert!(!resumed.is_empty(), "resume replays the tail");
    assert!(resumed[0].0 > resume_cursor, "replay starts after cursor");
    assert_eq!(
        resumed.last().expect("frames").1["type"],
        "workflow_terminal",
        "terminal replayed on resume"
    );
}
