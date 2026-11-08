//! Provider + model registry HTTP surface (v0.12): credential masking,
//! verification classification, model-registry gating of workflow start,
//! canonical pending-approval aggregation, and field-mapped validation.

use std::path::Path;
use std::sync::Arc;

use agentos::MockProvider;
use agentos::MockTurn;
use agentos::session::memory::MemoryStore;
use agentos_server::{ServerConfig, ServerSettings, ServerState, routes};
use agentos_team::{ApprovalRequest, WorkflowId};

fn init_tracing() {
    static INIT: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    INIT.get_or_init(|| {
        let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| "warn".into());
        let _ = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new(filter))
            .with_writer(std::io::stderr)
            .try_init();
        true
    });
}

/// Full server on an ephemeral loopback port.
async fn spawn(root: &Path) -> (String, Arc<ServerState>) {
    spawn_with(root, Vec::new()).await
}

/// Full server with extra provider instances wired into the workflow
/// catalog (name + scripted turns for planner tests).
async fn spawn_with(
    root: &Path,
    providers: Vec<(&str, Vec<MockTurn>)>,
) -> (String, Arc<ServerState>) {
    let agent = agentos::Agent::builder()
        .name("server")
        .workspace(root)
        .model("mock/text")
        .with_mock_provider(vec![MockTurn::Text("unused".into())])
        .build()
        .expect("agent");
    let mut workflow_providers: Vec<(String, Arc<dyn agentos_core::provider::Provider>)> =
        Vec::new();
    for (name, turns) in providers {
        workflow_providers.push((name.to_owned(), Arc::new(MockProvider::new(turns))));
    }
    let store = Arc::new(MemoryStore::new());
    let db_path = root.join(".agentos").join("executions.sqlite3");
    let state = ServerState::start(
        ServerConfig::new(agent, store, db_path, ServerSettings::default(), Vec::new())
            .with_workflow_providers(workflow_providers),
    )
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

async fn post_json(url: &str, body: &serde_json::Value) -> reqwest::Response {
    reqwest::Client::new()
        .post(url)
        .json(body)
        .send()
        .await
        .expect("request")
}

fn provider_body() -> serde_json::Value {
    serde_json::json!({
        "name": "test-gateway",
        "kind": "openai-compatible",
        "baseUrl": "http://127.0.0.1:9/v1",
        "credential": { "apiKey": "sk-secret-9f2a4c1d" },
        "capabilities": { "modelDiscovery": true }
    })
}

#[tokio::test]
async fn provider_upsert_masks_credentials_and_lists() {
    init_tracing();
    let root = tempfile::tempdir().expect("root");
    let (url, _state) = spawn(root.path()).await;

    let response = post_json(&format!("{url}/api/v1/providers"), &provider_body()).await;
    assert_eq!(response.status(), 200, "upsert succeeds");
    let info: serde_json::Value = response.json().await.expect("json");
    assert_eq!(info["name"], "test-gateway");
    assert_eq!(info["credential"]["source"], "stored");
    let text = info.to_string();
    assert!(!text.contains("sk-secret-9f2a4c1d"), "secret never served");

    let list: serde_json::Value = reqwest::get(format!("{url}/api/v1/providers"))
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    let text = list.to_string();
    assert!(!text.contains("sk-secret-9f2a4c1d"), "secret never listed");
    assert!(
        list.to_string().contains("test-gateway"),
        "provider appears in the list"
    );
}

#[tokio::test]
async fn verification_classifies_unreachable_endpoints() {
    init_tracing();
    let root = tempfile::tempdir().expect("root");
    let (url, _state) = spawn(root.path()).await;

    let response = post_json(&format!("{url}/api/v1/providers"), &provider_body()).await;
    assert_eq!(response.status(), 200);

    let result: serde_json::Value = post_json(
        &format!("{url}/api/v1/providers/test-gateway/verify"),
        &serde_json::json!({}),
    )
    .await
    .json()
    .await
    .expect("json");
    // Port 9 on loopback refuses connections: a network failure, not auth.
    assert_eq!(result["status"], "unreachable", "classified: {result}");
    assert!(result["detail"].as_str().expect("detail").len() > 10);

    // The failure is persisted and served in the provider listing.
    let list: serde_json::Value = reqwest::get(format!("{url}/api/v1/providers"))
        .await
        .expect("list")
        .json()
        .await
        .expect("json");
    let entry = list
        .as_array()
        .expect("array")
        .iter()
        .find(|p| p["name"] == "test-gateway")
        .expect("entry")
        .clone();
    assert_eq!(entry["verification"]["status"], "unreachable");
}

#[tokio::test]
async fn model_registry_gates_workflow_start() {
    init_tracing();
    let root = tempfile::tempdir().expect("root");
    let (url, _state) = spawn(root.path()).await;

    let response = post_json(&format!("{url}/api/v1/providers"), &provider_body()).await;
    assert_eq!(response.status(), 200);

    // A disabled model entry blocks start with a corrective message.
    let entry: serde_json::Value = reqwest::Client::new()
        .put(format!("{url}/api/v1/models/registry"))
        .json(&serde_json::json!({
            "provider": "test-gateway",
            "model": "gpt-x",
            "enabled": false
        }))
        .send()
        .await
        .expect("put")
        .json()
        .await
        .expect("json");
    assert_eq!(entry["enabled"], false, "entry stored: {entry}");

    let team = serde_json::json!({
        "name": "t",
        "defaultModel": "test-gateway/gpt-x",
        "agents": [{ "name": "dev", "role": "developer" }]
    });
    let plan = serde_json::json!({
        "goal": "g",
        "tasks": [{ "id": "t1", "title": "T", "description": "d",
                    "role": "developer", "acceptanceCriteria": ["works"] }]
    });

    let start = post_json(
        &format!("{url}/api/v1/workflows"),
        &serde_json::json!({ "team": team, "plan": plan }),
    )
    .await;
    assert_eq!(start.status(), 400, "disabled model must block start");
    let body: serde_json::Value = start.json().await.expect("json");
    assert_eq!(body["error"]["code"], "model_not_ready", "{body}");

    // The validate endpoint reports the same issue with a field path,
    // and flips to ok once the model is enabled.
    let validation: serde_json::Value = post_json(
        &format!("{url}/api/v1/workflows/validate"),
        &serde_json::json!({ "team": team, "plan": plan }),
    )
    .await
    .json()
    .await
    .expect("json");
    assert_eq!(validation["ok"], false);
    assert!(
        validation.to_string().contains("model_not_ready"),
        "gating issue present: {validation}"
    );

    let enabled: serde_json::Value = reqwest::Client::new()
        .put(format!("{url}/api/v1/models/registry"))
        .json(&serde_json::json!({
            "provider": "test-gateway",
            "model": "gpt-x",
            "enabled": true
        }))
        .send()
        .await
        .expect("put")
        .json()
        .await
        .expect("json");
    assert_eq!(enabled["enabled"], true);

    let validation: serde_json::Value = post_json(
        &format!("{url}/api/v1/workflows/validate"),
        &serde_json::json!({ "team": team, "plan": plan }),
    )
    .await
    .json()
    .await
    .expect("json");
    assert_eq!(
        validation["ok"], true,
        "no blockers after enabling: {validation}"
    );

    let start = post_json(
        &format!("{url}/api/v1/workflows"),
        &serde_json::json!({ "team": team, "plan": plan, "workspace": root.path().to_str().expect("path") }),
    )
    .await;
    // The workspace is not a git repo — engine-level check; what matters
    // here is that the MODEL gate no longer blocks.
    let status = start.status();
    let body: serde_json::Value = start.json().await.expect("json");
    let code = body["error"]["code"].as_str().unwrap_or("");
    assert_ne!(code, "model_not_ready", "model gate released: {body}");
    assert!(
        status == 400 || status == 201,
        "model gate passed; remaining outcome is engine-level: {status} {body}"
    );
}

#[tokio::test]
async fn mission_proposal_drafts_team_and_plan_in_one_call() {
    init_tracing();
    let root = tempfile::tempdir().expect("root");

    // The scripted planner returns a well-formed team+plan proposal.
    let proposal = serde_json::json!({
        "rationale": "one implementer and one reviewer",
        "team": {
            "name": "landing team",
            "defaultModel": "planner-model/glm-x",
            "agents": [
                { "name": "dev", "role": "developer", "isolation": "git_worktree",
                  "model": "planner-model/glm-x",
                  "permissions": ["read_file","list_files","grep","write_file","edit_file","git_status","git_diff","git_commit"] },
                { "name": "rev", "role": "reviewer", "isolation": "shared",
                  "model": "planner-model/glm-x",
                  "permissions": ["read_file","list_files","grep","git_status","git_diff"] }
            ],
            "workflow": { "maxConcurrent": 2, "reworkRounds": 1, "maxReworkTasks": 4, "approvals": ["deliver"] },
            "gates": []
        },
        "plan": {
            "goal": "landing page",
            "tasks": [
                { "id": "t1", "title": "build", "description": "create index.html", "role": "developer",
                  "acceptanceCriteria": ["index.html exists"], "deps": [] },
                { "id": "t2", "title": "review", "description": "review the page", "role": "reviewer",
                  "acceptanceCriteria": ["verdict recorded"], "deps": ["t1"] }
            ]
        }
    });
    let scripted = MockTurn::Text(format!("```json\n{proposal}\n```"));
    // Turn 1 is consumed by the model-verification probe, turn 2 by the
    // planner call itself (dogfood the real verification journey).
    let (url, state) = spawn_with(
        root.path(),
        vec![("planner-model", vec![scripted.clone(), scripted])],
    )
    .await;

    // Register + verify the planner model through the API first — the
    // endpoint refuses to draft against unverified models.
    let _entry: serde_json::Value = reqwest::Client::new()
        .put(format!("{url}/api/v1/models/registry"))
        .json(&serde_json::json!({
            "provider": "planner-model",
            "model": "glm-x",
            "enabled": true
        }))
        .send()
        .await
        .expect("put")
        .json()
        .await
        .expect("json");
    let verified: serde_json::Value = post_json(
        &format!("{url}/api/v1/models/registry/planner-model/glm-x/verify"),
        &serde_json::json!({}),
    )
    .await
    .json()
    .await
    .expect("json");
    assert_eq!(verified["verifyStatus"], "verified", "{verified}");
    // The planner spec must be the server default (registry).
    let set: serde_json::Value = reqwest::Client::new()
        .put(format!("{url}/api/v1/models/defaults"))
        .json(&serde_json::json!({ "defaultModel": "planner-model/glm-x" }))
        .send()
        .await
        .expect("put")
        .json()
        .await
        .expect("json");
    assert_eq!(set["defaultModel"], "planner-model/glm-x");

    let result: serde_json::Value = post_json(
        &format!("{url}/api/v1/mission/propose"),
        &serde_json::json!({
            "goal": "Build a landing page for AgentOS",
            "maxTasks": 3
        }),
    )
    .await
    .json()
    .await
    .expect("json");

    assert_eq!(result["ok"], true, "proposal: {result}");
    assert_eq!(result["team"]["name"], "landing team");
    let tasks = result["plan"]["tasks"].as_array().expect("tasks");
    assert_eq!(tasks.len(), 2);
    assert_eq!(tasks[1]["deps"][0], "t1");
    assert_eq!(
        result["rationale"].as_str().expect("rationale"),
        "one implementer and one reviewer"
    );
    // Structural validation ran: roles/deps/criteria all pass.
    assert!(
        !result.to_string().contains("\"code\""),
        "no issues on a valid proposal: {result}"
    );

    // A garbage proposal comes back with structured issues, not a 500 —
    // and never starts anything.
    let bad_root = tempfile::tempdir().expect("root2");
    let (bad_url, _bad_state) = spawn_with(
        bad_root.path(),
        vec![(
            "planner-model",
            vec![
                MockTurn::Text("unused".into()),
                MockTurn::Text("I cannot do that".into()),
            ],
        )],
    )
    .await;
    let _ = reqwest::Client::new()
        .put(format!("{bad_url}/api/v1/models/registry"))
        .json(
            &serde_json::json!({ "provider": "planner-model", "model": "glm-x", "enabled": true }),
        )
        .send()
        .await
        .expect("put");
    let _verified: serde_json::Value = post_json(
        &format!("{bad_url}/api/v1/models/registry/planner-model/glm-x/verify"),
        &serde_json::json!({}),
    )
    .await
    .json()
    .await
    .expect("json");
    let _ = reqwest::Client::new()
        .put(format!("{bad_url}/api/v1/models/defaults"))
        .json(&serde_json::json!({ "defaultModel": "planner-model/glm-x" }))
        .send()
        .await
        .expect("put");
    let bad: serde_json::Value = post_json(
        &format!("{bad_url}/api/v1/mission/propose"),
        &serde_json::json!({ "goal": "Build a landing page" }),
    )
    .await
    .json()
    .await
    .expect("json");
    assert_eq!(bad["ok"], false);
    assert_eq!(bad["issues"][0]["code"], "proposal_missing");
    assert!(bad["team"].is_null());
    let _ = state;
}

#[tokio::test]
async fn pending_approvals_aggregate_across_workflows() {
    init_tracing();
    let root = tempfile::tempdir().expect("root");
    let (url, state) = spawn(root.path()).await;

    // Two workflows: one pending delivery approval, one decided.
    for (name, decide) in [("a", false), ("b", true)] {
        let id = WorkflowId(format!("wf-{name}-00000000-0000-0000-0000-000000000000"));
        let plan = agentos_team::WorkflowPlan::parse(
            r#"{"goal":"g","tasks":[{"id":"t1","title":"T","description":"d","role":"dev","acceptanceCriteria":["x"]}]}"#,
        )
        .expect("plan");
        let team =
            agentos_team::TeamConfig::parse(r#"{"name":"t","agents":[{"name":"a","role":"dev"}]}"#)
                .expect("team");
        let record = agentos_team::store::WorkflowRecord::new(
            id.clone(),
            plan,
            team,
            agentos_team::now_ms(),
        );
        state
            .workflows
            .store
            .create_workflow(&record)
            .await
            .expect("create");
        let request = ApprovalRequest::new(
            id.clone(),
            "deliver",
            serde_json::json!({ "action": "merge" }),
        );
        state
            .workflows
            .store
            .upsert_approval(&request)
            .await
            .expect("approval");
        if decide {
            state
                .workflows
                .store
                .decide_approval(
                    &id,
                    &request.id,
                    &agentos_team::ApprovalDecision {
                        approved: true,
                        authority: "test".into(),
                        at_ms: agentos_team::now_ms(),
                        reason: None,
                        cancelled: false,
                    },
                )
                .await
                .expect("decide");
        }
    }

    let pending: serde_json::Value = reqwest::get(format!("{url}/api/v1/approvals"))
        .await
        .expect("get")
        .json()
        .await
        .expect("json");
    let items = pending.as_array().expect("array");
    assert_eq!(
        items.len(),
        1,
        "only undecided approvals surface: {pending}"
    );
    assert_eq!(items[0]["workflowGoal"], "g");
    assert_eq!(items[0]["actionKind"], "deliver");
    assert_eq!(items[0]["workflowPhase"], "planning");
    assert!(items[0]["fingerprint"].as_str().expect("fp").len() >= 32);
}

#[tokio::test]
async fn validation_maps_issues_to_json_paths() {
    init_tracing();
    let root = tempfile::tempdir().expect("root");
    let (url, _state) = spawn(root.path()).await;

    let team = serde_json::json!({
        "name": "t",
        "agents": [
            { "name": "dev", "role": "developer" }
        ]
    });
    let plan = serde_json::json!({
        "goal": "   ",
        "tasks": [
            { "id": "t1", "title": "T", "description": "d", "role": "developer",
              "acceptanceCriteria": ["works"], "deps": ["zz"] },
            { "id": "t2", "title": "T2", "description": "d", "role": "ghost",
              "acceptanceCriteria": [] }
        ]
    });
    let result: serde_json::Value = post_json(
        &format!("{url}/api/v1/workflows/validate"),
        &serde_json::json!({ "team": team, "plan": plan }),
    )
    .await
    .json()
    .await
    .expect("json");
    assert_eq!(result["ok"], false);
    let text = result.to_string();
    assert!(text.contains("plan.goal"), "goal path mapped: {result}");
    assert!(text.contains("unknown_dep"), "dep code present");
    assert!(text.contains("unknown_role"), "role code present");
    assert!(
        text.contains("acceptance_required"),
        "acceptance code present"
    );
    assert!(text.contains("models"), "model readiness block present");
}

#[tokio::test]
async fn workspace_validation_reports_git_facts() {
    init_tracing();
    let root = tempfile::tempdir().expect("root");
    let (url, _state) = spawn(root.path()).await;

    let repo = root.path().join("repo");
    std::fs::create_dir_all(&repo).expect("dir");
    let run_git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git")
    };
    assert!(run_git(&["init", "-q"]).status.success());
    assert!(
        run_git(&["commit", "--allow-empty", "-qm", "init"])
            .status
            .success()
    );
    std::fs::write(repo.join("dirty.txt"), "uncommitted").expect("dirty file");

    let result: serde_json::Value = post_json(
        &format!("{url}/api/v1/workspaces/validate"),
        &serde_json::json!({ "path": repo.to_str().expect("path") }),
    )
    .await
    .json()
    .await
    .expect("json");
    assert_eq!(result["isGitRepo"], true, "{result}");
    assert_eq!(result["dirty"], true);
    assert_eq!(result["dirtyCount"], 1);
    assert!(result["branch"].as_str().is_some());
    assert_eq!(result["worktreeCompatible"], true);

    let missing: serde_json::Value = post_json(
        &format!("{url}/api/v1/workspaces/validate"),
        &serde_json::json!({ "path": "/nonexistent/agentos-cp" }),
    )
    .await
    .json()
    .await
    .expect("json");
    assert_eq!(missing["isGitRepo"], false);
    assert!(missing["error"].as_str().is_some());
}
