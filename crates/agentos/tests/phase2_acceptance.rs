//! Phase 2 acceptance: the agent makes a code change, runs a test command,
//! inspects the resulting diff, and produces an explanation — all through
//! the same loop, with a durable session that survives the run.

use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::Arc;

use agentos::policies::{Decision, MapPolicy, SideEffectPolicy};
use agentos::prelude::*;
use agentos::session::SessionStore;
use futures::StreamExt as _;

fn init_git_repo(root: &Path) {
    let output = StdCommand::new("git")
        .args(["init", "-q"])
        .current_dir(root)
        .output()
        .expect("git init");
    assert!(output.status.success());
    let identity = [
        "-c",
        "user.name=Acceptance",
        "-c",
        "user.email=acceptance@agentos.local",
    ];
    let output = StdCommand::new("git")
        .args(["add", "-A"])
        .current_dir(root)
        .output()
        .expect("git add");
    let _ = output;
    let output = StdCommand::new("git")
        .args(identity)
        .args(["commit", "-q", "-m", "initial"])
        .current_dir(root)
        .env_remove("GIT_CONFIG_GLOBAL")
        .output()
        .expect("git commit");
    assert!(output.status.success(), "initial commit failed: {output:?}");
}

#[tokio::test]
async fn phase2_change_test_and_explain_diff() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let root = std::fs::canonicalize(dir.path())?;

    // Workspace with a tiny "library" and its "test script".
    std::fs::write(root.join("adder.py"), "def add(a, b):\n    return a - b\n")?;
    std::fs::write(
        root.join("test.sh"),
        "#!/bin/sh\npython_test() { return 0; }\necho TESTS-OK\n",
    )?;
    init_git_repo(&root);

    let turns = vec![
        // 1. Fix the (simulated) bug.
        MockTurn::ToolUses(vec![(
            "edit_file".into(),
            serde_json::json!({
                "path": "adder.py",
                "old_string": "return a - b",
                "new_string": "return a + b",
            }),
        )]),
        // 2. Run the test command.
        MockTurn::ToolUses(vec![(
            "shell".into(),
            serde_json::json!({"command": "sh test.sh"}),
        )]),
        // 3. Inspect the diff to ground the explanation.
        MockTurn::ToolUses(vec![("git_diff".into(), serde_json::json!({}))]),
        MockTurn::Text(
            "Fixed subtraction to addition; test.sh passes; diff confirms only adder.py changed."
                .to_owned(),
        ),
    ];

    // Policy: allow read-only + git_diff, but write/edit and shell must still
    // pass through the (auto-approving) approval handler this time — like
    // `agentos run --auto-approve`.
    let policy = Arc::new(MapPolicy::new(
        [("git_diff".to_owned(), Decision::Allow)].into(),
        Arc::new(SideEffectPolicy),
    ));

    let mock = Arc::new(MockProvider::new(turns));
    let provider: Arc<dyn Provider> = mock.clone();

    let agent = Agent::builder()
        .name("phase2-acceptance")
        .workspace(&root)
        .model("mock/phase2")
        .with_default_tools()
        .with_provider(provider)
        .with_policy(policy)
        .auto_approve_all()
        .with_session_store(store_arc_for(&root).await)
        .build()?;

    // Streaming run so events are observable (CLI parity).
    let mut stream = agent
        .stream("Fix adder.py so add() adds, run the tests, and explain the diff.")
        .await?;
    let mut executed_tools = Vec::new();
    while let Some(event) = stream.next().await {
        match event {
            AgentEvent::ToolExecutionCompleted { .. } => {}
            AgentEvent::ToolCallRequested { call, .. } => executed_tools.push(call.tool),
            AgentEvent::RunFailed { error, .. } => panic!("run failed: {error}"),
            AgentEvent::RunCompleted { .. } => {}
            _ => {}
        }
    }
    let result = stream.result().await?;
    assert_eq!(result.turns, 4);
    assert_eq!(
        executed_tools,
        vec![
            "edit_file".to_owned(),
            "shell".to_owned(),
            "git_diff".to_owned(),
        ]
    );
    assert!(
        result
            .text()
            .contains("diff confirms only adder.py changed"),
        "final text grounded in the diff"
    );

    // The change is on disk.
    let fixed = std::fs::read_to_string(root.join("adder.py"))?;
    assert!(fixed.contains("return a + b"), "{fixed}");

    // The session persisted with the full conversation.
    let session_id = result.session_id.expect("session id");
    let store = agentos::session::sqlite::SqliteSessionStore::open(
        &root.join(".agentos").join("sessions.sqlite3"),
    )
    .await?;
    let messages = store.load_messages(session_id).await?;
    // user + assistant(tool_use) + tool results, x3 rounds + final assistant.
    assert_eq!(messages.len(), 8, "persisted conversation: {messages:?}");
    assert!(
        messages[0].text().contains("Fix adder.py"),
        "user input persisted"
    );

    // A second run can resume the session with provider context intact.
    let resumed_turns =
        MockProvider::new(vec![MockTurn::Text("Continued session works.".to_owned())]);
    let provider2: Arc<dyn Provider> = Arc::new(resumed_turns);
    let agent2 = Agent::builder()
        .name("phase2-acceptance")
        .workspace(&root)
        .model("mock/phase2")
        .with_default_tools()
        .with_provider(provider2)
        .auto_approve_all()
        .with_session_store(store_arc_for(&root).await)
        .build()?;
    let resumed = agent2.run_resuming(session_id, "One more turn?").await?;
    assert_eq!(resumed.session_id, Some(session_id));
    let messages_after = store.load_messages(session_id).await?;
    assert_eq!(messages_after.len(), 10);

    Ok(())
}

/// Opens the same database path independently (simulating process restart).
async fn store_arc_for(root: &Path) -> Arc<dyn SessionStore> {
    Arc::new(
        agentos::session::sqlite::SqliteSessionStore::open(
            &root.join(".agentos").join("sessions.sqlite3"),
        )
        .await
        .expect("open store"),
    )
}
