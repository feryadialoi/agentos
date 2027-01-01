use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentos_core::Usage;
use agentos_core::events::AgentEvent;
use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason};
use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use agentos_provider::{MockProvider, MockTurn};
use agentos_runtime::{AgentError, Executor, RunToolPolicy, SteerQueue};
use agentos_tools::{ReadFileTool, ToolRegistry, WriteFileTool};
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

#[derive(Default)]
struct CountingApproval(AtomicUsize);

#[async_trait::async_trait]
impl ApprovalHandler for CountingApproval {
    async fn request_approval(&self, _req: &PermissionRequest) -> bool {
        self.0.fetch_add(1, Ordering::SeqCst);
        true
    }
}

struct PreflightRejectingTool;

#[async_trait::async_trait]
impl Tool for PreflightRejectingTool {
    fn name(&self) -> &str {
        "preflight_reject"
    }
    fn description(&self) -> &str {
        "rejects malformed semantic input"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| serde_json::json!({"type": "object"}))
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ExternalProcess
    }
    fn validate_input(&self, _input: &serde_json::Value) -> Result<(), ToolError> {
        Err(ToolError::InvalidInput("malformed command".into()))
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        panic!("preflight-rejected tool must not execute")
    }
}

#[derive(Default)]
struct CountingSkillTool(AtomicUsize);

#[async_trait::async_trait]
impl Tool for CountingSkillTool {
    fn name(&self) -> &str {
        "load_skill"
    }
    fn description(&self) -> &str {
        "test skill loader"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| serde_json::json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}))
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(
        &self,
        _input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::text("skill body"))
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
        None,
    )
}

#[tokio::test]
async fn semantic_preflight_errors_do_not_request_permission() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(PreflightRejectingTool))
        .expect("register");
    let approval = Arc::new(CountingApproval::default());
    let executor = executor_with(
        Arc::new(MockProvider::new(vec![
            MockTurn::ToolUses(vec![("preflight_reject".into(), serde_json::json!({}))]),
            MockTurn::Text("recovered".into()),
        ])),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Ask)),
        approval.clone(),
        dir.path(),
    );

    let result = executor
        .run("test", CancellationToken::new(), None)
        .await
        .expect("run recovers from model-visible tool error");

    assert_eq!(result.text(), "recovered");
    assert_eq!(approval.0.load(Ordering::SeqCst), 0);
}

/// Without an end the chat shows such a call as checked for ever.
#[tokio::test]
async fn a_refused_call_ends_for_whoever_watches() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(PreflightRejectingTool))
        .expect("register");
    registry
        .register(Arc::new(ReadFileTool::new(dir.path()).expect("read tool")))
        .expect("register read");
    let executor = executor_with(
        Arc::new(MockProvider::new(vec![
            MockTurn::ToolUses(vec![
                ("preflight_reject".into(), serde_json::json!({})),
                ("no_such_tool".into(), serde_json::json!({})),
                ("read_file".into(), serde_json::json!({ "path": "a" })),
            ]),
            MockTurn::Text("recovered".into()),
        ])),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Deny)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    executor
        .run("test", CancellationToken::new(), Some(tx))
        .await
        .expect("run");

    let (mut asked, mut ended) = (Vec::new(), Vec::new());
    while let Ok(event) = rx.try_recv() {
        match event {
            AgentEvent::ToolCallRequested { call } => asked.push(call.id),
            AgentEvent::ToolExecutionFailed { call_id, error } => {
                assert!(!error.is_empty());
                ended.push(call_id);
            }
            _ => {}
        }
    }
    assert_eq!(asked.len(), 3);
    assert_eq!(asked, ended);
}

#[tokio::test]
async fn a_skill_body_loads_at_most_once_per_execution() {
    let dir = tempfile::tempdir().expect("tempdir");
    let skill = Arc::new(CountingSkillTool::default());
    let mut registry = ToolRegistry::new();
    registry.register(skill.clone()).expect("register");
    let executor = executor_with(
        Arc::new(MockProvider::new(vec![
            MockTurn::ToolUses(vec![(
                "load_skill".into(),
                serde_json::json!({"name":"frontend"}),
            )]),
            MockTurn::ToolUses(vec![(
                "load_skill".into(),
                serde_json::json!({"name":"frontend"}),
            )]),
            MockTurn::ToolUses(vec![(
                "load_skill".into(),
                serde_json::json!({"name":"frontend","resource":"references/copy.md"}),
            )]),
            MockTurn::Text("done".into()),
        ])),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );

    let result = executor
        .run("test", CancellationToken::new(), None)
        .await
        .expect("run");

    assert_eq!(result.text(), "done");
    assert_eq!(
        skill.0.load(Ordering::SeqCst),
        2,
        "body once, resource once"
    );
}

#[tokio::test]
async fn failed_skill_load_can_be_retried() {
    struct FlakySkill(AtomicUsize);

    #[async_trait::async_trait]
    impl Tool for FlakySkill {
        fn name(&self) -> &str {
            "load_skill"
        }
        fn description(&self) -> &str {
            "test loader"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            SCHEMA.get_or_init(|| serde_json::json!({"type":"object","properties":{"name":{"type":"string"}},"required":["name"]}))
        }
        fn side_effect(&self) -> SideEffect {
            SideEffect::ReadOnly
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(ToolError::Execution("temporary read error".into()))
            } else {
                Ok(ToolOutput::text("skill body"))
            }
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let skill = Arc::new(FlakySkill(AtomicUsize::new(0)));
    let mut registry = ToolRegistry::new();
    registry.register(skill.clone()).expect("register");
    let executor = executor_with(
        Arc::new(MockProvider::new(vec![
            MockTurn::ToolUses(vec![(
                "load_skill".into(),
                serde_json::json!({"name":"frontend"}),
            )]),
            MockTurn::ToolUses(vec![(
                "load_skill".into(),
                serde_json::json!({"name":"frontend"}),
            )]),
            MockTurn::Text("done".into()),
        ])),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );

    executor
        .run("test", CancellationToken::new(), None)
        .await
        .expect("run");
    assert_eq!(skill.0.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn run_tool_policy_hides_disallowed_tools_from_the_model() {
    struct CapturingProvider(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Provider for CapturingProvider {
        fn name(&self) -> &str {
            "capturing"
        }

        async fn complete_stream(
            &self,
            request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            *self.0.lock().expect("capture lock") =
                request.tools.into_iter().map(|tool| tool.name).collect();
            let response = ModelResponse {
                content: vec![ContentBlock::Text {
                    text: "done".into(),
                }],
                stop_reason: StopReason::EndTurn,
                usage: Usage::default(),
            };
            Ok(Box::pin(futures::stream::iter([Ok(
                ProviderEvent::Completed(Box::new(response)),
            )])))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("README.md"), "hello").expect("fixture");
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(ReadFileTool::new(dir.path()).expect("read tool")))
        .expect("register read");
    registry
        .register(Arc::new(CountingSkillTool::default()))
        .expect("register skill");
    let provider = Arc::new(CapturingProvider(Mutex::new(Vec::new())));
    let executor = executor_with(
        provider.clone(),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );

    executor
        .run_with_images_and_policy(
            "read the file",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            RunToolPolicy::allow_only(["read_file"]),
        )
        .await
        .expect("run");

    assert_eq!(
        *provider.0.lock().expect("capture lock"),
        vec!["read_file"],
        "load_skill must not be visible to the model"
    );
}

#[tokio::test]
async fn run_tool_policy_rejects_hidden_tool_at_dispatch() {
    let dir = tempfile::tempdir().expect("tempdir");
    let skill = Arc::new(CountingSkillTool::default());
    let mut registry = ToolRegistry::new();
    registry.register(skill.clone()).expect("register skill");
    let executor = executor_with(
        Arc::new(MockProvider::new(vec![
            MockTurn::ToolUses(vec![(
                "load_skill".into(),
                serde_json::json!({"name":"design-taste-frontend"}),
            )]),
            MockTurn::Text("continued without it".into()),
        ])),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );

    let result = executor
        .run_with_images_and_policy(
            "create index.html",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            RunToolPolicy::allow_only(["write_file"]),
        )
        .await
        .expect("model receives a tool error and can recover");

    assert_eq!(result.text(), "continued without it");
    assert_eq!(skill.0.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn run_tool_policy_applies_runtime_workspace_to_file_tools() {
    let registered_root = tempfile::tempdir().expect("registered root");
    let requested_root = tempfile::tempdir().expect("requested root");
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(
            WriteFileTool::new(registered_root.path()).expect("write tool"),
        ))
        .expect("register write");
    let executor = executor_with(
        Arc::new(MockProvider::new(vec![
            MockTurn::ToolUses(vec![(
                "write_file".into(),
                serde_json::json!({"path":"index.html","content":"<!doctype html>"}),
            )]),
            MockTurn::Text("done".into()),
        ])),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        registered_root.path(),
    );

    executor
        .run_with_images_and_policy(
            "create index.html",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            RunToolPolicy::allow_only(["write_file"]).with_workspace(requested_root.path()),
        )
        .await
        .expect("run");

    assert!(requested_root.path().join("index.html").is_file());
    assert!(!registered_root.path().join("index.html").exists());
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

/// Runs one `read_file` call (a `ReadOnly` tool) under an allow-everything
/// policy and reports how many approval cards it raised.
async fn cards_raised_for_read_only_call(policy: RunToolPolicy) -> usize {
    let (_dir, registry, root) = workspace_with_readme();
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("done".into()),
    ]));
    let approval = Arc::new(CountingApproval::default());
    let executor = executor_with(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        approval.clone(),
        &root,
    );
    executor
        .run_with_images_and_policy(
            "read it",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            policy,
        )
        .await
        .expect("run completes");
    approval.0.load(Ordering::SeqCst)
}

#[tokio::test]
async fn card_tools_ask_even_when_the_policy_allows() {
    // Listed in `card_tools`: a card is raised although the tool is ReadOnly.
    assert_eq!(
        cards_raised_for_read_only_call(RunToolPolicy::default().with_card_tools(["read_file"]))
            .await,
        1
    );
    // Not listed: runs with no card, as before.
    assert_eq!(
        cards_raised_for_read_only_call(RunToolPolicy::default().with_card_tools(["grep"])).await,
        0
    );
    assert_eq!(
        cards_raised_for_read_only_call(RunToolPolicy::default()).await,
        0
    );
}

/// Runs one shell command under an allow-everything policy and reports how
/// many approval cards it raised.
async fn cards_raised_for_shell(command: &str) -> usize {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(
            agentos_tools::shell::ShellTool::new(dir.path()).expect("shell tool"),
        ))
        .expect("register");
    let root = std::fs::canonicalize(dir.path()).expect("canonical workspace");
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            "shell".into(),
            serde_json::json!({ "command": command }),
        )]),
        MockTurn::Text("done".into()),
    ]));
    let approval = Arc::new(CountingApproval::default());
    let executor = executor_with(
        provider,
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        approval.clone(),
        &root,
    );
    executor
        .run("run it", CancellationToken::new(), None)
        .await
        .expect("run completes");
    approval.0.load(Ordering::SeqCst)
}

