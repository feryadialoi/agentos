//! Live end-to-end workflow execution (v0.10 §8).
//!
//! Usage: `cargo run -p agentos-team --example team_e2e -- <workspace> [model]`
//!
//! `<workspace>` must be a git repository with a clean checkout.
//! Requires provider credentials in the environment (e.g.
//! `OPENAI_API_KEY` for `openai/...` models). Durable state subsists in
//! `<workspace>/.agentos/workflows.sqlite3`.

use std::path::PathBuf;
use std::sync::Arc;

use agentos_provider::OpenAiProvider;
use agentos_provider::openai::OpenAiConfig;
use agentos_team::{Engine, EngineConfig, TeamConfig, WorkflowPlan};

const TEAM: &str = r#"{
  // Autonomous engineering team: implementation + review roles.
  "name": "live-team",
  "defaultModel": "openai/gpt-4o-mini",
  "agents": [
    {
      "name": "dev",
      "role": "developer",
      "isolation": "git_worktree",
      "system": "You are an extremely careful Rust developer. Make the \
                 smallest correct change; never refactor unrelated code. \
                 Verify with the workspace's own tooling (cargo) before \
                 reporting completion. Report honestly.",
      "permissions": [
        "write_file", "edit_file", "git_commit", "git_status", "git_diff",
        "read_file", "list_files", "grep", "glob", "shell"
      ],
      "maxTurns": 30
    },
    {
      "name": "rev",
      "role": "reviewer",
      "isolation": "shared",
      "system": "You are a strict code reviewer. Fail the review for \
                 anything violating the stated acceptance criteria, \
                 correctness, security, or style; otherwise pass. \
                 Respond ONLY with JSON verdict.",
      "permissions": ["read_file", "list_files", "grep", "glob", "git_diff", "git_status"],
      "maxTurns": 12
    }
  ],
  "workflow": {
    "maxConcurrent": 2,
    "reworkRounds": 1,
    "maxReworkTasks": 4,
    "taskTimeoutSecs": 1800
  },
  "gates": [
    {
      "name": "tests",
      "type": "shell",
      "command": "cargo test -p agentos-multi --lib mailbox",
      "timeoutSecs": 1800
    },
    { "name": "review", "type": "agent_review" }
  ]
}"#;

const PLAN: &str = r#"{
  "goal": "Add inbox capacity introspection to agentos-multi",
  "tasks": [
    {
      "id": "t1",
      "title": "mailbox max_capacity introspection",
      "description": "In crates/agentos-multi/src/mailbox.rs, add a public \
        inherent method `max_capacity` on `SharedInbox` that returns the \
        configured capacity of the underlying bounded channel (the \
        constant MAIL_CAPACITY — tokio's Sender::capacity() reports the \
        configured capacity). Include a short doc comment. Then add a \
        unit test in the same file verifying that a fresh `SharedInbox` \
        via `inbox_pair` reports max_capacity() == MAIL_CAPACITY. Do not \
        change any existing behavior; place the test inside the existing \
        tests module at the end of the file; commit your change with a \
        clear message on your task branch.",
      "acceptanceCriteria": [
        "SharedInbox has a public max_capacity method returning the configured channel capacity",
        "a unit test verifying a fresh inbox reports max_capacity() == MAIL_CAPACITY, inside the file's existing tests module",
        "cargo test -p agentos-multi passes with the new test",
        "no unrelated behavior changed"
      ],
      "deps": [],
      "role": "developer"
    }
  ]
}"#;

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let workspace = args.next().expect("usage: team_e2e <workspace> [model]");
    let model = args.next();

    let mut team = TeamConfig::parse(TEAM).expect("team config");
    if let Some(model) = model {
        team.default_model = Some(model);
    }

    // Preferred live provider: the OpenCode Go gateway (credentials in
    // env); fall back to plain env-family resolution otherwise.
    let workspace = PathBuf::from(&workspace);
    let store_path = workspace.join(".agentos").join("workflows.sqlite3");
    let store: Arc<dyn agentos_team::store::WorkflowStore> = Arc::new(
        agentos_team::SqliteWorkflowStore::open(store_path.to_str().expect("utf8 path"))
            .await
            .expect("durable store"),
    );
    let mut config = EngineConfig::new(workspace);
    if let Some((name, provider)) = live_gateway_provider() {
        team.default_model = Some(format!("{name}/glm-5.3-flash"));
        config.named_providers = vec![(name, provider)];
    }

    let plan = WorkflowPlan::parse(PLAN).expect("plan");

    let engine = Engine::start(team, plan, config, store.clone())
        .await
        .expect("engine");
    let id = engine.id.clone();
    println!("workflow: {id}");

    // Live event stream for observation.
    let mut events = engine.bus().subscribe();
    let watcher = tokio::spawn(async move {
        while let Ok((seq, event)) = events.recv().await {
            println!("[event {seq}] {event}");
        }
    });

    let started = std::time::Instant::now();
    let report = engine.run().await.expect("workflow runs");
    let duration = started.elapsed();
    watcher.abort();

    println!(
        "\n=== WORKFLOW REPORT ({} ms) ===\n{}",
        duration.as_millis(),
        serde_json::to_string_pretty(&report).expect("report json")
    );

    // Durable audit trail (survives restarts).
    let events_count = store.list_events(&id).await.map(|e| e.len()).unwrap_or(0);
    let transitions = store
        .list_transitions(&id)
        .await
        .map(|t| t.len())
        .unwrap_or(0);
    println!("durable trail: {events_count} events, {transitions} transitions");
    if report.phase != agentos_team::WorkflowPhase::Completed {
        std::process::exit(1);
    }
}

/// The OpenCode Go gateway when its credentials exist (openai-compatible
/// with a session-routing header).
fn live_gateway_provider() -> Option<(String, Arc<dyn agentos_core::provider::Provider>)> {
    let api_key = std::env::var("AGENTOS_OPENCODE_GO_API_KEY")
        .ok()
        .filter(|key| !key.trim().is_empty())?;
    let base_url = std::env::var("AGENTOS_OPENCODE_GO_BASE_URL")
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or_else(|| "https://opencode.ai/zen/go/v1".into());
    let extra_headers = if base_url.contains("opencode.ai") {
        let session = std::env::var("AGENTOS_OPENCODE_SESSION")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "agentos-team-e2e-live".to_owned());
        vec![("x-opencode-session".to_owned(), session)]
    } else {
        Vec::new()
    };
    let provider = OpenAiProvider::new(OpenAiConfig {
        name: "opencode".into(),
        api_key,
        base_url,
        connect_timeout: std::time::Duration::from_secs(15),
        stream_idle_timeout: std::time::Duration::from_secs(120),
        capabilities: None,
        extra_headers,
    })
    .expect("gateway provider");
    Some(("opencode".into(), Arc::new(provider)))
}
