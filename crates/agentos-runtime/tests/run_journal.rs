//! The runtime saves the start of every tool call before the tool runs, and
//! its result as soon as it ends (ADR 0055).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_core::run_journal::{RunJournal, RunProgress};
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use agentos_provider::{MockProvider, MockTurn};
use agentos_runtime::{AgentError, ExecutionConfig, Executor, RunResult, RunToolPolicy};
use agentos_tools::ToolRegistry;
use serde_json::json;
use tokio_util::sync::CancellationToken;

const SECRET: &str = "journal-test-secret-91c0aa7e14";

/// What happened, in order: journal calls and tool runs in one list.
type Log = Arc<Mutex<Vec<String>>>;

#[derive(Debug)]
struct LoggingJournal {
    log: Log,
    refuse_start: bool,
}

#[async_trait::async_trait]
impl RunJournal for LoggingJournal {
    async fn began(&self, _position: usize) -> Result<(), String> {
        Ok(())
    }

    async fn answered(&self, _progress: &RunProgress) -> Result<(), String> {
        Ok(())
    }

    async fn started(&self, _call: &String, tool: &str) -> Result<(), String> {
        if self.refuse_start {
            return Err("disk full".into());
        }
        self.log
            .lock()
            .expect("log")
            .push(format!("started {tool}"));
        Ok(())
    }

    async fn finished(&self, _call: &String, content: &str, is_error: bool) -> Result<(), String> {
        self.log
            .lock()
            .expect("log")
            .push(format!("finished error={is_error} {content}"));
        Ok(())
    }
}

/// Writes itself into the log; `hang` never ends and `fail` returns an error
/// with a secret in it.
struct ActingTool {
    log: Log,
    runs: AtomicUsize,
    cancel: CancellationToken,
}

#[async_trait::async_trait]
impl Tool for ActingTool {
    fn name(&self) -> &str {
        "act"
    }
    fn description(&self) -> &str {
        "acts"
    }
    fn input_schema(&self) -> &serde_json::Value {
        static SCHEMA: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
        SCHEMA.get_or_init(|| json!({"type": "object"}))
    }
    fn side_effect(&self) -> SideEffect {
        SideEffect::ExternalProcess
    }
    async fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        self.log.lock().expect("log").push("ran".into());
        if input.get("hang").is_some() {
            self.cancel.cancel();
            std::future::pending::<()>().await;
        }
        if input.get("fail").is_some() {
            return Err(ToolError::Execution(format!("key={SECRET}")));
        }
        Ok(ToolOutput::text("acted"))
    }
}

struct Fixed(Decision);

#[async_trait::async_trait]
impl PermissionPolicy for Fixed {
    async fn evaluate(&self, _request: &PermissionRequest) -> Decision {
        self.0
    }
}

#[async_trait::async_trait]
impl ApprovalHandler for Fixed {
    async fn request_approval(&self, _request: &PermissionRequest) -> bool {
        false
    }
}

struct Outcome {
    result: Result<RunResult, AgentError>,
    log: Vec<String>,
    runs: usize,
    /// Every tool result the model was sent.
    seen: String,
}

/// One call of the tool with this input, then a final answer.
async fn run_one_call(input: serde_json::Value, decision: Decision, refuse_start: bool) -> Outcome {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = Log::default();
    let cancel = CancellationToken::new();
    let tool = Arc::new(ActingTool {
        log: log.clone(),
        runs: AtomicUsize::new(0),
        cancel: cancel.clone(),
    });
    let mut registry = ToolRegistry::new();
    registry.register(tool.clone()).expect("register");
    let store: Arc<dyn agentos_session::SessionStore> =
        Arc::new(agentos_session::memory::MemoryStore::new());
    let session = store.create_session("journal").await.expect("session");
    let executor = Executor::new(
        Arc::new(MockProvider::new(vec![
            MockTurn::ToolUses(vec![("act".into(), input)]),
            MockTurn::Text("done".into()),
        ])),
        Arc::new(registry),
        Arc::new(Fixed(decision)),
        Arc::new(Fixed(decision)),
        std::fs::canonicalize(dir.path()).expect("canonicalize"),
        None,
        "mock/test-model".into(),
        ExecutionConfig::default(),
        Some(store.clone()),
        None,
    );
    let journal = Arc::new(LoggingJournal {
        log: log.clone(),
        refuse_start,
    });
    let result = executor
        .run_in_session_with_images_and_policy(
            session,
            "go",
            Vec::new(),
            cancel,
            None,
            None,
            RunToolPolicy::default().with_journal(journal),
        )
        .await;
    let messages = store.load_messages(session).await.expect("messages");
    let log = log.lock().expect("log").clone();
    Outcome {
        result,
        log,
        runs: tool.runs.load(Ordering::SeqCst),
        seen: serde_json::to_string(&messages).expect("json"),
    }
}

// spec: durable-execution.R-004
#[tokio::test]
async fn the_start_of_a_call_is_saved_before_its_tool_runs() {
    let outcome = run_one_call(json!({}), Decision::Allow, false).await;
    outcome.result.expect("run");
    assert_eq!(
        outcome.log,
        ["started act", "ran", "finished error=false acted"]
    );
}

// spec: durable-execution.R-004
#[tokio::test]
async fn a_tool_does_not_run_when_its_start_cannot_be_saved() {
    let outcome = run_one_call(json!({}), Decision::Allow, true).await;
    assert_eq!(outcome.result.expect("the model is told").text(), "done");
    assert_eq!(outcome.runs, 0);
    assert!(outcome.log.is_empty(), "{:?}", outcome.log);
    assert!(
        outcome.seen.contains("could not be saved"),
        "{}",
        outcome.seen
    );
}

// spec: durable-execution.R-005
#[tokio::test]
async fn a_saved_result_has_its_secrets_masked() {
    agentos_core::secrets::register(SECRET);
    let outcome = run_one_call(json!({"fail": true}), Decision::Allow, false).await;
    outcome.result.expect("run");
    let saved = outcome.log.last().expect("a saved result");
    assert!(saved.starts_with("finished error=true"), "{saved}");
    assert!(!saved.contains(SECRET), "leaked: {saved}");
    assert!(saved.contains(agentos_core::secrets::MASK), "{saved}");
}

#[tokio::test]
async fn a_denied_call_is_not_saved_as_started() {
    let outcome = run_one_call(json!({}), Decision::Deny, false).await;
    outcome.result.expect("run");
    assert!(outcome.log.is_empty(), "{:?}", outcome.log);
}

/// What a cancelled call did is unknown, so it must not look finished.
#[tokio::test]
async fn a_cancelled_call_has_a_start_and_no_result() {
    let outcome = run_one_call(json!({"hang": true}), Decision::Allow, false).await;
    assert!(outcome.result.expect_err("cancelled").is_cancellation());
    assert_eq!(outcome.log, ["started act", "ran"]);
}