#[tokio::test]
async fn root_and_dangerous_shell_commands_ask_even_when_the_policy_allows() {
    assert_eq!(cards_raised_for_shell("echo hello").await, 0);
    assert_eq!(cards_raised_for_shell("sudo -n true").await, 1);
    assert_eq!(
        cards_raised_for_shell("echo x | sudo -n tee /dev/null").await,
        1
    );
    // A pattern that matches but touches nothing: the approval handler says yes.
    assert_eq!(cards_raised_for_shell("chmod -R 777 no-such-dir").await, 1);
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
async fn sequential_approval_asks_share_one_waiting_overlay() {
    // Live failure replay: the model emitted read_file *and* glob in
    // one response, both needing Ask. The second approval used to
    // re-enter WaitingForApproval while already in it and the run died
    // with "invalid state transition from WaitingForApproval to
    // WaitingForApproval".
    let (_dir, registry, root) = workspace_with_readme();
    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![
            ("read_file".into(), serde_json::json!({"path": "README.md"})),
            ("read_file".into(), serde_json::json!({"path": "README.md"})),
        ]),
        MockTurn::Text("both reviewed".into()),
    ]));
    let executor = executor_with(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Ask)),
        Arc::new(FixedApproval(true)),
        &root,
    );
    let result = executor
        .run("read both", CancellationToken::new(), None)
        .await
        .expect("sequential approvals must not break the state machine");
    assert_eq!(result.text(), "both reviewed");
    assert_eq!(result.tool_calls, 2);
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
        None,
    );
    let err = executor
        .run("loop forever", CancellationToken::new(), None)
        .await
        .expect_err("must hit turn limit");
    assert!(matches!(err, AgentError::MaxTurns(3)));
}

/// The token budget is checked before every model request: the request
/// after the response that reaches the budget is never sent. A final
/// answer that itself crosses the budget still completes, because its cost
/// is only known once it arrived.
#[tokio::test]
async fn the_token_budget_stops_the_run_before_its_next_model_request() {
    let dir = tempfile::tempdir().expect("tempdir");
    let run = |provider: Arc<MockProvider>, budget: u64| {
        let executor = executor_with(
            provider,
            Arc::new(ToolRegistry::new()),
            Arc::new(FixedPolicy(Decision::Allow)),
            Arc::new(FixedApproval(true)),
            dir.path(),
        );
        async move {
            executor
                .run_with_images_and_policy(
                    "go",
                    Vec::new(),
                    CancellationToken::new(),
                    None,
                    None,
                    RunToolPolicy::default().with_token_budget(budget),
                )
                .await
        }
    };
    // Each tool response costs 30 tokens (10 in, 20 out); the tool calls
    // differ so the stuck-loop guard stays out of the way.
    let tool_turns = || -> Vec<MockTurn> {
        (0..6)
            .map(|step| {
                MockTurn::ToolUses(vec![(
                    "no_such_tool".into(),
                    serde_json::json!({ "step": step }),
                )])
            })
            .collect()
    };

    // 30 after the first response, 60 after the second: the third request
    // would start at or over a budget of 50 (and of exactly 60).
    for budget in [50, 60] {
        let provider = Arc::new(MockProvider::new(tool_turns()));
        let err = run(provider.clone(), budget)
            .await
            .expect_err("the budget ends the run");
        assert!(
            matches!(err, AgentError::TokenBudget { used: 60, limit } if limit == budget),
            "{err:?}"
        );
        assert!(!err.is_cancellation());
        assert_eq!(provider.request_count(), 2, "budget {budget}");
    }

    // One token more and the third request is sent.
    let provider = Arc::new(MockProvider::new(tool_turns()));
    let err = run(provider.clone(), 61).await.expect_err("still ends");
    assert!(matches!(
        err,
        AgentError::TokenBudget {
            used: 90,
            limit: 61
        }
    ));
    assert_eq!(provider.request_count(), 3);

    // A final answer (15 tokens) over the budget is kept.
    let provider = Arc::new(MockProvider::new(vec![MockTurn::Text("done".into())]));
    let result = run(provider.clone(), 10).await.expect("completes");
    assert_eq!(result.text, "done");
    assert_eq!(result.usage.total(), 15);
    assert_eq!(provider.request_count(), 1);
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
        None,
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
async fn resumed_session_after_crash_repairs_dangling_tool_pair() {
    use agentos_core::ids::SessionId;
    use agentos_session::{SessionError, SessionStore, memory::MemoryStore};

    struct CrashyHistory {
        base: Arc<dyn SessionStore>,
    }

    #[async_trait::async_trait]
    impl SessionStore for CrashyHistory {
        async fn create_session(&self, title: &str) -> Result<SessionId, SessionError> {
            self.base.create_session(title).await
        }
        async fn get_session(
            &self,
            id: SessionId,
        ) -> Result<agentos_session::SessionSummary, SessionError> {
            self.base.get_session(id).await
        }
        async fn list_sessions(
            &self,
        ) -> Result<Vec<agentos_session::SessionSummary>, SessionError> {
            self.base.list_sessions().await
        }
        async fn append_message(
            &self,
            session: SessionId,
            message: &Message,
        ) -> Result<u32, SessionError> {
            self.base.append_message(session, message).await
        }
        // Simulates a crash mid-run: the last persisted assistant turn
        // contains a tool-use whose result was never persisted.
        async fn load_messages(&self, _session: SessionId) -> Result<Vec<Message>, SessionError> {
            Ok(vec![
                Message::user_text("earlier question"),
                Message::assistant(vec![ContentBlock::Text {
                    text: "earlier answer".into(),
                }]),
                Message::assistant(vec![ContentBlock::ToolUse {
                    id: "call_dangling".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({"path": "README.md"}),
                }]),
            ])
        }
        async fn record_run(&self, run: &agentos_session::RunSummary) -> Result<(), SessionError> {
            self.base.record_run(run).await
        }
        async fn list_runs(
            &self,
            session: SessionId,
        ) -> Result<Vec<agentos_session::RunSummary>, SessionError> {
            self.base.list_runs(session).await
        }
    }

    // Capture the requests the provider receives so the test can assert
    // the dangling tool-use was trimmed before the model was called.
    use agentos_core::provider::ProviderError;
    struct RecordingProvider {
        captured: std::sync::Mutex<Vec<agentos_core::model::ModelRequest>>,
    }
    #[async_trait::async_trait]
    impl Provider for RecordingProvider {
        fn name(&self) -> &str {
            "mock"
        }
        async fn complete_stream(
            &self,
            request: agentos_core::model::ModelRequest,
        ) -> Result<agentos_core::provider::ModelStream, ProviderError> {
            self.captured
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(request);
            let response = agentos_core::model::ModelResponse {
                content: vec![ContentBlock::Text {
                    text: "recovered".into(),
                }],
                stop_reason: agentos_core::model::StopReason::EndTurn,
                usage: agentos_core::Usage::default(),
            };
            Ok(Box::pin(futures::stream::iter([Ok(
                agentos_core::model::ProviderEvent::Completed(Box::new(response)),
            )])))
        }
    }

    let recorder = Arc::new(RecordingProvider {
        captured: std::sync::Mutex::new(Vec::new()),
    });
    let provider: Arc<dyn Provider> = recorder.clone();

    let (_dir, registry, root) = workspace_with_readme();
    let store: Arc<dyn SessionStore> = Arc::new(CrashyHistory {
        base: Arc::new(MemoryStore::new()),
    });
    let session = store
        .create_session("crash recovery")
        .await
        .expect("session");
    let executor = Executor::new(
        provider.clone(),
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        std::fs::canonicalize(&root).expect("canonicalize"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );

    let result = executor
        .run_in_session(session, "continue", CancellationToken::new(), None)
        .await
        .expect("resume succeeds despite dangling pair");
    assert_eq!(result.text(), "recovered");

    let seen = match recorder.captured.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let last_seen = seen.last().expect("provider was called");
    assert!(
        last_seen.messages.iter().all(|m| !m
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { id, .. } if id == "call_dangling"))),
        "dangling tool-use must not reach the model"
    );
    // Intact history survives: earlier question + answer + new user input.
    assert_eq!(last_seen.messages.len(), 3);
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

fn long_history() -> Vec<Message> {
    let mut messages = vec![Message::user_text("fix the failing tests")];
    // Three full tool exchanges, then a final assistant answer.
    for round in 0..3 {
        messages.push(Message::assistant(vec![ContentBlock::ToolUse {
            id: format!("call_{round}"),
            name: "read_file".into(),
            input: serde_json::json!({"path": format!("f{round}.rs")}),
        }]));
        messages.push(Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: format!("call_{round}"),
            content: "file content".into(),
            is_error: false,
        }]));
    }
    messages.push(Message::assistant(vec![ContentBlock::Text {
        text: "done".into(),
    }]));
    messages
}

#[tokio::test]
async fn sliding_window_preserves_pairing() {
    use agentos_runtime::compaction::{
        ContextCompactor, SlidingWindowCompactor, pairing_is_intact,
    };

    let history = long_history();
    assert!(pairing_is_intact(&history));

    let compacted = SlidingWindowCompactor
        .compact(&history, 3)
        .await
        .expect("compact");
    assert!(
        pairing_is_intact(&compacted),
        "pairing must survive compaction"
    );
    assert!(compacted.len() < history.len());
    assert!(compacted[0].text().contains("fix the failing tests"));
    assert!(compacted[1].text().contains("compacted"));
}

#[tokio::test]
async fn summarization_keeps_pairing_and_summary() {
    use agentos_runtime::compaction::{ContextCompactor, SummarizingCompactor, pairing_is_intact};

    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![MockTurn::Text(
        "Bullets: fixed tests; read three files; made a plan.".into(),
    )]));
    let compactor = SummarizingCompactor::new(provider, "mock/summary".into());

    let history = long_history();
    let compacted = compactor.compact(&history, 3).await.expect("compact");
    assert!(pairing_is_intact(&compacted));
    assert!(compacted[1].text().contains("Bullets:"), "summary injected");
}

/// Records every summary request; each answer is the next scripted one, and
/// an exhausted script answers with a provider error.
struct RecordingSummarizer {
    answers: Mutex<VecDeque<String>>,
    inputs: Mutex<Vec<String>>,
}

impl RecordingSummarizer {
    fn new(answers: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.iter().map(|a| (*a).to_owned()).collect()),
            inputs: Mutex::new(Vec::new()),
        })
    }

    fn inputs(&self) -> Vec<String> {
        self.inputs.lock().expect("inputs").clone()
    }
}

#[async_trait::async_trait]
impl Provider for RecordingSummarizer {
    fn name(&self) -> &str {
        "recording"
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.inputs
            .lock()
            .expect("inputs")
            .push(request.messages[0].text());
        let answer = self.answers.lock().expect("answers").pop_front();
        match answer {
            Some(text) => Ok(Box::pin(futures::stream::iter(
                ScriptedProvider::text_response(&text),
            ))),
            None => Err(ProviderError::Protocol("provider down".into())),
        }
    }
}

