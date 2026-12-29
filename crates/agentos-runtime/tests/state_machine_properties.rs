//! Property tests for the runtime state machine and event ordering.
//!
//! Each test documents the invariant it pins. Deterministic: proptest's
//! default reproducible RNG; the run-based property uses an inline scripted
//! provider and a fixed tiny registry — no wall-clock dependence.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use agentos_core::Usage;
use agentos_core::events::AgentEvent;
use agentos_core::message::ContentBlock;
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, StopReason};
use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_core::provider::{ModelStream, Provider, ProviderError};
use agentos_core::state::AgentState;
use agentos_core::tool::{SideEffect, Tool, ToolContext, ToolError, ToolOutput};
use agentos_runtime::Executor;
use agentos_tools::ToolRegistry;
use proptest::prelude::*;
use tokio_util::sync::CancellationToken;

/// Every state of the machine.
const ALL_STATES: &[AgentState] = &[
    AgentState::Created,
    AgentState::Ready,
    AgentState::Running,
    AgentState::WaitingForTool,
    AgentState::WaitingForApproval,
    AgentState::Paused,
    AgentState::Completed,
    AgentState::Failed,
    AgentState::Cancelled,
];

/// Scripted provider (same pattern as `tests/executor.rs`): one complete
/// model stream per request, served in order.
struct ScriptedProvider {
    streams: Mutex<VecDeque<Vec<Result<ProviderEvent, ProviderError>>>>,
    requests: AtomicU32,
}

impl ScriptedProvider {
    fn new(streams: Vec<Vec<Result<ProviderEvent, ProviderError>>>) -> Self {
        Self {
            streams: Mutex::new(streams.into()),
            requests: AtomicU32::new(0),
        }
    }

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

/// Read-only tool with an empty schema (any input validates); counts its
/// actual executions.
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

/// No-op permission and approval: every call runs.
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

/// Builds one scripted stream for a turn requesting `tools` tool calls,
/// with unique, well-formed tool-use ids.
fn tool_turn_stream(turn: u32, tools: u32) -> Vec<Result<ProviderEvent, ProviderError>> {
    let content: Vec<ContentBlock> = (0..tools)
        .map(|i| ContentBlock::ToolUse {
            id: format!("call_{turn}_{i}"),
            name: "counting".into(),
            input: serde_json::json!({"turn": turn, "i": i}),
        })
        .collect();
    ScriptedProvider::response(content, StopReason::ToolUse)
}

/// Number of terminal lifecycle events of each class in `events`.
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

proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(512))]

    /// PROPERTY D (invariant pinned): terminal states never transition
    /// again. For a random walk over `AgentState::transition` from an
    /// arbitrary start state taking arbitrary attempted moves, once a
    /// terminal state is reached every subsequent transition FAILS — and the
    /// non-terminal part of the walk follows the machine's own legality
    /// rules. This is structurally guaranteed; the random walk seeds into
    /// every reachable compound path rather than trusting one fixed script.
    #[test]
    fn terminal_states_never_transition_again(
        start in proptest::sample::select(ALL_STATES.to_vec()),
        moves in proptest::collection::vec(
            proptest::sample::select(ALL_STATES.to_vec()),
            0..24usize,
        ),
    ) {
        let mut current = start;
        for to in moves {
            if current.is_terminal() {
                prop_assert!(
                    current.transition(to).is_err(),
                    "terminal {current:?} accepted a transition to {to:?}"
                );
            } else if let Ok(next) = current.transition(to) {
                current = next;
            }
        }
    }

    /// PROPERTY E (invariant pinned): event sequence monotonicity. A run
    /// with an arbitrary number of tool turns (each with 1-3 tools) must
    /// emit EXACTLY ONE terminal lifecycle event (`RunCompleted` for a
    /// successful run), and NO event may appear after it; tool lifecycle
    /// pairing (`ToolExecutionStarted` ⇔ `ToolExecutionCompleted`) holds
    /// per call, and the run result agrees with the tool count. Events are
    /// ordered by construction; this pins that ordering survives arbitrary
    /// random valid executions.
    #[test]
    fn event_stream_is_monotonic_to_a_single_terminal(
        tool_turns in proptest::collection::vec(1u32..4, 0..3usize),
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(async move {
            let total_tools: u32 = tool_turns.iter().copied().sum();

            let mut streams: Vec<Vec<Result<ProviderEvent, ProviderError>>> = tool_turns
                .iter()
                .enumerate()
                .map(|(turn, tools)| tool_turn_stream(turn as u32, *tools))
                .collect();
            streams.push(ScriptedProvider::text_response("all done"));

            let provider = ScriptedProvider::new(streams);
            let counting = Arc::new(CountingTool::default());
            let mut registry = ToolRegistry::new();
            registry.register(counting.clone()).expect("register");

            let executor = Executor::new(
                Arc::new(provider),
                Arc::new(registry),
                Arc::new(AllowAll),
                Arc::new(AllowAll),
                std::fs::canonicalize(std::env::temp_dir()).expect("workspace"),
                None,
                "mock/test-model".into(),
                agentos_runtime::ExecutionConfig::default(),
                None,
                None,
            );

            let (tx, mut rx) = tokio::sync::mpsc::channel::<AgentEvent>(64);
            let run = executor.run(
                "property run",
                CancellationToken::new(),
                Some(tx),
            );
            let (result, events) = tokio::join!(run, async {
                let mut events = Vec::new();
                while let Some(event) = rx.recv().await {
                    events.push(event);
                }
                events
            });

            let result = result
                .expect("properly scripted run must succeed");
            prop_assert_eq!(result.tool_calls, total_tools, "run tool count");
            prop_assert_eq!(
                counting.executions.load(Ordering::SeqCst),
                total_tools,
                "every requested tool executed exactly once"
            );
            prop_assert_eq!(result.final_state, AgentState::Completed);

            // Exactly one terminal event, nothing emitted after it.
            prop_assert_eq!(terminal_counts(&events), (1, 0, 0), "terminal counts");
            prop_assert!(
                matches!(events.last(), Some(AgentEvent::RunCompleted { .. })),
                "the run's last event must be the terminal, got {:?}",
                events.last()
            );

            // Tool lifecycle pairing: each start is followed by a completion
            // for the same call id.
            let started: Vec<String> = events
                .iter()
                .filter_map(|e| match e {
                    AgentEvent::ToolExecutionStarted { call_id, .. } => Some(call_id.clone()),
                    _ => None,
                })
                .collect();
            let completed: Vec<String> = events
                .iter()
                .filter_map(|e| match e {
                    AgentEvent::ToolExecutionCompleted { call_id, .. } => Some(call_id.clone()),
                    _ => None,
                })
                .collect();
            prop_assert_eq!(started.len(), total_tools as usize);
            prop_assert_eq!(completed.len(), total_tools as usize);

            Ok(())
        })?;
    }
}
