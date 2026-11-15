//! Deterministic fault-injection scenarios for the agent runtime.
//!
//! Covers scenarios NOT already covered by `tests/executor.rs`:
//! connection drops mid-deltas, cancellation during model streaming, and
//! persistence write failures. Every test documents the invariants it
//! pins; cancellations are triggered from observed events, so all sync
//! points are deterministic and no wall-clock timing is involved.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use agentos_core::events::AgentEvent;
use agentos_core::message::Message;
use agentos_core::model::{ModelRequest, ProviderEvent};
use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::state::AgentState;
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use agentos_provider::{MockProvider, MockTurn};
use agentos_runtime::{AgentError, Executor};
use agentos_session::memory::MemoryStore;
use agentos_session::{RunSummary, SessionError, SessionStore, SessionSummary};
use agentos_tools::ToolRegistry;
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

struct AllowAll;

#[async_trait::async_trait]
impl PermissionPolicy for AllowAll {
    async fn evaluate(&self, _req: &PermissionRequest) -> Decision {
        Decision::Allow
    }
}

#[async_trait::async_trait]
impl ApprovalHandler for AllowAll {
    async fn request_approval(&self, _req: &PermissionRequest) -> bool {
        true
    }
}

/// Read-only tool with an empty schema; counts actual executions.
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
        static EMPTY_SCHEMA: OnceLock<serde_json::Value> = OnceLock::new();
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

/// Terminal lifecycle event counts: (completed, failed, cancelled).
fn terminal_counts(events: &[AgentEvent]) -> (usize, usize, usize) {
    (
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::RunCompleted { .. }))
            .count(),
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::RunFailed { .. }))
            .count(),
        events
            .iter()
            .filter(|e| matches!(e, AgentEvent::RunCancelled { .. }))
            .count(),
    )
}

/// Runs the executor and collects the full event stream.
async fn observed(
    executor: &Executor,
    input: &str,
) -> (
    Result<agentos_runtime::RunResult, AgentError>,
    Vec<AgentEvent>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let run = executor.run(input, CancellationToken::new(), Some(tx));
    let (result, events) = tokio::join!(run, async {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        events
    });
    (result, events)
}

/// The one run summary of the single session in `store`.
async fn recorded_run_state(store: &Arc<dyn SessionStore>) -> RunSummary {
    let sessions = store.list_sessions().await.expect("sessions");
    assert_eq!(sessions.len(), 1, "exactly one session");
    let mut runs = store.list_runs(sessions[0].id).await.expect("runs");
    assert_eq!(runs.len(), 1, "exactly one run summary");
    runs.pop().expect("run summary")
}

fn executor_for(
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    store: Option<Arc<dyn SessionStore>>,
) -> Executor {
    Executor::new(
        provider,
        registry,
        Arc::new(AllowAll),
        Arc::new(AllowAll),
        std::fs::canonicalize(std::env::temp_dir()).expect("workspace"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig::default(),
        store,
        None,
    )
}

/// Same as [`executor_for`] but with mid-stream retrying disabled, for
/// fixtures that pin the failure path itself (v0.6.2b change of the
/// default mid-stream contract).
fn executor_for_retry_off(
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    store: Option<Arc<dyn SessionStore>>,
) -> Executor {
    Executor::new(
        provider,
        registry,
        Arc::new(AllowAll),
        Arc::new(AllowAll),
        std::fs::canonicalize(std::env::temp_dir()).expect("workspace"),
        None,
        "mock/test-model".into(),
        agentos_runtime::ExecutionConfig {
            midstream_retry_attempts: 0,
            ..agentos_runtime::ExecutionConfig::default()
        },
        store,
        None,
    )
}

// ---------------------------------------------------------------------------
// Fault (a): provider connection drop mid-deltas
// ---------------------------------------------------------------------------

/// Scripted provider: one complete model stream per request.
struct ScriptedProvider {
    streams: Mutex<VecDeque<Vec<Result<ProviderEvent, ProviderError>>>>,
}

impl ScriptedProvider {
    fn new(streams: Vec<Vec<Result<ProviderEvent, ProviderError>>>) -> Self {
        Self {
            streams: Mutex::new(streams.into()),
        }
    }
}

#[async_trait::async_trait]
impl Provider for ScriptedProvider {
    fn name(&self) -> &str {
        "scripted"
    }

    async fn complete_stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let next = self
            .streams
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        match next {
            Some(items) => Ok(Box::pin(futures::stream::iter(items))),
            None => Err(ProviderError::Protocol(
                "scripted provider exhausted".into(),
            )),
        }
    }
}