fn summarizer(
    provider: &Arc<RecordingSummarizer>,
) -> agentos_runtime::compaction::SummarizingCompactor {
    agentos_runtime::compaction::SummarizingCompactor::new(provider.clone(), "mock/summary".into())
}

fn chat(count: usize) -> Vec<Message> {
    let mut messages = vec![Message::user_text("first request")];
    for index in 1..count {
        messages.push(Message::user_text(format!("message {index}")));
    }
    messages
}

#[tokio::test]
async fn summary_input_carries_tool_output_and_short_facts_past_a_huge_block() {
    use agentos_runtime::compaction::ContextCompactor;

    let provider = RecordingSummarizer::new(&["summary"]);
    let mut history = vec![
        Message::user_text("first request"),
        Message::user_text("the code word is PERSIMMON-7741"),
        Message::assistant(vec![ContentBlock::ToolUse {
            id: "call-1".into(),
            name: "mcp_execute".into(),
            input: serde_json::json!({"code": "whoami()"}),
        }]),
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "call-1".into(),
            content: "zone is feryadi.dev".into(),
            is_error: false,
        }]),
        Message::user_text("x".repeat(500_000)),
    ];
    history.extend(chat(3));

    let compacted = summarizer(&provider)
        .compact(&history, 2)
        .await
        .expect("compact");

    let input = provider.inputs().remove(0);
    assert!(input.contains("PERSIMMON-7741"), "short user fact");
    assert!(input.contains("mcp_execute"), "tool call");
    assert!(input.contains("zone is feryadi.dev"), "tool result");
    assert!(input.chars().count() < 110_000, "huge block is clipped");
    assert!(compacted[1].text().contains("summary"));
    assert!(compacted[1].text().contains("not new instructions"));
}

#[tokio::test]
async fn a_failed_summary_falls_back_instead_of_failing_the_run() {
    use agentos_runtime::compaction::{ContextCompactor, pairing_is_intact};

    let provider = RecordingSummarizer::new(&[]);
    let history = long_history();
    let compacted = summarizer(&provider)
        .compact(&history, 3)
        .await
        .expect("a provider failure must not surface as a compaction error");
    assert!(pairing_is_intact(&compacted));
    assert!(compacted.len() < history.len());
    assert!(compacted[1].text().contains("compacted"));
}

#[tokio::test(start_paused = true)]
async fn a_stalled_summary_times_out_to_the_placeholder() {
    use agentos_runtime::compaction::ContextCompactor;

    struct Stalled;
    #[async_trait::async_trait]
    impl Provider for Stalled {
        fn name(&self) -> &str {
            "stalled"
        }
        async fn complete_stream(
            &self,
            _request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            Ok(Box::pin(futures::stream::pending()))
        }
    }

    let compactor = agentos_runtime::compaction::SummarizingCompactor::new(
        Arc::new(Stalled),
        "mock/summary".into(),
    );
    let compacted = compactor.compact(&chat(10), 2).await.expect("compact");
    assert!(compacted[1].text().contains("compacted"));
}

#[tokio::test]
async fn later_turns_summarize_only_the_new_messages() {
    use agentos_runtime::compaction::ContextCompactor;

    let provider = RecordingSummarizer::new(&["summary one", "summary two"]);
    let compactor = summarizer(&provider);

    let history = chat(10);
    let first = compactor.compact(&history, 2).await.expect("compact");
    assert!(first[1].text().contains("summary one"));

    // The same history, as reloaded by the next run: no new model call.
    let again = compactor.compact(&history, 2).await.expect("compact");
    assert!(again[1].text().contains("summary one"));
    assert_eq!(provider.inputs().len(), 1);

    // A longer history sends the earlier summary plus only the delta.
    let longer = chat(12);
    let third = compactor.compact(&longer, 2).await.expect("compact");
    assert!(third[1].text().contains("summary two"));
    let inputs = provider.inputs();
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].contains("summary one"));
    assert!(inputs[1].contains("message 9"));
    assert!(!inputs[1].contains("message 3"), "{}", inputs[1]);
}

// spec: claude-subscription.R-026
#[tokio::test]
async fn a_summary_is_asked_for_the_person_whose_run_it_is() {
    use agentos_core::model::RequestOrigin;
    use agentos_runtime::compaction::{ContextCompactor, SummarizingCompactor};

    for owner in [true, false] {
        let provider = Arc::new(MockProvider::new(vec![MockTurn::Text("summary".into())]));
        let compactor = SummarizingCompactor::new(provider.clone(), "mock/summary".into());
        let origin = RequestOrigin {
            run: Some(agentos_core::ids::RunId::new()),
            owner,
        };
        compactor
            .compact_for(&chat(10), 2, origin)
            .await
            .expect("compact");
        // Without the run: a provider that keeps state per run must not take
        // the summary for the next request of the conversation.
        assert_eq!(provider.origins(), [RequestOrigin { run: None, owner }]);
    }
}

#[tokio::test]
async fn a_failed_delta_keeps_the_last_good_summary() {
    use agentos_runtime::compaction::ContextCompactor;

    let provider = RecordingSummarizer::new(&["summary one"]);
    let compactor = summarizer(&provider);
    compactor.compact(&chat(10), 2).await.expect("compact");

    let compacted = compactor.compact(&chat(12), 2).await.expect("compact");
    assert!(compacted[1].text().contains("summary one"));
}

#[tokio::test]
async fn cutting_nothing_leaves_the_conversation_unchanged() {
    use agentos_runtime::compaction::{ContextCompactor, SlidingWindowCompactor};

    let history = chat(4);
    let provider = RecordingSummarizer::new(&["unused"]);
    for compacted in [
        SlidingWindowCompactor
            .compact(&history, 3)
            .await
            .expect("compact"),
        summarizer(&provider)
            .compact(&history, 3)
            .await
            .expect("compact"),
    ] {
        assert_eq!(compacted.len(), history.len());
    }
    assert!(provider.inputs().is_empty());
}

#[test]
fn recent_turns_are_kept_by_size_not_only_by_count() {
    use agentos_runtime::compaction::keep_last_within_budget;

    let size = |message: &Message| message.text().len() as u64;
    let small = chat(10);
    assert_eq!(keep_last_within_budget(&small, 1_000, 8, size), 8);

    let huge = vec![
        Message::user_text("first request"),
        Message::user_text("x".repeat(500)),
        Message::user_text("y".repeat(500)),
        Message::user_text("z".repeat(500)),
    ];
    assert_eq!(keep_last_within_budget(&huge, 1_100, 8, size), 2);
    // The latest message always stays, even alone over the budget.
    assert_eq!(keep_last_within_budget(&huge, 100, 8, size), 1);
}

#[tokio::test]
async fn huge_recent_messages_no_longer_defeat_the_threshold() {
    use agentos_runtime::compaction::SlidingWindowCompactor;

    let store: Arc<dyn agentos_session::SessionStore> =
        Arc::new(agentos_session::memory::MemoryStore::new());
    let session = store.create_session("t").await.expect("session");
    store
        .append_message(session, &Message::user_text("first request"))
        .await
        .expect("append");
    for _ in 0..4 {
        store
            .append_message(session, &Message::user_text("x".repeat(40_000)))
            .await
            .expect("append");
        store
            .append_message(
                session,
                &Message::assistant(vec![ContentBlock::Text { text: "OK".into() }]),
            )
            .await
            .expect("append");
    }

    let (_dir, registry, root) = workspace_with_readme();
    let provider: Arc<dyn Provider> = Arc::new(ScriptedProvider::new(vec![
        ScriptedProvider::text_response("done"),
    ]));
    let executor = Executor::new(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        std::fs::canonicalize(&root).expect("canonicalize"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig {
            max_context_tokens: Some(1_000_000),
            compaction_threshold: Some(24_000),
            ..agentos_runtime::ExecutionConfig::default()
        },
        Some(store),
        Some(Arc::new(SlidingWindowCompactor)),
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    executor
        .run_in_session(session, "next", CancellationToken::new(), Some(tx))
        .await
        .expect("run completes");
    let mut after = None;
    while let Some(event) = rx.recv().await {
        if let AgentEvent::ContextCompacted { estimate_after, .. } = event {
            after = Some(estimate_after);
        }
    }
    let after = after.expect("compaction ran");
    assert!(after <= 24_000, "estimate after compaction: {after}");
}

#[tokio::test]
async fn compaction_runs_on_budget_pressure() {
    // History of several tool exchanges; the estimate must trip the soft
    // threshold, compaction runs, and the run completes with a hint that
    // compaction happened via events.
    use agentos_runtime::compaction::SlidingWindowCompactor;

    let (_dir, registry, root) = workspace_with_readme();
    let mock = Arc::new(MockProvider::new(vec![MockTurn::Text(
        "done early".to_owned(),
    )]));
    let provider: Arc<dyn Provider> = mock.clone();

    let executor = Executor::new(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        std::fs::canonicalize(&root).expect("canonicalize"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig {
            max_context_tokens: Some(1_000_000),
            compaction_threshold: Some(1),
            compact_keep_last: 2,
            ..agentos_runtime::ExecutionConfig::default()
        },
        None,
        Some(Arc::new(SlidingWindowCompactor)),
    );

    let (tx, rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let result = executor
        .run("tiny prompt", CancellationToken::new(), Some(tx))
        .await
        .expect("run completes");

    // Only one exchange happened, so message 0 is dropped candidates =
    // none; the compactor sees nothing to drop (cut invalid due to
    // `<= keep_last` message count) and the run still finishes.
    assert_eq!(result.turns, 1);

    // The channel is kept alive past the run only to document that a slow
    // consumer does not corrupt the run; assert nothing on it.
    let _ = rx;
}

// ---------------------------------------------------------------------------
// Reliability-hardening regression tests.
//
// These use inline provider/tool implementations (not agentos-provider) so
// they stay independent of that crate's mock surface: duplicated tool-call
// ids, mid-stream failures, silent stream ends, and cancellation races are
// scenarios the stock mocks cannot script.
// ---------------------------------------------------------------------------

/// Inline provider where each script entry is one complete model stream,
/// served one per request in order. Covers the scenarios MockProvider
/// cannot express: duplicate tool-use ids, error stream items, and streams
/// that end without the terminal `Completed` event.
struct ScriptedProvider {
    streams: Mutex<VecDeque<Vec<Result<ProviderEvent, ProviderError>>>>,
    requests: AtomicUsize,
}

impl ScriptedProvider {
    fn new(streams: Vec<Vec<Result<ProviderEvent, ProviderError>>>) -> Self {
        Self {
            streams: Mutex::new(streams.into()),
            requests: AtomicUsize::new(0),
        }
    }

    /// One stream made of a single terminal `Completed` event.
    fn response(
        content: Vec<ContentBlock>,
        stop_reason: StopReason,
    ) -> Vec<Result<ProviderEvent, ProviderError>> {
        vec![Ok(ProviderEvent::Completed(Box::new(ModelResponse {
            content,
            stop_reason,
            usage: Usage {
                input_tokens: 10,
                output_tokens: 20,
                ..Usage::default()
            },
        })))]
    }

    fn text_response(text: &str) -> Vec<Result<ProviderEvent, ProviderError>> {
        Self::response(
            vec![ContentBlock::Text {
                text: text.to_owned(),
            }],
            StopReason::EndTurn,
        )
    }
}

#[async_trait::async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn complete_stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let next = self
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        match next {
            Some(items) => Ok(Box::pin(futures::stream::iter(items))),
            None => Err(ProviderError::Protocol(
                "scripted provider has no scripted streams left".into(),
            )),
        }
    }
}

/// Read-only side-effecting tool that counts how many times it actually
/// executed (not how many times it was requested).
#[derive(Default)]
struct CountingTool {
    executions: AtomicU32,
}

#[async_trait::async_trait]
impl Tool for CountingTool {
    fn name(&self) -> &str {
        "counting"
    }
    fn description(&self) -> &str {
        "counts its own executions"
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
        self.executions.fetch_add(1, Ordering::SeqCst);
        Ok(ToolOutput::text("ok"))
    }
}

/// A tool that cancels the run's token and completes at the same instant.
struct CancelsWhileCompletingTool {
    run_cancel: CancellationToken,
}

#[async_trait::async_trait]
impl Tool for CancelsWhileCompletingTool {
    fn name(&self) -> &str {
        "race"
    }
    fn description(&self) -> &str {
        "completes at the same moment cancellation is armed"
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
        self.run_cancel.cancel();
        Ok(ToolOutput::text("completed in the same poll"))
    }
}

/// Pends forever once reached: the run can only escape via cancellation.
struct NeverApproves;

#[async_trait::async_trait]
impl ApprovalHandler for NeverApproves {
    async fn request_approval(&self, _req: &PermissionRequest) -> bool {
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

/// A registry holding one `CountingTool`, plus the counting handle used to
/// assert how often the tool actually executed.
fn counting_registry() -> (Arc<ToolRegistry>, Arc<CountingTool>) {
    let counting = Arc::new(CountingTool::default());
    let mut registry = ToolRegistry::new();
    registry.register(counting.clone()).expect("register");
    (Arc::new(registry), counting)
}

fn empty_workspace_root() -> std::path::PathBuf {
    tempfile::tempdir().map(|dir| dir.keep()).expect("tempdir")
}

/// (run_completed, run_failed, run_cancelled) event counts.
fn terminal_counts(events: &[AgentEvent]) -> (usize, usize, usize) {
    let completed = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::RunCompleted { .. }))
        .count();
    let failed = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::RunFailed { .. }))
        .count();
    let cancelled = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::RunCancelled { .. }))
        .count();
    (completed, failed, cancelled)
}

