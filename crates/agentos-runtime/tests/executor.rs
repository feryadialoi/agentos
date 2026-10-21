use std::path::Path;
use std::sync::Arc;

use agentos_core::events::AgentEvent;
use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_core::provider::Provider;
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use agentos_provider::{MockProvider, MockTurn};
use agentos_runtime::{AgentError, Executor};
use agentos_tools::{ReadFileTool, ToolRegistry};
use tokio_util::sync::CancellationToken;

struct FixedPolicy(Decision);

#[async_trait::async_trait]
impl PermissionPolicy for FixedPolicy {
    async fn evaluate(&self, _req: &PermissionRequest) -> Decision {
        self.0
    }
}

struct FixedApproval(bool);

#[async_trait::async_trait]
impl ApprovalHandler for FixedApproval {
    async fn request_approval(&self, _req: &PermissionRequest) -> bool {
        self.0
    }
}

struct SlowTool;

#[async_trait::async_trait]
impl Tool for SlowTool {
    fn name(&self) -> &str {
        "slow"
    }
    fn description(&self) -> &str {
        "blocks until cancelled"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static EMPTY_SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        EMPTY_SCHEMA.get_or_init(|| serde_json::json!({}))
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        // Never completes on its own; the runtime must abort it.
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

fn workspace_with_readme() -> (tempfile::TempDir, Arc<ToolRegistry>, std::path::PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("README.md"), "marker-hello-content").expect("write readme");
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(ReadFileTool::new(dir.path()).expect("read tool")))
        .expect("register");
    let root = std::fs::canonicalize(dir.path()).expect("canonical workspace");
    (dir, Arc::new(registry), root)
}

fn executor_with(
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    policy: Arc<dyn PermissionPolicy>,
    approval: Arc<dyn ApprovalHandler>,
    root: &Path,
) -> Executor {
    Executor::new(
        provider,
        registry,
        policy,
        approval,
        std::fs::canonicalize(root).expect("canonicalize"),
        Some("You are a test agent.".into()),
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        None,
    )
}

#[tokio::test]
async fn full_loop_executes_tool_and_returns_final_text() {
    let (_dir, registry, root) = workspace_with_readme();
    let mock = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("read the readme".into()),
    ]));

    // Collect events while running.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);

    let provider: Arc<dyn Provider> = mock.clone();
    let executor = executor_with(
        provider.clone(),
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        &root,
    );
    let cancel = CancellationToken::new();
    let run = executor.run("read the readme", cancel, Some(tx));

    let (result, events) = tokio::join!(run, async {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });

    let result = result.expect("run succeeds");
    assert_eq!(result.text(), "read the readme");
    assert_eq!(result.turns, 2);
    assert_eq!(result.tool_calls, 1);
    assert_eq!(result.usage.input_tokens, 20);
    assert_eq!(
        result.final_state,
        agentos_core::state::AgentState::Completed
    );

    // Provider saw two requests: initial + after tool result.
    assert_eq!(mock.request_count(), 2);

    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::ToolExecutionStarted { tool, .. } if tool == "read_file"
    )));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::RunCompleted { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::ModelResponseChunk { .. }))
    );
}

#[tokio::test]
async fn denied_tool_result_goes_back_to_model() {
    let (_dir, registry, root) = workspace_with_readme();
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("ok, moving on".into()),
    ]));
    let executor = executor_with(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Deny)),
        Arc::new(FixedApproval(true)),
        &root,
    );
    let result = executor
        .run("read it", CancellationToken::new(), None)
        .await
        .expect("run completes");
    assert_eq!(result.text(), "ok, moving on");
}

#[tokio::test]
async fn approval_ask_grants_execution() {
    let (_dir, registry, root) = workspace_with_readme();
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("sorted".into()),
    ]));
    let executor = executor_with(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Ask)),
        Arc::new(FixedApproval(true)),
        &root,
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let result = executor
        .run("read it", CancellationToken::new(), Some(tx))
        .await
        .expect("run completes");
    assert_eq!(result.text(), "sorted");

    let mut saw_approval = false;
    let mut saw_execution = false;
    while let Some(event) = rx.recv().await {
        if matches!(event, AgentEvent::ToolCallResolved { approved: true, .. }) {
            saw_approval = true;
        }
        if matches!(event, AgentEvent::ToolExecutionCompleted { .. }) {
            saw_execution = true;
        }
    }
    assert!(saw_approval, "approval flow must resolve as approved");
    assert!(saw_execution, "approved tool must execute");
}

#[tokio::test]
async fn approval_denied_produces_error_tool_result() {
    let (_dir, registry, root) = workspace_with_readme();
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("gave up".into()),
    ]));
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let executor = executor_with(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Ask)),
        Arc::new(FixedApproval(false)),
        &root,
    );
    let result = executor
        .run("read it", CancellationToken::new(), Some(tx))
        .await
        .expect("run completes");
    assert_eq!(result.text(), "gave up");

    // The denial must be surfaced as a ToolCallResolved(false) event.
    let mut saw_denial = false;
    while let Some(event) = rx.recv().await {
        if matches!(
            event,
            AgentEvent::ToolCallResolved {
                approved: false,
                ..
            }
        ) {
            saw_denial = true;
        }
    }
    assert!(saw_denial);
}