/// Fault (a): two text deltas arrive, then the connection drops. Pinned
/// invariants: the run FAILS with a typed provider Network error (never
/// Completed from a partial stream); exactly ONE terminal event; no tool
/// executes (none was requested); the durable summary records Failed,
/// agreeing with the event stream.
///
/// v0.6.2b: mid-stream failures now retry by default (`ExecutionConfig`,
/// tests in executor.rs), so this fixture pins the disabled-retry
/// failure path; the success-after-retry and bounded-attempts paths live
/// in `midstream_truncation_retries_same_turn_and_completes` and
/// `midstream_retry_attempts_are_bounded`. The no-tool-execution
/// invariant holds with retrying enabled too: execution happens only
/// after `Completed`.
#[tokio::test]
async fn connection_drop_after_deltas_fails_the_run_without_tool_execution() {
    let counting = Arc::new(CountingTool::default());
    let mut registry = ToolRegistry::new();
    registry.register(counting.clone()).expect("register");

    let provider = ScriptedProvider::new(vec![vec![
        Ok(ProviderEvent::TextDelta {
            text: "partial".into(),
        }),
        Ok(ProviderEvent::TextDelta {
            text: " answer".into(),
        }),
        Err(ProviderError::Network(
            "connection dropped mid-deltas".into(),
        )),
    ]]);

    let store: Arc<dyn SessionStore> = Arc::new(MemoryStore::new());
    let executor =
        executor_for_retry_off(Arc::new(provider), Arc::new(registry), Some(store.clone()));
    let (result, events) = observed(&executor, "go").await;

    let result = result.expect_err("a dropped connection must fail the run");
    assert!(
        matches!(result, AgentError::Provider(ProviderError::Network(_))),
        "typed network error expected, got {result:?}"
    );
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
    assert_eq!(
        counting.executions.load(Ordering::SeqCst),
        0,
        "no tool may execute when only deltas were observed"
    );
    assert_eq!(recorded_run_state(&store).await.state, AgentState::Failed);
}

// ---------------------------------------------------------------------------
// Fault (b): cancellation during model streaming (no completion after)
// ---------------------------------------------------------------------------

/// A stream emitting one text delta whose next item never resolves: the
/// provider connection hangs mid-deltas.
struct HangingAfterFirstDelta;

#[async_trait::async_trait]
impl Provider for HangingAfterFirstDelta {
    fn name(&self) -> &str {
        "hanging"
    }

    async fn complete_stream(&self, _request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let items: Vec<Result<ProviderEvent, ProviderError>> =
            vec![Ok(ProviderEvent::TextDelta { text: "hi".into() })];
        let head = futures::stream::iter(items);
        let hung = futures::stream::unfold((), |()| async {
            futures::future::pending::<Option<(Result<ProviderEvent, ProviderError>, ())>>().await
        });
        let combined = head.chain(hung);
        Ok(Box::pin(combined) as ModelStream)
    }
}