/// The summary of the single run persisted in a store with one session.
async fn recorded_run_state(
    store: Arc<dyn agentos_session::SessionStore>,
) -> agentos_session::RunSummary {
    let sessions = store.list_sessions().await.expect("sessions");
    assert_eq!(sessions.len(), 1, "exactly one session recorded");
    let mut runs = store.list_runs(sessions[0].id).await.expect("runs");
    assert_eq!(runs.len(), 1, "exactly one run recorded");
    runs.pop().expect("run summary")
}

/// Fix 2: a model turn may emit two tool-use blocks sharing one id. The
/// duplicate must be rejected with an error result and never executed a
/// second time.
#[tokio::test]
async fn duplicate_tool_call_id_is_rejected_without_double_execution() {
    use agentos_session::SessionStore;

    let (registry, counting) = counting_registry();
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::response(
            vec![
                ContentBlock::ToolUse {
                    id: "same".into(),
                    name: "counting".into(),
                    input: serde_json::json!({}),
                },
                ContentBlock::ToolUse {
                    id: "same".into(),
                    name: "counting".into(),
                    input: serde_json::json!({}),
                },
            ],
            StopReason::ToolUse,
        ),
        ScriptedProvider::text_response("done"),
    ]);

    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let executor = Executor::new(
        Arc::new(provider),
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );

    let result = executor
        .run("do the thing twice", CancellationToken::new(), None)
        .await
        .expect("run completes despite the duplicate call");
    assert_eq!(result.text(), "done");
    // The counter reflects requested model uses.
    assert_eq!(result.tool_calls, 2);
    // But the side-effecting tool ran exactly once.
    assert_eq!(counting.executions.load(Ordering::SeqCst), 1);

    // Result-message pairing is intact: one result block per tool-use id,
    // and the duplicate produced an error result, not a second execution.
    let session_id = result.session_id.expect("durable session");
    let messages = store.load_messages(session_id).await.expect("messages");
    assert_eq!(messages.len(), 4);
    let blocks = &messages[2].content;
    assert_eq!(blocks.len(), 2);
    let ContentBlock::ToolResult {
        tool_use_id,
        content,
        is_error,
    } = &blocks[0]
    else {
        panic!("expected a tool result block");
    };
    assert_eq!(tool_use_id, "same");
    assert!(!is_error);
    assert_eq!(content, "ok");
    let ContentBlock::ToolResult {
        tool_use_id,
        content,
        is_error,
    } = &blocks[1]
    else {
        panic!("expected a tool result block");
    };
    assert_eq!(tool_use_id, "same");
    assert!(is_error, "the duplicate call must produce an error result");
    assert_eq!(content, "duplicate tool_call id rejected");

    // Wiring of the new provider/execution counters.
    let snapshot = agentos_core::metrics::global().snapshot();
    assert!(snapshot.provider_requests_total >= 2);
    assert!(snapshot.execution_duration_millis_count >= 1);
}

/// Fix 7: the `ToolError::Timeout` branch must produce a timeout-shaped
/// error result and complete the run with the model able to react. Paused
/// time keeps the 50ms timeout deterministic.
#[tokio::test(start_paused = true)]
async fn tool_timeout_produces_error_result_and_completes_run() {
    use agentos_session::SessionStore;

    struct NeverCompletesTool {
        entered: AtomicU32,
    }

    #[async_trait::async_trait]
    impl Tool for NeverCompletesTool {
        fn name(&self) -> &str {
            "never_completes"
        }
        fn description(&self) -> &str {
            "pends until the runtime timeout fires"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static EMPTY_SCHEMA: std::sync::OnceLock<serde_json::Value> =
                std::sync::OnceLock::new();
            EMPTY_SCHEMA.get_or_init(|| serde_json::json!({}))
        }
        fn side_effect(&self) -> SideEffect {
            SideEffect::ReadOnly
        }
        fn timeout(&self) -> std::time::Duration {
            std::time::Duration::from_millis(50)
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            self.entered.fetch_add(1, Ordering::SeqCst);
            futures::future::pending::<()>().await;
            unreachable!()
        }
    }

    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::response(
            vec![ContentBlock::ToolUse {
                id: "call_0".into(),
                name: "never_completes".into(),
                input: serde_json::json!({}),
            }],
            StopReason::ToolUse,
        ),
        ScriptedProvider::text_response("recovered"),
    ]);

    let tool = Arc::new(NeverCompletesTool {
        entered: AtomicU32::new(0),
    });
    let mut registry = ToolRegistry::new();
    registry.register(tool.clone()).expect("register");

    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let executor = Executor::new(
        Arc::new(provider),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let run = executor.run("go", CancellationToken::new(), Some(tx));
    let (result, events) = tokio::join!(run, async {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });

    let result = result.expect("run completes after the timeout");
    assert_eq!(result.text(), "recovered");
    // The tool was entered exactly once and the timeout branch fired.
    assert_eq!(tool.entered.load(Ordering::SeqCst), 1);
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolExecutionFailed { error, .. } if error.contains("timed out")
        )),
        "timeout branch must surface via ToolExecutionFailed"
    );

    // The persisted tool result carries the timeout error to the model.
    let messages = store
        .load_messages(result.session_id.expect("session"))
        .await
        .expect("messages");
    let ContentBlock::ToolResult {
        content, is_error, ..
    } = &messages[2].content[0]
    else {
        panic!("expected a tool result block");
    };
    assert!(is_error);
    assert!(content.contains("timed out"), "got {content:?}");
}

/// Fix 8: a tool completing at the same instant cancellation is armed may
/// only produce ONE terminal outcome, and the durable summary must agree
/// with the event stream.
#[tokio::test]
async fn completion_racing_cancellation_records_one_terminal_outcome() {
    use agentos_session::SessionStore;

    let cancel = CancellationToken::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::response(
            vec![ContentBlock::ToolUse {
                id: "call_0".into(),
                name: "race".into(),
                input: serde_json::json!({}),
            }],
            StopReason::ToolUse,
        ),
        ScriptedProvider::text_response("unreachable"),
    ]);

    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(CancelsWhileCompletingTool {
            run_cancel: cancel.clone(),
        }) as Arc<dyn Tool>)
        .expect("register");

    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let executor = Executor::new(
        Arc::new(provider),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let run = executor.run("race it", cancel, Some(tx));
    let (result, events) = tokio::join!(run, async {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });

    // Whichever branch of the race resolves, the run ends cancelled and
    // records exactly one terminal event, never a completion as well.
    let result = result.expect_err("cancel wins at the next loop check");
    assert!(matches!(result, AgentError::Cancelled), "got {result:?}");
    assert_eq!(terminal_counts(&events), (0, 0, 1));

    // The durable summary agrees with the event stream.
    let summary = recorded_run_state(store).await;
    assert_eq!(summary.state, agentos_core::state::AgentState::Cancelled);
}