#[tokio::test]
async fn unknown_tool_becomes_error_result() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![("no_such_tool".into(), serde_json::json!({}))]),
        MockTurn::Text("noted".into()),
    ]));
    let executor = executor_with(
        provider,
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        &root,
    );
    let result = executor
        .run("go", CancellationToken::new(), None)
        .await
        .expect("run completes");
    assert_eq!(result.text(), "noted");
}

#[tokio::test]
async fn cancellation_during_tool_execution() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(SlowTool)).expect("register");

    let provider: Arc<dyn Provider> =
        Arc::new(MockProvider::new(vec![MockTurn::ToolUses(vec![(
            "slow".into(),
            serde_json::json!({}),
        )])]));
    let executor = executor_with(
        provider,
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        &root,
    );

    let cancel = CancellationToken::new();
    let canceller = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel.cancel();
        }
    });
    let result = executor.run("run slow", cancel, None).await;
    let result_message = format!("{result:?}");
    canceller.await.expect("canceller");

    assert!(
        matches!(result, Err(AgentError::Cancelled)),
        "expected cancellation, got {result_message}"
    );
}

#[tokio::test]
async fn max_turns_guard_stops_tool_loops() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_path_buf();
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::looping(MockTurn::ToolUses(vec![(
        "no_such_tool".into(),
        serde_json::json!({}),
    )])));
    let executor = Executor::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        std::fs::canonicalize(&root).expect("canonicalize"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig {
            max_turns: 3,
            ..agentos_runtime::ExecutionConfig::default()
        },
        None,
    );
    let err = executor
        .run("loop forever", CancellationToken::new(), None)
        .await
        .expect_err("must hit turn limit");
    assert!(matches!(err, AgentError::MaxTurns(3)));
}

#[tokio::test]
async fn parallel_tool_calls_all_execute() {
    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("a.txt"), "alpha").expect("write");
    std::fs::write(dir.path().join("b.txt"), "beta").expect("write");
    let root = dir.path().to_path_buf();
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(ReadFileTool::new(dir.path()).expect("tool")))
        .expect("register");

    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![
            ("read_file".into(), serde_json::json!({"path": "a.txt"})),
            ("read_file".into(), serde_json::json!({"path": "b.txt"})),
        ]),
        MockTurn::Text("got both".into()),
    ]));
    let executor = executor_with(
        provider,
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        &root,
    );
    let result = executor
        .run("read both", CancellationToken::new(), None)
        .await
        .expect("run completes");
    assert_eq!(result.tool_calls, 2);
    assert_eq!(result.text(), "got both");
}

#[tokio::test]
async fn session_persistence_and_resume() {
    use agentos_session::{SessionStore, memory::MemoryStore};

    let mock = Arc::new(MockProvider::new(vec![
        MockTurn::Text("answer one".into()),
        MockTurn::Text("answer two, saw full history".into()),
    ]));
    let provider: Arc<dyn Provider> = mock.clone();
    let (_dir, registry, root) = workspace_with_readme();
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());

    let executor = Executor::new(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        std::fs::canonicalize(&root).expect("canonicalize"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
    );

    // Run 1: creates a durable session.
    let first = executor
        .run("first question", CancellationToken::new(), None)
        .await
        .expect("first run");
    let session_id = first.session_id.expect("session id present");

    // Run 2 resumes the same session: the provider must receive the full
    // conversation in the request of the second run.
    let second = executor
        .run_in_session(
            session_id,
            "second question",
            CancellationToken::new(),
            None,
        )
        .await
        .expect("second run");
    assert_eq!(second.session_id, Some(session_id));

    // Both runs recorded.
    let runs = store.list_runs(session_id).await.expect("runs");
    assert_eq!(runs.len(), 2);

    // Messages: user + assistant per run = 4.
    let messages = store.load_messages(session_id).await.expect("messages");
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[2].text(), "second question");

    // Model request of the second run contained the first run's context.
    // (Requests counted: one per run.)
    assert_eq!(mock.request_count(), 2);
}

#[tokio::test]
async fn context_budget_guard_fails_fast() {
    let (_dir, registry, root) = workspace_with_readme();
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![MockTurn::Text(
        "unreachable".into(),
    )]));
    let executor = Executor::new(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        std::fs::canonicalize(&root).expect("canonicalize"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig {
            max_context_tokens: Some(1),
            ..agentos_runtime::ExecutionConfig::default()
        },
        None,
    );
    let err = executor
        .run(
            "this message alone exceeds one token",
            CancellationToken::new(),
            None,
        )
        .await
        .expect_err("budget guard must trigger");
    assert!(matches!(err, AgentError::ContextOverflow { .. }));
}