/// Fault (b): the model stream hangs after its first delta and the user
/// cancels. Pinned invariants: the run ends Cancelled with exactly ONE
/// terminal event (`RunCancelled`); no `RunCompleted`/`RunFailed` is ever
/// emitted afterwards (no completion after cancel); no tool executes.
#[tokio::test]
async fn cancellation_during_model_streaming_never_completes_afterwards() {
    let counting = Arc::new(CountingTool::default());
    let mut registry = ToolRegistry::new();
    registry.register(counting.clone()).expect("register");

    let executor = executor_for(Arc::new(HangingAfterFirstDelta), Arc::new(registry), None);

    let cancel = CancellationToken::new();
    let watcher = cancel.clone();
    let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
    let run = executor.run("hang please", cancel, Some(tx));
    let (result, events) = tokio::join!(run, async move {
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            // Deterministic sync point: cancel once the first delta is
            // confirmed delivered to the event stream.
            if matches!(event, AgentEvent::ModelResponseChunk { .. }) {
                watcher.cancel();
            }
            events.push(event);
        }
        events
    });

    let result = result.expect_err("cancellation must abort the hanging stream");
    assert!(matches!(result, AgentError::Cancelled), "got {result:?}");
    assert_eq!(terminal_counts(&events), (0, 0, 1), "{events:?}");
    assert!(matches!(
        events.last(),
        Some(AgentEvent::RunCancelled { .. })
    ));
    assert_eq!(counting.executions.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// Fault (c): persistence write failures during a run
// ---------------------------------------------------------------------------

/// `SessionStore` wrapper injecting failures into selected methods while
/// delegating the rest to a real [`MemoryStore`]. Counts its append calls
/// so tests prove the fault was really injected.
struct FaultyStore {
    inner: MemoryStore,
    fail_create: bool,
    fail_append: bool,
    fail_record: bool,
    append_calls: AtomicUsize,
}

fn injected() -> SessionError {
    SessionError::Backend("injected persistence fault".into())
}

#[async_trait::async_trait]
impl SessionStore for FaultyStore {
    async fn create_session(
        &self,
        title: &str,
    ) -> Result<agentos_core::ids::SessionId, SessionError> {
        if self.fail_create {
            return Err(injected());
        }
        self.inner.create_session(title).await
    }

    async fn get_session(
        &self,
        id: agentos_core::ids::SessionId,
    ) -> Result<SessionSummary, SessionError> {
        self.inner.get_session(id).await
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, SessionError> {
        self.inner.list_sessions().await
    }

    async fn append_message(
        &self,
        id: agentos_core::ids::SessionId,
        message: &Message,
    ) -> Result<u32, SessionError> {
        self.append_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_append {
            return Err(injected());
        }
        self.inner.append_message(id, message).await
    }

    async fn load_messages(
        &self,
        id: agentos_core::ids::SessionId,
    ) -> Result<Vec<Message>, SessionError> {
        self.inner.load_messages(id).await
    }

    async fn record_run(&self, run: &RunSummary) -> Result<(), SessionError> {
        if self.fail_record {
            return Err(injected());
        }
        self.inner.record_run(run).await
    }

    async fn list_runs(
        &self,
        session: agentos_core::ids::SessionId,
    ) -> Result<Vec<RunSummary>, SessionError> {
        self.inner.list_runs(session).await
    }
}

/// Fault (c), case 1: every message append fails while the model asks for
/// one tool turn. Pinned invariants (ADR 0007 amendment: tool messages are
/// not best-effort): the user message failure is tolerated, the assistant
/// tool_use append is retried and then FAILS the run before the tool runs;
/// exactly one terminal event; the summary recorded by `record_run` agrees
/// with the event stream (Failed).
#[tokio::test]
async fn append_failures_of_tool_messages_fail_the_run() {
    let counting = Arc::new(CountingTool::default());
    let mut registry = ToolRegistry::new();
    registry.register(counting.clone()).expect("register");

    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![
        MockTurn::ToolUses(vec![("counting".into(), serde_json::json!({}))]),
        MockTurn::Text("finished anyway".into()),
    ]));

    let store = Arc::new(FaultyStore {
        inner: MemoryStore::new(),
        fail_create: false,
        fail_append: true,
        fail_record: false,
        append_calls: AtomicUsize::new(0),
    });
    let executor = executor_for(provider, Arc::new(registry), Some(store.clone()));
    let (result, events) = observed(&executor, "persist through faults").await;

    let err = result.expect_err("a lost tool message must fail the run");
    assert!(
        matches!(&err, AgentError::Internal(m) if m.contains("persist a tool message")),
        "{err:?}"
    );
    assert_eq!(terminal_counts(&events), (0, 1, 0), "{events:?}");
    assert_eq!(counting.executions.load(Ordering::SeqCst), 0);
    // One user message append, then three tool_use attempts.
    assert_eq!(store.append_calls.load(Ordering::SeqCst), 4);
    let summary = recorded_run_state(&(store as Arc<dyn SessionStore>)).await;
    assert_eq!(summary.state, AgentState::Failed);
}

/// Fault (c), case 2: `create_session` fails. Pinned invariants: the
/// backend failure surfaces BEFORE any run lifecycle event (no `RunStarted`,
/// no terminal) — the run never claims to have run, so no terminal can ever
/// be recorded for a session that does not exist, and the outcome is a
/// typed error, not a silent success.
#[tokio::test]
async fn create_session_failure_fails_the_run_before_any_lifecycle_event() {
    let counting = Arc::new(CountingTool::default());
    let mut registry = ToolRegistry::new();
    registry.register(counting).expect("register");

    let provider: Arc<dyn Provider> = Arc::new(MockProvider::new(vec![MockTurn::Text(
        "unreachable".into(),
    )]));

    let store = Arc::new(FaultyStore {
        inner: MemoryStore::new(),
        fail_create: true,
        fail_append: false,
        fail_record: false,
        append_calls: AtomicUsize::new(0),
    });
    let executor = executor_for(provider, Arc::new(registry), Some(store.clone()));
    let (result, events) = observed(&executor, "cannot even start").await;

    let result_message = format!("{result:?}");
    let result = result.expect_err("session creation failure must surface");
    assert!(
        matches!(result, AgentError::Internal(msg) if msg.contains("creating session")),
        "typed error mentioning the cause expected, got {result_message}"
    );
    assert!(
        events.is_empty(),
        "no lifecycle events before the session exists: {events:?}"
    );
}