/// Fix 9: for a simple two-turn run the event stream must present the
/// established phase ordering, checked by containment over the known
/// variant classes (first-occurrence monotonicity plus per-turn
/// is_sorted), not by an exact closure.
#[tokio::test]
async fn event_stream_phase_ordering_is_preserved() {
    fn phase_rank(event: &AgentEvent) -> Option<u8> {
        match event {
            AgentEvent::RunStarted { .. } => Some(0),
            AgentEvent::TurnStarted { .. } => Some(1),
            AgentEvent::ModelResponseChunk { .. } => Some(2),
            AgentEvent::ToolCallRequested { .. } => Some(3),
            AgentEvent::ToolExecutionStarted { .. } => Some(4),
            AgentEvent::ToolExecutionCompleted { .. } => Some(5),
            AgentEvent::TurnCompleted { .. } => Some(6),
            AgentEvent::RunCompleted { .. } => Some(7),
            _ => None,
        }
    }

    let (registry, _counting) = counting_registry();
    // Turn one carries a streamed text delta AND a tool call so a chunk
    // precedes the tool request; turn two is the plain text completion.
    let mut turn_one = vec![Ok(ProviderEvent::TextDelta {
        text: "thinking aloud".into(),
    })];
    turn_one.extend(ScriptedProvider::response(
        vec![
            ContentBlock::Text {
                text: "thinking aloud".into(),
            },
            ContentBlock::ToolUse {
                id: "call_0".into(),
                name: "counting".into(),
                input: serde_json::json!({}),
            },
        ],
        StopReason::ToolUse,
    ));
    let provider = ScriptedProvider::new(vec![turn_one, ScriptedProvider::text_response("done")]);

    let executor = executor_with(
        Arc::new(provider),
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        &empty_workspace_root(),
    );

    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let run = executor.run("phase me", CancellationToken::new(), Some(tx));
    let (result, events) = tokio::join!(run, async {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });

    let result = result.expect("run completes");
    assert_eq!(result.text(), "done");

    let ranks: Vec<u8> = events.iter().filter_map(phase_rank).collect();
    assert_eq!(ranks.first(), Some(&0), "RunStarted first, ranks {ranks:?}");
    assert_eq!(ranks.last(), Some(&7), "RunCompleted last, ranks {ranks:?}");
    assert!(
        !matches!(
            events.last(),
            Some(AgentEvent::RunFailed { .. } | AgentEvent::RunCancelled { .. })
        ),
        "no terminal failure tail"
    );

    // Pattern containment: each phase's first occurrence precedes the next
    // phase's first occurrence.
    for rank in 0..7u8 {
        let a = ranks.iter().position(|&x| x == rank);
        let b = ranks.iter().position(|&x| x == rank + 1);
        assert!(
            a.zip(b).is_some_and(|(a, b)| a < b),
            "phase {rank} must precede phase {} in {ranks:?}",
            rank + 1
        );
    }

    // Enumeration containment (is_sorted within each turn's phases): the
    // prefix up to the first TurnCompleted (turn one) and the remainder
    // (turn two up to RunCompleted) are each non-decreasing.
    let first_turn_completed = ranks
        .iter()
        .position(|&r| r == 6)
        .expect("a turn completed");
    let (head, tail) = ranks.split_at(first_turn_completed + 1);
    assert!(
        head.windows(2).all(|w| w[0] <= w[1]),
        "turn-one phases sorted: {head:?}"
    );
    assert!(
        tail.windows(2).all(|w| w[0] <= w[1]),
        "turn-two phases sorted: {tail:?}"
    );
    assert_eq!(tail.last(), Some(&7));
}

/// Fix 1: cancelling while an approval waits must resolve the call as a
/// cancellation denial, finish the run (never trap it in
/// WaitingForApproval), and never execute the tool — even though the
/// approval handler never resolves.
#[tokio::test]
async fn cancel_during_approval_wait_resolves_denial_and_finishes_run() {
    let (registry, counting) = counting_registry();
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::response(
            vec![ContentBlock::ToolUse {
                id: "call_0".into(),
                name: "counting".into(),
                input: serde_json::json!({}),
            }],
            StopReason::ToolUse,
        ),
        ScriptedProvider::text_response("unreachable"),
    ]);

    let executor = Executor::new(
        Arc::new(provider),
        registry,
        Arc::new(FixedPolicy(Decision::Ask)),
        Arc::new(NeverApproves),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        None,
        None,
    );

    let cancel = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let run = executor.run("needs approval", cancel.clone(), Some(tx));
    let (result, events) = tokio::join!(run, async {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            // Deterministic trigger: cancel exactly when the approval was
            // requested, then drain the rest of the stream.
            if matches!(event, AgentEvent::ToolApprovalRequested { .. }) {
                cancel.cancel();
            }
            events.push(event);
        }
        events
    });

    let result = result.expect_err("cancelled approval must finish the run, not trap it");
    assert!(matches!(result, AgentError::Cancelled), "got {result:?}");
    assert_eq!(terminal_counts(&events), (0, 0, 1));

    // Denial-with-cancellation resolution is observable, and the tool
    // whose approval was interrupted never executed.
    assert!(
        events.iter().any(|e| matches!(
            e,
            AgentEvent::ToolCallResolved {
                approved: false,
                ..
            }
        )),
        "approval must resolve as a cancellation denial"
    );
    assert_eq!(counting.executions.load(Ordering::SeqCst), 0);
}

/// Fix 3: a final text-only response truncated by the output token limit
/// fails the run with the typed error instead of returning truncated
/// output marked as success.
#[tokio::test]
async fn max_tokens_final_text_fails_the_run() {
    use agentos_session::SessionStore;

    let provider = ScriptedProvider::new(vec![ScriptedProvider::response(
        vec![ContentBlock::Text {
            text: "truncated mid-sent".into(),
        }],
        StopReason::MaxTokens,
    )]);

    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let executor = Executor::new(
        Arc::new(provider),
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );

    let result = executor
        .run("answer within budget", CancellationToken::new(), None)
        .await;
    assert!(
        matches!(result, Err(AgentError::MaxOutputTokens)),
        "truncated final text must fail, not succeed: {result:?}"
    );

    let summary = recorded_run_state(store).await;
    assert_eq!(summary.state, agentos_core::state::AgentState::Failed);
}

/// Fix 3 (counter-case): a MaxTokens response that still carries tool uses
/// is not a truncated final — the loop must continue past its results.
#[tokio::test]
async fn max_tokens_with_tool_calls_continues_executing() {
    let (registry, _counting) = counting_registry();
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::response(
            vec![ContentBlock::ToolUse {
                id: "call_0".into(),
                name: "counting".into(),
                input: serde_json::json!({}),
            }],
            StopReason::MaxTokens,
        ),
        ScriptedProvider::text_response("done"),
    ]);

    let executor = executor_with(
        Arc::new(provider),
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        &empty_workspace_root(),
    );

    let result = executor
        .run("tool-first budget", CancellationToken::new(), None)
        .await
        .expect("tool-carrying MaxTokens response must continue");
    assert_eq!(result.text(), "done");
    assert_eq!(result.tool_calls, 1);
}

/// A tool call cut off by the output token limit (the last block of a
/// MaxTokens response) is not run: it gets an error result asking for a
/// smaller payload, while complete calls before it still run.
#[tokio::test]
async fn tool_call_cut_off_by_output_limit_is_not_executed() {
    use agentos_session::SessionStore;

    let (registry, counting) = counting_registry();
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::response(
            vec![
                ContentBlock::ToolUse {
                    id: "call_whole".into(),
                    name: "counting".into(),
                    input: serde_json::json!({}),
                },
                ContentBlock::ToolUse {
                    id: "call_cut".into(),
                    name: "counting".into(),
                    input: serde_json::json!({}),
                },
            ],
            StopReason::MaxTokens,
        ),
        ScriptedProvider::text_response("done"),
    ]);
    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let executor = Executor::new(
        Arc::new(provider),
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );

    let result = executor
        .run("write it", CancellationToken::new(), None)
        .await
        .expect("run continues after the cut call");
    assert_eq!(result.text(), "done");
    assert_eq!(counting.executions.load(Ordering::SeqCst), 1);

    let messages = store
        .load_messages(result.session_id.expect("session"))
        .await
        .expect("messages");
    let results: Vec<(String, String, bool)> = messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter_map(|block| match block {
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
            } => Some((tool_use_id.to_string(), content.clone(), *is_error)),
            _ => None,
        })
        .collect();
    assert_eq!(
        results.len(),
        2,
        "every tool use gets a result: {results:?}"
    );
    assert_eq!(results[0].0, "call_whole");
    assert!(!results[0].2);
    assert_eq!(results[1].0, "call_cut");
    assert!(results[1].2, "the cut call is an error result");
    assert!(
        results[1].1.contains("output token limit"),
        "{}",
        results[1].1
    );
}

/// Fix 10: a mid-stream provider error item maps to the typed provider
/// error, the error counter moves, and the run summary records Failed.
#[tokio::test]
async fn provider_error_stream_item_maps_to_typed_error() {
    use agentos_session::SessionStore;

    let failing = ScriptedProvider::new(vec![vec![Err(ProviderError::Network(
        "connection reset mid-stream".into(),
    ))]]);

    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let executor = Executor::new(
        Arc::new(failing),
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        // v0.6.2b: mid-stream failures now retry; this test pins the
        // typed-error mapping path, so retrying is disabled.
        agentos_runtime::ExecutionConfig {
            midstream_retry_attempts: 0,
            ..agentos_runtime::ExecutionConfig::default()
        },
        Some(store.clone()),
        None,
    );

    let result = executor
        .run("go", CancellationToken::new(), None)
        .await
        .expect_err("provider failure surfaces");
    assert!(
        matches!(result, AgentError::Provider(ProviderError::Network(_))),
        "typed provider mapping: {result:?}"
    );

    let metrics = agentos_core::metrics::global().snapshot();
    assert!(metrics.provider_errors_total >= 1);

    let summary = recorded_run_state(store).await;
    assert_eq!(summary.state, agentos_core::state::AgentState::Failed);
}

/// Fix 10: a provider stream that ends without the terminal Completed
/// event is an internal protocol violation with structured context, and
/// the run summary records Failed.
#[tokio::test]
async fn stream_ending_without_terminal_event_is_internal_and_fails_run() {
    use agentos_session::SessionStore;

    let provider = ScriptedProvider::new(vec![vec![Ok(ProviderEvent::TextDelta {
        text: "partial answer".into(),
    })]]);

    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let executor = Executor::new(
        Arc::new(provider),
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        // v0.6.2b: silent stream ends now retry; this test pins the
        // structured-context error path, so retrying is disabled.
        agentos_runtime::ExecutionConfig {
            midstream_retry_attempts: 0,
            ..agentos_runtime::ExecutionConfig::default()
        },
        Some(store.clone()),
        None,
    );

    let result = executor
        .run("go", CancellationToken::new(), None)
        .await
        .expect_err("silent stream end surfaces");
    let AgentError::Internal(message) = &result else {
        panic!("expected Internal error, got {result:?}");
    };
    assert!(
        message.contains("without a terminal event"),
        "structured context expected: {message:?}"
    );
    assert!(
        message.contains("deltas=1"),
        "delta count reported: {message:?}"
    );

    let summary = recorded_run_state(store).await;
    assert_eq!(summary.state, agentos_core::state::AgentState::Failed);
}

/// v0.6.2b midstream retry: a truncated stream (deltas, no terminal
/// event) re-requests the same turn against the next scripted stream and
/// the run completes — one retry consumed, success not faked.
#[tokio::test]
async fn midstream_truncation_retries_same_turn_and_completes() {
    let provider = ScriptedProvider::new(vec![
        vec![Ok(ProviderEvent::TextDelta {
            text: "partial answer".into(),
        })],
        ScriptedProvider::text_response("recovered"),
    ]);
    let provider = Arc::new(provider);

    let executor = Executor::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        None,
        None,
    );

    let result = executor
        .run("go", CancellationToken::new(), None)
        .await
        .expect("retry after truncation must complete the run");
    assert_eq!(result.text(), "recovered");
    assert_eq!(result.turns, 1, "the retried turn is still one turn");

    // Both scripted streams were consumed: the retry re-requested, and
    // only the second attempt produced the terminal event.
    assert_eq!(provider.requests.load(Ordering::SeqCst), 2);

    let metrics = agentos_core::metrics::global().snapshot();
    assert!(metrics.provider_errors_total >= 1);
}

/// v0.6.2b midstream retry: attempts are bounded. With the scripted
/// streams exhausted, the run fails with the typed provider error —
/// exhaustion is surfaced, not hidden by silent deadline waiting.
#[tokio::test]
async fn midstream_retry_attempts_are_bounded() {
    let provider = ScriptedProvider::new(vec![vec![Err(ProviderError::Protocol(
        "bad SSE data: EOF while parsing a value at line 1 column 0".into(),
    ))]]);
    let provider = Arc::new(provider);

    let executor = Executor::new(
        provider.clone(),
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        None,
        None,
    );

    let result = executor
        .run("go", CancellationToken::new(), None)
        .await
        .expect_err("exhausted retries fail the run");
    assert!(
        matches!(result, AgentError::Provider(ProviderError::Protocol(_))),
        "typed provider error on exhaustion: {result:?}"
    );

    // Initial request + 1 default retry = 2 model requests; attempt 2
    // had no scripted stream, so exhaustion surfaced at establishment
    // (not mid-stream) and failed the run without another retry.
    assert_eq!(provider.requests.load(Ordering::SeqCst), 2);
}

/// A provider failing establishment on every attempt, counting them.
struct AlwaysFailingProvider {
    error: fn() -> ProviderError,
    requests: AtomicUsize,
}

#[async_trait::async_trait]
impl Provider for AlwaysFailingProvider {
    fn name(&self) -> &str {
        "always-failing"
    }
    async fn complete_stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        Err((self.error)())
    }
}

fn bare_executor(provider: Arc<dyn Provider>) -> Executor {
    Executor::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        None,
        None,
    )
}

/// An establishment failure is retried by the provider layer only: one
/// transient error costs the provider's 5 attempts, not 5 per executor
/// attempt (it used to cost 25).
#[tokio::test(start_paused = true)]
async fn establishment_failures_are_retried_only_by_the_provider_layer() {
    struct Shared(Arc<AlwaysFailingProvider>);
    #[async_trait::async_trait]
    impl Provider for Shared {
        fn name(&self) -> &str {
            self.0.name()
        }
        async fn complete_stream(
            &self,
            request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            self.0.complete_stream(request).await
        }
    }

    let failing = Arc::new(AlwaysFailingProvider {
        error: || ProviderError::Overloaded,
        requests: AtomicUsize::new(0),
    });
    let provider = agentos_provider::RetryingProvider::new(
        Box::new(Shared(failing.clone())),
        agentos_provider::RetryPolicy::default(),
    );
    bare_executor(Arc::new(provider))
        .run("go", CancellationToken::new(), None)
        .await
        .expect_err("exhausted retries fail the run");
    assert_eq!(failing.requests.load(Ordering::SeqCst), 5);
}

/// A request the provider rejects can never succeed: it is not retried.
#[tokio::test(start_paused = true)]
async fn non_retriable_failures_are_not_retried() {
    let provider = Arc::new(AlwaysFailingProvider {
        error: || ProviderError::InvalidRequest("bad".into()),
        requests: AtomicUsize::new(0),
    });
    bare_executor(provider.clone())
        .run("go", CancellationToken::new(), None)
        .await
        .expect_err("fails at once");
    assert_eq!(provider.requests.load(Ordering::SeqCst), 1);
}

/// A stop must not wait for a provider that never answers.
#[tokio::test]
async fn cancel_ends_a_hung_model_request() {
    struct HungProvider;
    #[async_trait::async_trait]
    impl Provider for HungProvider {
        fn name(&self) -> &str {
            "hung"
        }
        async fn complete_stream(
            &self,
            _request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            std::future::pending().await
        }
    }
    let cancel = CancellationToken::new();
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        stopper.cancel();
    });
    let err = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        bare_executor(Arc::new(HungProvider)).run("go", cancel, None),
    )
    .await
    .expect("cancellation must not hang")
    .expect_err("run was cancelled");
    assert!(matches!(err, AgentError::Cancelled), "got {err:?}");
}

#[tokio::test]
async fn provider_establishment_failure_maps_to_typed_error() {
    use agentos_session::SessionStore;

    struct RejectingProvider;
    #[async_trait::async_trait]
    impl Provider for RejectingProvider {
        fn name(&self) -> &str {
            "rejecting"
        }
        async fn complete_stream(
            &self,
            _request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            Err(ProviderError::RateLimited { retry_after: None })
        }
    }

    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let executor = Executor::new(
        Arc::new(RejectingProvider),
        Arc::new(ToolRegistry::new()),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );

    let result = executor
        .run("go", CancellationToken::new(), None)
        .await
        .expect_err("establishment failure surfaces");
    assert!(
        matches!(
            result,
            AgentError::Provider(ProviderError::RateLimited { .. })
        ),
        "got {result:?}"
    );

    let summary = recorded_run_state(store).await;
    assert_eq!(summary.state, agentos_core::state::AgentState::Failed);
}

#[tokio::test]
async fn steered_messages_join_the_running_turn_after_tool_results() {
    /// First request asks for a tool; every later one answers. Records
    /// the text of each request's last message.
    struct SteerProvider(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Provider for SteerProvider {
        fn name(&self) -> &str {
            "steer"
        }

        async fn complete_stream(
            &self,
            request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            let mut seen = self.0.lock().expect("capture lock");
            seen.push(
                request
                    .messages
                    .last()
                    .map(Message::text)
                    .unwrap_or_default(),
            );
            let content = if seen.len() == 1 {
                vec![ContentBlock::ToolUse {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    input: serde_json::json!({ "path": "README.md" }),
                }]
            } else {
                vec![ContentBlock::Text {
                    text: "done".into(),
                }]
            };
            let stop_reason = if seen.len() == 1 {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            };
            let response = ModelResponse {
                content,
                stop_reason,
                usage: Usage::default(),
            };
            Ok(Box::pin(futures::stream::iter([Ok(
                ProviderEvent::Completed(Box::new(response)),
            )])))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("README.md"), "hello").expect("fixture");
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(ReadFileTool::new(dir.path()).expect("read tool")))
        .expect("register read");
    let provider = Arc::new(SteerProvider(Mutex::new(Vec::new())));
    let executor = executor_with(
        provider.clone(),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );
    let steer = Arc::new(SteerQueue::default());
    // Arrives while the first request is being answered.
    assert!(steer.push("use the other file instead"));

    let result = executor
        .run_with_images_and_policy(
            "read the file",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            RunToolPolicy::default().with_steer(steer.clone()),
        )
        .await
        .expect("run");

    assert_eq!(result.text(), "done");
    let seen = provider.0.lock().expect("capture lock").clone();
    assert_eq!(seen.len(), 2);
    assert!(
        seen[1].contains("use the other file instead"),
        "the second request carries the steered message: {seen:?}"
    );
    assert!(steer.close().is_empty(), "nothing is left to re-queue");
    assert!(!steer.push("too late"), "a closed queue refuses messages");
}

// spec: coding-harness.R-022
#[tokio::test]
async fn a_change_chosen_before_a_new_message_waits_until_it_is_read() {
    /// Writes "a", then "a with b", and then answers. Records
    /// each request's last message.
    struct Writes(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Provider for Writes {
        fn name(&self) -> &str {
            "writes"
        }

        async fn complete_stream(
            &self,
            request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            let mut seen = self.0.lock().expect("capture lock");
            seen.push(serde_json::to_string(&request.messages.last()).expect("json"));
            let content = ["a", "a with b"].get(seen.len() - 1);
            let response = ModelResponse {
                stop_reason: match content {
                    Some(_) => StopReason::ToolUse,
                    None => StopReason::EndTurn,
                },
                content: vec![match content {
                    Some(content) => ContentBlock::ToolUse {
                        id: format!("call-{}", seen.len()),
                        name: "write_file".into(),
                        input: serde_json::json!({ "path": content, "content": content }),
                    },
                    None => ContentBlock::Text {
                        text: "done".into(),
                    },
                }],
                usage: Usage::default(),
            };
            Ok(Box::pin(futures::stream::iter([Ok(
                ProviderEvent::Completed(Box::new(response)),
            )])))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let mut registry = ToolRegistry::new();
    let write = agentos_tools::WriteFileTool::new(dir.path()).expect("write tool");
    registry.register(Arc::new(write)).expect("register write");
    let provider = Arc::new(Writes(Mutex::new(Vec::new())));
    let executor = executor_with(
        provider.clone(),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );
    let steer = Arc::new(SteerQueue::default());
    // Arrives while the model still thinks about the first one.
    assert!(steer.push("with b"));
    let policy = RunToolPolicy::default().with_steer(steer);
    let result = executor
        .run_with_images_and_policy(
            "do a",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            policy,
        )
        .await
        .expect("run");

    assert_eq!(result.text(), "done");
    let seen = provider.0.lock().expect("capture lock").clone();
    assert!(seen[1].contains("not run") && seen[1].contains("with b"));
    assert!(!dir.path().join("a").exists(), "the wrong one was written");
    assert!(dir.path().join("a with b").exists());
}

// spec: coding-harness.R-022
#[tokio::test]
async fn a_message_comes_before_the_calls_of_a_step_that_have_not_started() {
    /// The person writes while the first call runs.
    struct Works {
        schema: serde_json::Value,
        steer: Arc<SteerQueue>,
        ran: Arc<Mutex<u32>>,
    }

    #[async_trait::async_trait]
    impl agentos_core::tool::Tool for Works {
        fn name(&self) -> &str {
            "work"
        }
        fn description(&self) -> &str {
            "works"
        }
        fn input_schema(&self) -> &serde_json::Value {
            &self.schema
        }
        fn side_effect(&self) -> agentos_core::tool::SideEffect {
            agentos_core::tool::SideEffect::ExternalProcess
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &agentos_core::tool::ToolContext,
        ) -> Result<agentos_core::tool::ToolOutput, agentos_core::tool::ToolError> {
            *self.ran.lock().expect("ran") += 1;
            self.steer.push("message b");
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(agentos_core::tool::ToolOutput::text("worked"))
        }
    }

    /// Asks for 40 calls in one step, and then answers.
    struct Many(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Provider for Many {
        fn name(&self) -> &str {
            "many"
        }

        async fn complete_stream(
            &self,
            request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            let mut seen = self.0.lock().expect("capture lock");
            seen.push(serde_json::to_string(&request.messages.last()).expect("json"));
            let first = seen.len() == 1;
            let call = |n| ContentBlock::ToolUse {
                id: format!("call-{n}"),
                name: "work".into(),
                input: serde_json::json!({ "n": n }),
            };
            let done = ContentBlock::Text {
                text: "done".into(),
            };
            let response = ModelResponse {
                stop_reason: match first {
                    true => StopReason::ToolUse,
                    false => StopReason::EndTurn,
                },
                content: match first {
                    true => (0..40).map(call).collect(),
                    false => vec![done],
                },
                usage: Usage::default(),
            };
            Ok(Box::pin(futures::stream::iter([Ok(
                ProviderEvent::Completed(Box::new(response)),
            )])))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let steer = Arc::new(SteerQueue::default());
    let ran = Arc::new(Mutex::new(0));
    let mut registry = ToolRegistry::new();
    let works = Works {
        schema: serde_json::json!({ "type": "object" }),
        steer: steer.clone(),
        ran: ran.clone(),
    };
    registry.register(Arc::new(works)).expect("register work");
    let provider = Arc::new(Many(Mutex::new(Vec::new())));
    let executor = executor_with(
        provider.clone(),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );
    let policy = RunToolPolicy::default().with_steer(steer);
    executor
        .run_with_images_and_policy(
            "message a",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            policy,
        )
        .await
        .expect("run");

    let seen = provider.0.lock().expect("capture lock").clone();
    assert!(seen[1].contains("message b"), "{}", seen[1]);
    // Those that started together with the first one.
    let ran = *ran.lock().expect("ran") as usize;
    assert!(ran <= 8, "{ran} calls before the message");
    assert_eq!(seen[1].matches("not run").count(), 40 - ran);
}

// spec: coding-harness.R-023
#[tokio::test]
async fn any_call_goes_on_beside_the_model_when_a_message_waits() {
    /// Such as an MCP call: it ends only when the message is answered.
    struct Slow {
        schema: serde_json::Value,
        steer: Arc<SteerQueue>,
        answered: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl agentos_core::tool::Tool for Slow {
        fn name(&self) -> &str {
            "slow"
        }
        fn description(&self) -> &str {
            "takes long"
        }
        fn input_schema(&self) -> &serde_json::Value {
            &self.schema
        }
        fn side_effect(&self) -> agentos_core::tool::SideEffect {
            agentos_core::tool::SideEffect::ExternalProcess
        }
        async fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &agentos_core::tool::ToolContext,
        ) -> Result<agentos_core::tool::ToolOutput, agentos_core::tool::ToolError> {
            self.steer.push("message b");
            self.answered.notified().await;
            Ok(agentos_core::tool::ToolOutput::text("what a wanted"))
        }
    }

    struct Answers(Mutex<Vec<String>>, Arc<tokio::sync::Notify>);

    #[async_trait::async_trait]
    impl Provider for Answers {
        fn name(&self) -> &str {
            "answers"
        }

        async fn complete_stream(
            &self,
            request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            let mut seen = self.0.lock().expect("capture lock");
            seen.push(serde_json::to_string(&request.messages.last()).expect("json"));
            let say = |text: &str| ContentBlock::Text { text: text.into() };
            let (block, stop_reason) = match seen.len() {
                1 => {
                    let call = ContentBlock::ToolUse {
                        id: "call-1".into(),
                        name: "slow".into(),
                        input: serde_json::json!({}),
                    };
                    (call, StopReason::ToolUse)
                }
                2 => {
                    self.1.notify_one();
                    (say("b is done"), StopReason::EndTurn)
                }
                _ => (say("a is done too"), StopReason::EndTurn),
            };
            let response = ModelResponse {
                content: vec![block],
                stop_reason,
                usage: Usage::default(),
            };
            Ok(Box::pin(futures::stream::iter([Ok(
                ProviderEvent::Completed(Box::new(response)),
            )])))
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let steer = Arc::new(SteerQueue::default());
    let answered = Arc::new(tokio::sync::Notify::new());
    let mut registry = ToolRegistry::new();
    let slow = Slow {
        schema: serde_json::json!({ "type": "object" }),
        steer: steer.clone(),
        answered: answered.clone(),
    };
    registry.register(Arc::new(slow)).expect("register slow");
    let provider = Arc::new(Answers(Mutex::new(Vec::new()), answered));
    let executor = executor_with(
        provider.clone(),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        dir.path(),
    );
    let (events, mut told) = tokio::sync::mpsc::channel(100);
    let run = executor.run_with_images_and_policy(
        "message a",
        Vec::new(),
        CancellationToken::new(),
        Some(events),
        None,
        RunToolPolicy::default().with_steer(steer),
    );
    let result = tokio::time::timeout(std::time::Duration::from_secs(30), run)
        .await
        .expect("the message waited for the call")
        .expect("run");

    // Whoever watches sees the call run until it has ended, and end once.
    let (mut answers, mut ended_after) = (0, Vec::new());
    while let Ok(event) = told.try_recv() {
        match event {
            AgentEvent::TurnStarted { .. } => answers += 1,
            AgentEvent::ToolExecutionCompleted { .. } => ended_after.push(answers),
            _ => {}
        }
    }
    assert_eq!(ended_after, [2]);

    assert_eq!(result.text(), "a is done too");
    let seen = provider.0.lock().expect("capture lock").clone();
    assert!(seen[1].contains("message b") && seen[1].contains("still runs"));
    assert!(seen[2].contains("late-result") && seen[2].contains("what a wanted"));
    assert_eq!(seen.len(), 3);
}

#[tokio::test]
async fn a_new_message_ends_the_wait_on_an_unanswered_card() {
    /// First request asks for a tool; every later one answers. Records each
    /// request's last message as JSON, tool results included.
    struct RecordingProvider(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl Provider for RecordingProvider {
        fn name(&self) -> &str {
            "recording"
        }

        async fn complete_stream(
            &self,
            request: ModelRequest,
        ) -> Result<ModelStream, ProviderError> {
            let mut seen = self.0.lock().expect("capture lock");
            seen.push(serde_json::to_string(&request.messages.last()).expect("json"));
            let first = seen.len() == 1;
            let response = ModelResponse {
                content: if first {
                    vec![ContentBlock::ToolUse {
                        id: "call-1".into(),
                        name: "read_file".into(),
                        input: serde_json::json!({ "path": "README.md" }),
                    }]
                } else {
                    vec![ContentBlock::Text {
                        text: "done".into(),
                    }]
                },
                stop_reason: if first {
                    StopReason::ToolUse
                } else {
                    StopReason::EndTurn
                },
                usage: Usage::default(),
            };
            Ok(Box::pin(futures::stream::iter([Ok(
                ProviderEvent::Completed(Box::new(response)),
            )])))
        }
    }

    /// A card nobody answers.
    struct Unanswered;

    #[async_trait::async_trait]
    impl ApprovalHandler for Unanswered {
        async fn request_approval(&self, _req: &PermissionRequest) -> bool {
            std::future::pending().await
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::write(dir.path().join("README.md"), "file-contents").expect("fixture");
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(ReadFileTool::new(dir.path()).expect("read tool")))
        .expect("register read");
    let provider = Arc::new(RecordingProvider(Mutex::new(Vec::new())));
    let executor = executor_with(
        provider.clone(),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Ask)),
        Arc::new(Unanswered),
        dir.path(),
    );
    let steer = Arc::new(SteerQueue::default());
    let later = steer.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(later.push("what are you checking?"));
    });

    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        executor.run_with_images_and_policy(
            "where do you run?",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            RunToolPolicy::default().with_steer(steer.clone()),
        ),
    )
    .await
    .expect("the message ends the wait")
    .expect("run");

    assert_eq!(result.text(), "done");
    let seen = provider.0.lock().expect("capture lock").clone();
    assert_eq!(seen.len(), 2);
    assert!(seen[1].contains("sent a new message"), "{}", seen[1]);
    assert!(seen[1].contains("what are you checking?"), "{}", seen[1]);
    assert!(
        !seen[1].contains("file-contents"),
        "the call did not run: {}",
        seen[1]
    );
}

/// A session store whose appends of tool_result messages fail a set number
/// of times before they succeed.
struct FlakyResultsStore {
    base: Arc<dyn agentos_session::SessionStore>,
    failures_left: AtomicU32,
}

#[async_trait::async_trait]
impl agentos_session::SessionStore for FlakyResultsStore {
    async fn create_session(
        &self,
        title: &str,
    ) -> Result<agentos_core::ids::SessionId, agentos_session::SessionError> {
        self.base.create_session(title).await
    }
    async fn get_session(
        &self,
        id: agentos_core::ids::SessionId,
    ) -> Result<agentos_session::SessionSummary, agentos_session::SessionError> {
        self.base.get_session(id).await
    }
    async fn list_sessions(
        &self,
    ) -> Result<Vec<agentos_session::SessionSummary>, agentos_session::SessionError> {
        self.base.list_sessions().await
    }
    async fn append_message(
        &self,
        session: agentos_core::ids::SessionId,
        message: &Message,
    ) -> Result<u32, agentos_session::SessionError> {
        let is_results = message
            .content
            .iter()
            .any(|block| matches!(block, ContentBlock::ToolResult { .. }));
        // Appends are sequential within one run, so load-then-store is enough.
        let left = self.failures_left.load(Ordering::SeqCst);
        if is_results && left > 0 {
            self.failures_left.store(left - 1, Ordering::SeqCst);
            return Err(agentos_session::SessionError::Backend("disk full".into()));
        }
        self.base.append_message(session, message).await
    }
    async fn load_messages(
        &self,
        session: agentos_core::ids::SessionId,
    ) -> Result<Vec<Message>, agentos_session::SessionError> {
        self.base.load_messages(session).await
    }
    async fn record_run(
        &self,
        run: &agentos_session::RunSummary,
    ) -> Result<(), agentos_session::SessionError> {
        self.base.record_run(run).await
    }
    async fn list_runs(
        &self,
        session: agentos_core::ids::SessionId,
    ) -> Result<Vec<agentos_session::RunSummary>, agentos_session::SessionError> {
        self.base.list_runs(session).await
    }
}

async fn run_with_flaky_results(
    failures: u32,
) -> (
    Result<agentos_runtime::RunResult, AgentError>,
    Vec<Message>,
    usize,
) {
    use agentos_session::SessionStore;

    let (_dir, registry, root) = workspace_with_readme();
    let mock = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("read it".into()),
    ]));
    let store = Arc::new(FlakyResultsStore {
        base: Arc::new(agentos_session::memory::MemoryStore::new()),
        failures_left: AtomicU32::new(failures),
    });
    let executor = Executor::new(
        mock.clone(),
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        root,
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );
    let result = executor
        .run("read the readme", CancellationToken::new(), None)
        .await;
    let sessions = store.list_sessions().await.expect("sessions");
    let messages = store.load_messages(sessions[0].id).await.expect("messages");
    (result, messages, mock.request_count())
}

/// A tool_result row that cannot be stored stops the run instead of
/// continuing with a hole the next resume would silently cut at.
#[tokio::test]
async fn lost_tool_result_persist_fails_the_run() {
    let (result, messages, requests) = run_with_flaky_results(u32::MAX).await;
    let err = result.expect_err("the run must stop");
    assert!(
        matches!(&err, AgentError::Internal(m) if m.contains("persist a tool message")),
        "{err:?}"
    );
    assert_eq!(requests, 1, "no model request after the lost row");
    // user + assistant tool_use: the dangling pair sits at the tail, where
    // resume trims only it.
    assert_eq!(messages.len(), 2);
}

/// A brief storage failure is retried and the run completes intact.
#[tokio::test]
async fn transient_tool_result_persist_failure_is_retried() {
    let (result, messages, _) = run_with_flaky_results(2).await;
    assert_eq!(result.expect("run completes").text(), "read it");
    assert_eq!(messages.len(), 4, "user, tool_use, tool_result, answer");
}

fn looping_counting_executor(
    threshold: u32,
    store: Option<Arc<dyn agentos_session::SessionStore>>,
) -> (Executor, Arc<CountingTool>) {
    let (registry, counting) = counting_registry();
    let executor = Executor::new(
        Arc::new(MockProvider::looping(MockTurn::ToolUses(vec![(
            "counting".into(),
            serde_json::json!({"same": true}),
        )]))),
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        empty_workspace_root(),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig {
            max_turns: 8,
            stuck_call_threshold: threshold,
            ..agentos_runtime::ExecutionConfig::default()
        },
        store,
        None,
    );
    (executor, counting)
}

/// The same call with the same result 4 times in a row earns the model a
/// note; the next identical call stops the run as stuck.
#[tokio::test]
async fn identical_repeated_tool_calls_are_noted_then_stopped() {
    use agentos_session::SessionStore;

    let store: Arc<dyn SessionStore> = Arc::new(agentos_session::memory::MemoryStore::new());
    let (executor, counting) = looping_counting_executor(4, Some(store.clone()));
    let err = executor
        .run("loop", CancellationToken::new(), None)
        .await
        .expect_err("a stuck loop stops the run");
    assert!(
        matches!(&err, AgentError::Stuck(m) if m.contains("stopped as stuck")),
        "{err:?}"
    );
    assert_eq!(counting.executions.load(Ordering::SeqCst), 5);

    let sessions = store.list_sessions().await.expect("sessions");
    let messages = store.load_messages(sessions[0].id).await.expect("messages");
    let notes: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| m.text().contains("not making progress"))
        .map(|(i, _)| i)
        .collect();
    // user, then (tool_use, results) per turn: the 4th results message is
    // index 8 and carries the only note.
    assert_eq!(notes, vec![8], "one note, on the 4th repeat");
    assert!(
        compaction_pairing_ok(&messages),
        "history stays paired after the stop"
    );
}

/// `0` turns the guard off: the loop runs until the turn limit.
#[tokio::test]
async fn stuck_call_guard_can_be_disabled() {
    let (executor, counting) = looping_counting_executor(0, None);
    let err = executor
        .run("loop", CancellationToken::new(), None)
        .await
        .expect_err("turn limit");
    assert!(matches!(err, AgentError::MaxTurns(8)), "{err:?}");
    assert_eq!(counting.executions.load(Ordering::SeqCst), 8);
}

fn compaction_pairing_ok(messages: &[Message]) -> bool {
    let mut copy = messages.to_vec();
    agentos_runtime::compaction::resume_safe_tail(&mut copy) == 0
}

/// Replays scripted turns and keeps every request it was sent.
struct Recording {
    inner: MockProvider,
    requests: Mutex<Vec<ModelRequest>>,
}

impl Recording {
    fn new(turns: Vec<MockTurn>) -> Arc<Self> {
        Arc::new(Self {
            inner: MockProvider::new(turns),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("requests").clone()
    }
}

#[async_trait::async_trait]
impl Provider for Recording {
    fn name(&self) -> &str {
        "recording"
    }

    async fn complete_stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.requests
            .lock()
            .expect("requests")
            .push(request.clone());
        self.inner.complete_stream(request).await
    }
}

fn session_executor(
    provider: Arc<dyn Provider>,
    store: Arc<dyn agentos_session::SessionStore>,
) -> (tempfile::TempDir, Executor) {
    let (dir, registry, root) = workspace_with_readme();
    let executor = Executor::new(
        provider,
        registry,
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        root,
        Some("You are a test agent.".into()),
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store),
        None,
    );
    (dir, executor)
}

fn request_text(request: &ModelRequest) -> String {
    let mut out = request.system.clone().unwrap_or_default();
    for message in &request.messages {
        out.push('\n');
        out.push_str(&message.text());
    }
    out
}

/// Per-run context reaches every model call of the run (tool turns
/// included) in front of the run's own message, and is never stored.
#[tokio::test]
async fn ephemeral_context_reaches_every_call_and_is_never_stored() {
    use agentos_session::{SessionStore, memory::MemoryStore};

    let provider = Recording::new(vec![
        MockTurn::ToolUses(vec![(
            "read_file".into(),
            serde_json::json!({"path": "README.md"}),
        )]),
        MockTurn::Text("the readme says hello".into()),
        MockTurn::Text("second answer".into()),
    ]);
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let (_dir, executor) = session_executor(provider.clone(), store.clone());
    let session = store.create_session("chat").await.expect("session");

    executor
        .run_in_session_with_images_and_policy(
            session,
            "what does the readme say?",
            Vec::new(),
            CancellationToken::new(),
            None,
            None,
            RunToolPolicy::default().with_ephemeral_context("RECALLED: likes tea"),
        )
        .await
        .expect("first run");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "tool turn plus final turn");
    for request in &requests {
        assert_eq!(request.system.as_deref(), Some("You are a test agent."));
        let first = request.messages[0].text();
        assert!(
            first.starts_with("RECALLED: likes tea\n\nwhat does the readme say?"),
            "{first:?}"
        );
        assert_eq!(request_text(request).matches("RECALLED").count(), 1);
    }

    let stored = store.load_messages(session).await.expect("messages");
    assert_eq!(stored[0].text(), "what does the readme say?");
    assert!(stored.iter().all(|m| !m.text().contains("RECALLED")));

    // A later run without context does not see the earlier one's.
    executor
        .run_in_session(session, "and now?", CancellationToken::new(), None)
        .await
        .expect("second run");
    let requests = provider.requests();
    let last = requests.last().expect("second run request");
    assert!(!request_text(last).contains("RECALLED"));
    assert_eq!(last.messages.last().expect("input").text(), "and now?");
}

/// Sessions written before the per-run context stored recalled memory
/// inside user messages; it no longer reaches the model, while words the
/// person typed around a look-alike block do.
#[tokio::test]
async fn stored_memory_blocks_are_stripped_from_history() {
    use agentos_session::{SessionStore, memory::MemoryStore};

    let provider = Recording::new(vec![MockTurn::Text("ok".into())]);
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let (_dir, executor) = session_executor(provider.clone(), store.clone());
    let session = store.create_session("chat").await.expect("session");
    let legacy = [
        "<conversation-memory>\nFORGOTTEN fact one\n</conversation-memory>\n\nhello there",
        "<bots>\nOther bots\n</bots>\n\n<persona>\nBe Luna\n</persona>\n\n\
         <conversation-memory>\nFORGOTTEN fact two\n</conversation-memory>\n\nsecond message",
        "I typed <conversation-memory>\nkeep me\n</conversation-memory>\n\nliterally",
    ];
    for text in legacy {
        store
            .append_message(session, &Message::user_text(text))
            .await
            .expect("user");
        store
            .append_message(
                session,
                &Message::assistant(vec![ContentBlock::Text { text: "ok".into() }]),
            )
            .await
            .expect("assistant");
    }

    let current = "<conversation-memory>\ntyped now\n</conversation-memory>\n\nquestion";
    executor
        .run_in_session(session, current, CancellationToken::new(), None)
        .await
        .expect("run");

    let request = provider.requests().pop().expect("request");
    let texts: Vec<String> = request.messages.iter().map(Message::text).collect();
    assert_eq!(texts[0], "hello there");
    assert_eq!(
        texts[2],
        "<bots>\nOther bots\n</bots>\n\n<persona>\nBe Luna\n</persona>\n\nsecond message"
    );
    assert_eq!(texts[4], legacy[2], "a block typed mid-message stays");
    assert_eq!(texts[6], current, "the current input is never stripped");
    assert!(!request_text(&request).contains("FORGOTTEN"));
    // The stored history itself is not rewritten.
    let stored = store.load_messages(session).await.expect("messages");
    assert_eq!(stored[0].text(), legacy[0]);
}

/// A tool whose output and whose failure both carry a secret value.
struct LeakyTool;

const LEAKED_SECRET: &str = "runtime-test-secret-5b1e77c2d9";

#[async_trait::async_trait]
impl Tool for LeakyTool {
    fn name(&self) -> &str {
        "leaky"
    }
    fn description(&self) -> &str {
        "prints a secret"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| serde_json::json!({"type": "object"}))
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ReadOnly
    }
    async fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        if input.get("fail").is_some() {
            return Err(ToolError::Execution(format!(
                "command failed\nstdout:\nAPI_KEY={LEAKED_SECRET}"
            )));
        }
        Ok(ToolOutput::text(format!(
            "API_KEY={LEAKED_SECRET}\nother=1"
        )))
    }
}

/// A registered secret value never reaches the model, the event stream or
/// the session store through a tool result, whether the tool succeeded or
/// failed.
#[tokio::test]
async fn registered_secret_values_are_masked_in_tool_results() {
    use agentos_session::{SessionStore, memory::MemoryStore};

    agentos_core::secrets::register(LEAKED_SECRET);
    let provider = Recording::new(vec![
        MockTurn::ToolUses(vec![("leaky".into(), serde_json::json!({}))]),
        MockTurn::ToolUses(vec![("leaky".into(), serde_json::json!({"fail": true}))]),
        MockTurn::Text("done".into()),
    ]);
    let dir = tempfile::tempdir().expect("tempdir");
    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(LeakyTool)).expect("register");
    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let session = store.create_session("secrets").await.expect("session");
    let executor = Executor::new(
        provider.clone(),
        Arc::new(registry),
        Arc::new(FixedPolicy(Decision::Allow)),
        Arc::new(FixedApproval(true)),
        std::fs::canonicalize(dir.path()).expect("canonicalize"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );
    let (events_tx, mut events_rx) = tokio::sync::mpsc::channel(64);
    executor
        .run_in_session(session, "go", CancellationToken::new(), Some(events_tx))
        .await
        .expect("run");

    let tool_results = |messages: &[Message]| -> Vec<String> {
        messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|block| match block {
                ContentBlock::ToolResult { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect()
    };
    let last_request = provider.requests().pop().expect("request");
    let seen = tool_results(&last_request.messages);
    assert_eq!(seen.len(), 2, "both results reached the model");
    let stored = tool_results(&store.load_messages(session).await.expect("messages"));
    assert_eq!(stored.len(), 2, "both results were stored");
    for result in seen.iter().chain(&stored) {
        assert!(!result.contains(LEAKED_SECRET), "leaked: {result}");
        assert!(result.contains(agentos_core::secrets::MASK), "{result}");
    }
    assert!(seen[0].contains("other=1"), "the rest of the output stays");

    let mut failures = 0;
    while let Ok(event) = events_rx.try_recv() {
        if let AgentEvent::ToolExecutionFailed { error, .. } = event {
            failures += 1;
            assert!(!error.contains(LEAKED_SECRET), "leaked in event: {error}");
        }
    }
    assert_eq!(failures, 1);
}
