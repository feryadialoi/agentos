//! The agent execution loop.

use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use agentos_core::events::{AgentEvent, ToolCallView};
use agentos_core::ids::{RunId, SessionId, ToolCallId};
use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, Usage};
use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_core::provider::Provider;
use agentos_core::state::AgentState;
use agentos_core::tool::{SideEffect, ToolContext, ToolError};

use agentos_session::SessionStore;

use agentos_tools::ToolRegistry;
use agentos_tools::registry::validate_arguments;

use crate::compaction::{ContextCompactor, pairing_is_intact};
use crate::error::AgentError;

/// Tunables of the execution loop.
#[derive(Debug, Clone)]
pub struct ExecutionConfig {
    /// Maximum model turns (a turn = one model request). Guards against
    /// tool-call loops.
    pub max_turns: u32,
    /// Maximum tool calls executed concurrently within one turn.
    pub tool_concurrency: usize,
    /// `max_tokens` sent to the provider.
    pub max_output_tokens: u32,
    /// Sampling temperature, if set.
    pub temperature: Option<f32>,
    /// Approximate upper bound on conversation tokens ahead of a new model
    /// request; the run fails fast instead of silently overflowing the
    /// provider's context window (ADR 0008). `None` disables the guard.
    pub max_context_tokens: Option<u64>,
    /// Soft threshold that triggers compaction (before the hard guard).
    /// Compaction runs when this is set, a compactor is installed, and the
    /// estimate exceeds the threshold.
    pub compaction_threshold: Option<u64>,
    /// How many trailing messages compaction always keeps.
    pub compact_keep_last: usize,
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            max_turns: 32,
            tool_concurrency: 4,
            max_output_tokens: 8192,
            temperature: None,
            max_context_tokens: None,
            compaction_threshold: None,
            compact_keep_last: 8,
        }
    }
}

/// Outcome of a successful run.
#[derive(Debug, Clone)]
pub struct RunResult {
    pub run_id: RunId,
    /// Durable session owning this conversation, when persistence is on.
    pub session_id: Option<SessionId>,
    /// Final assistant text.
    pub text: String,
    pub usage: Usage,
    pub turns: u32,
    pub tool_calls: u32,
    pub final_state: AgentState,
}

impl RunResult {
    /// Final assistant text.
    pub fn text(&self) -> &str {
        &self.text
    }
}

type EventSink = Option<mpsc::Sender<AgentEvent>>;

/// Validates a state transition, records it, and reports internal errors.
async fn transition(
    state: &mut AgentState,
    events: &EventSink,
    run_id: RunId,
    to: AgentState,
) -> Result<(), AgentError> {
    match state.transition(to) {
        Ok(next) => {
            *state = next;
            emit(
                events,
                AgentEvent::RunStateEntered {
                    run_id,
                    state: next,
                },
            )
            .await;
            Ok(())
        }
        Err(e) => Err(AgentError::Internal(e.to_string())),
    }
}

/// Session persistence for a run (best-effort; see ADR 0007).
struct SessionHandle {
    store: Arc<dyn SessionStore>,
    id: SessionId,
}

impl SessionHandle {
    /// Appends a message; storage failures are logged, never fatal, so the
    /// model-visible conversation cannot be corrupted by backend issues.
    async fn persist(&self, message: &Message) {
        if let Err(e) = self.store.append_message(self.id, message).await {
            tracing::error!(session = %self.id, error = %e, "failed to persist message");
        }
    }

    async fn record(&self, run: &AgentRunSummary) {
        let summary = self.to_summary(run);
        if let Err(_e) = self.store.record_run(&summary).await {}
    }

    fn to_summary(&self, run: &AgentRunSummary) -> agentos_session::RunSummary {
        agentos_session::RunSummary {
            run_id: run.run_id,
            session_id: self.id,
            model: run.model.clone(),
            turns: run.turns,
            tool_calls: run.tool_calls,
            input_tokens: run.usage.input_tokens,
            output_tokens: run.usage.output_tokens,
            state: run.state,
            started_at_ms: run.started_at_ms,
            finished_at_ms: now_ms(),
        }
    }
}

#[derive(Clone)]
struct AgentRunSummary {
    run_id: RunId,
    model: String,
    turns: u32,
    tool_calls: u32,
    usage: Usage,
    state: AgentState,
    started_at_ms: u64,
}

/// Epoch-milliseconds helper for run records.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Approximate token estimate of a plain text fragment.
///
/// Characters/4 heuristic: cheap, provider-independent, accurate enough for
/// budgeting. Not billing data.
fn estimate_tokens_text(text: &str) -> u64 {
    u64::try_from(text.chars().count() / 4).unwrap_or(u64::MAX)
}

/// Approximate conversation size ahead of the next model request.
fn estimate_conversation(messages: &[Message], system: Option<&str>) -> u64 {
    let mut total = system
        .map(estimate_tokens_text)
        .unwrap_or(0)
        .saturating_add(8);
    for message in messages {
        total = total.saturating_add(4);
        for block in &message.content {
            match block {
                ContentBlock::Text { text } => {
                    total = total.saturating_add(estimate_tokens_text(text));
                }
                ContentBlock::ToolUse { name, input, .. } => {
                    total = total.saturating_add(estimate_tokens_text(name));
                    total = total.saturating_add(estimate_tokens_text(&input.to_string()));
                }
                ContentBlock::ToolResult { content, .. } => {
                    total = total.saturating_add(estimate_tokens_text(content));
                }
            }
        }
    }
    total
}

/// Executes the model-tool-model loop.
pub struct Executor {
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    permission: Arc<dyn PermissionPolicy>,
    approval: Arc<dyn ApprovalHandler>,
    workspace: std::path::PathBuf,
    system: Option<String>,
    model: String,
    config: ExecutionConfig,
    store: Option<Arc<dyn SessionStore>>,
    compactor: Option<Arc<dyn ContextCompactor>>,
}

impl Executor {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        permission: Arc<dyn PermissionPolicy>,
        approval: Arc<dyn ApprovalHandler>,
        workspace: std::path::PathBuf,
        system: Option<String>,
        model: String,
        config: ExecutionConfig,
        store: Option<Arc<dyn SessionStore>>,
        compactor: Option<Arc<dyn ContextCompactor>>,
    ) -> Self {
        Self {
            provider,
            registry,
            permission,
            approval,
            workspace,
            system,
            model,
            config,
            store,
            compactor,
        }
    }

    /// Runs the agent loop for one user input.
    ///
    /// With a session store configured this creates a fresh durable session
    /// and returns its id in [`RunResult::session_id`]; resume with
    /// [`Executor::run_in_session`]. Without a store the run is ephemeral.
    ///
    /// Cancellation: cancelling the token aborts the run at the next await
    /// point; in-flight tools observe a child token via their
    /// [`ToolContext`].
    ///
    /// Events: when `events` is `Some`, every event is sent through the
    /// bounded channel (backpressure if the consumer is slow). A dropped
    /// consumer is tolerated; the run continues without observation.
    pub async fn run(
        &self,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
    ) -> Result<RunResult, AgentError> {
        self.run_with_approval(input, cancel, events, None).await
    }

    /// Like [`Executor::run`], with a per-run approval handler override.
    ///
    /// The override (when `Some`) replaces the executor-wide handler for
    /// `Decision::Ask` resolutions in this run only; other concurrent runs
    /// are unaffected. This is how external controllers (e.g. the HTTP
    /// server) correlate approvals with their own execution identity
    /// without rebuilding the executor.
    pub async fn run_with_approval(
        &self,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<RunResult, AgentError> {
        let session = match &self.store {
            None => None,
            Some(store) => {
                // Title from the first user input; long inputs truncate at a
                // character boundary.
                let title: String = input.trim_start().chars().take(80).collect();
                let id = store
                    .create_session(&title)
                    .await
                    .map_err(|e| AgentError::Internal(format!("creating session: {e}")))?;
                Some(SessionHandle {
                    store: store.clone(),
                    id,
                })
            }
        };
        self.drive(session, Vec::new(), input, cancel, events, approval)
            .await
    }

    /// Continues an existing durable session with a new user input.
    pub async fn run_in_session(
        &self,
        session_id: SessionId,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
    ) -> Result<RunResult, AgentError> {
        self.run_in_session_with_approval(session_id, input, cancel, events, None)
            .await
    }

    /// Like [`Executor::run_in_session`], with a per-run approval handler
    /// override (see [`Executor::run_with_approval`]).
    pub async fn run_in_session_with_approval(
        &self,
        session_id: SessionId,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
        approval: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<RunResult, AgentError> {
        let store = self
            .store
            .clone()
            .ok_or_else(|| AgentError::Internal("no session store is configured".into()))?;
        // Surface backend errors from loading; a missing session is fatal
        // for resume semantics, unlike transient persist failures.
        let history = store
            .load_messages(session_id)
            .await
            .map_err(|e| AgentError::Internal(format!("loading session: {e}")))?;
        // Recovery semantics (ADR 0013): a run interrupted between
        // persisting an assistant tool-use and its result leaves a
        // dangling pair at the tail; providers reject that on resume.
        // Trim to the last intact boundary instead of failing.
        let mut history = history;
        let dropped = crate::compaction::resume_safe_tail(&mut history);
        if dropped > 0 {
            tracing::warn!(
                session = %session_id,
                dropped,
                "dropped tail messages from an interrupted run to restore tool-use pairing"
            );
        }
        self.drive(
            Some(SessionHandle {
                store,
                id: session_id,
            }),
            history,
            input,
            cancel,
            events,
            approval,
        )
        .await
    }

    async fn drive(
        &self,
        session: Option<SessionHandle>,
        history: Vec<Message>,
        input: &str,
        cancel: CancellationToken,
        events: EventSink,
        approval_override: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<RunResult, AgentError> {
        let run_id = RunId::new();
        let started_at_ms = now_ms();
        let mut state = AgentState::Created;

        transition(&mut state, &events, run_id, AgentState::Ready).await?;
        agentos_core::metrics::global().run_started();
        emit(
            &events,
            AgentEvent::RunStarted {
                run_id,
                model: self.model.clone(),
            },
        )
        .await;
        transition(&mut state, &events, run_id, AgentState::Running).await?;

        let mut usage = Usage::default();
        let mut turn: u32 = 0;
        let mut tool_calls_total: u32 = 0;
        let mut final_text = String::new();

        let mut messages = history;
        let user_message = Message::user_text(input);
        if let Some(handle) = &session {
            handle.persist(&user_message).await;
        }
        messages.push(user_message);

        let outcome = self
            .drive_loop(
                &mut state,
                cancel,
                &events,
                run_id,
                &mut messages,
                &mut usage,
                &mut turn,
                &mut tool_calls_total,
                &mut final_text,
                &session,
                approval_override,
            )
            .await;

        let summary = AgentRunSummary {
            run_id,
            model: self.model.clone(),
            turns: turn,
            tool_calls: tool_calls_total,
            usage,
            state: if let Err(e) = &outcome {
                if e.is_cancellation() {
                    AgentState::Cancelled
                } else {
                    AgentState::Failed
                }
            } else {
                AgentState::Completed
            },
            started_at_ms,
        };

        match outcome {
            Ok(()) => {
                transition(&mut state, &events, run_id, AgentState::Completed).await?;
                if let Some(handle) = &session {
                    handle.record(&summary).await;
                }
                agentos_core::metrics::global().run_completed();
                emit(
                    &events,
                    AgentEvent::RunCompleted {
                        run_id,
                        usage,
                        turns: turn,
                    },
                )
                .await;
                Ok(RunResult {
                    run_id,
                    session_id: session.map(|handle| handle.id),
                    text: final_text,
                    usage,
                    turns: turn,
                    tool_calls: tool_calls_total,
                    final_state: state,
                })
            }
            Err(err) => {
                let terminal = if err.is_cancellation() {
                    AgentState::Cancelled
                } else {
                    AgentState::Failed
                };
                let _ = state.transition(terminal).map(|next| state = next);
                if let Some(handle) = &session {
                    handle.record(&summary).await;
                }
                let metrics = agentos_core::metrics::global();
                if err.is_cancellation() {
                    metrics.run_cancelled();
                    emit(&events, AgentEvent::RunCancelled { run_id }).await;
                } else {
                    metrics.run_failed();
                    emit(
                        &events,
                        AgentEvent::RunFailed {
                            run_id,
                            error: err.to_string(),
                        },
                    )
                    .await;
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn drive_loop(
        &self,
        state: &mut AgentState,
        cancel: CancellationToken,
        events: &EventSink,
        run_id: RunId,
        messages: &mut Vec<Message>,
        usage: &mut Usage,
        turn: &mut u32,
        tool_calls_total: &mut u32,
        final_text: &mut String,
        session: &Option<SessionHandle>,
        approval_override: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<(), AgentError> {
        loop {
            if cancel.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            *turn += 1;
            if *turn > self.config.max_turns {
                return Err(AgentError::MaxTurns(self.config.max_turns));
            }

            // Context budget guard (ADR 0008): compact first when a
            // compactor is installed and the soft threshold is exceeded;
            // fail fast before sending a request the provider will reject.
            if let Some(limit) = self.config.max_context_tokens {
                let estimate = estimate_conversation(messages, self.system.as_deref());
                if let (Some(threshold), Some(compactor)) =
                    (self.config.compaction_threshold, self.compactor.as_ref())
                {
                    if estimate > threshold.min(limit) {
                        let compacted = compactor
                            .compact(messages, self.config.compact_keep_last)
                            .await
                            .map_err(|e| AgentError::Internal(e.to_string()))?;
                        if !pairing_is_intact(&compacted) {
                            return Err(AgentError::Internal(
                                "compactor broke tool-use/result pairing".into(),
                            ));
                        }
                        let after = estimate_conversation(&compacted, self.system.as_deref());
                        agentos_core::metrics::global().compaction();
                        tracing::info!(
                            dropped = messages.len().saturating_sub(compacted.len()),
                            before = estimate,
                            after,
                            "context compacted"
                        );
                        emit(
                            events,
                            AgentEvent::ContextCompacted {
                                dropped: u32::try_from(
                                    messages.len().saturating_sub(compacted.len()),
                                )
                                .unwrap_or(u32::MAX),
                                estimate_before: estimate,
                                estimate_after: after,
                            },
                        )
                        .await;
                        *messages = compacted;
                        // Re-measure post-compaction for the hard guard.
                        let estimate = estimate_conversation(messages, self.system.as_deref());
                        if estimate > limit {
                            return Err(AgentError::ContextOverflow { estimate, limit });
                        }
                    }
                }
                if estimate > limit {
                    return Err(AgentError::ContextOverflow { estimate, limit });
                }
            }

            emit(events, AgentEvent::TurnStarted { index: *turn }).await;

            let request = ModelRequest {
                model: self.model.clone(),
                system: self.system.clone(),
                messages: messages.clone(),
                tools: self.registry.definitions(),
                max_output_tokens: self.config.max_output_tokens,
                temperature: self.config.temperature,
            };

            let mut stream = self
                .provider
                .complete_stream(request)
                .await
                .map_err(AgentError::from)?;

            let response: ModelResponse = loop {
                tokio::select! {
                    _ = cancel.cancelled() => return Err(AgentError::Cancelled),
                    item = stream.next() => match item {
                        None => return Err(AgentError::Internal(
                            "provider stream ended without a terminal event".into(),
                        )),
                        Some(Err(e)) => return Err(e.into()),
                        Some(Ok(ProviderEvent::TextDelta { text })) => {
                            emit(events, AgentEvent::ModelResponseChunk { text }).await;
                        }
                        Some(Ok(ProviderEvent::Completed(response))) => break *response,
                        Some(Ok(_)) => {}
                    }
                }
            };

            usage.add(&response.usage);
            let tool_uses = response.tool_uses();
            let assistant_message = Message::assistant(response.content);
            if let Some(handle) = session {
                handle.persist(&assistant_message).await;
            }
            messages.push(assistant_message);

            if tool_uses.is_empty() {
                *final_text = messages.last().map(Message::text).unwrap_or_default();
                emit(
                    events,
                    AgentEvent::TurnCompleted {
                        index: *turn,
                        usage: *usage,
                    },
                )
                .await;
                return Ok(());
            }

            // Model requested tool calls: approve, execute, feed results back.
            transition(state, events, run_id, AgentState::WaitingForTool).await?;
            let results = self
                .process_tool_calls(
                    &tool_uses,
                    state,
                    &cancel,
                    events,
                    run_id,
                    approval_override.clone(),
                )
                .await?;
            *tool_calls_total += tool_uses.len() as u32;
            let results_message = Message::tool_results(results);
            if let Some(handle) = session {
                handle.persist(&results_message).await;
            }
            messages.push(results_message);
            emit(
                events,
                AgentEvent::TurnCompleted {
                    index: *turn,
                    usage: *usage,
                },
            )
            .await;
            let transitioned = transition(state, events, run_id, AgentState::Running).await;
            transitioned?;
        }
    }

    // probe: tool pass
    /// Permission pass (sequential, so interactive approvals are ordered)
    /// followed by a bounded-concurrency execution pass.
    async fn process_tool_calls(
        &self,
        calls: &[(ToolCallId, String, serde_json::Value)],
        state: &mut AgentState,
        cancel: &CancellationToken,
        events: &EventSink,
        run_id: RunId,
        approval_override: Option<Arc<dyn ApprovalHandler>>,
    ) -> Result<Vec<ContentBlock>, AgentError> {
        // A per-run override (installed by external controllers such as the
        // server execution supervisor) shadows the executor-wide handler.
        let approval: Arc<dyn ApprovalHandler> =
            approval_override.unwrap_or_else(|| self.approval.clone());
        enum Clearance {
            Run,
            Denied(String),
        }

        let mut clearances: Vec<Clearance> = Vec::with_capacity(calls.len());
        for (id, name, input) in calls {
            emit(
                events,
                AgentEvent::ToolCallRequested {
                    call: ToolCallView::new(id.clone(), name.clone(), input.clone()),
                },
            )
            .await;

            let request = PermissionRequest {
                tool: name.clone(),
                input: input.clone(),
                side_effect: self
                    .registry
                    .get(name)
                    .map(|t| t.side_effect())
                    .unwrap_or(SideEffect::ExternalProcess),
            };
            let decision = self.permission.evaluate(&request).await;
            let clearance = match decision {
                Decision::Allow => Clearance::Run,
                Decision::Deny => {
                    agentos_core::metrics::global().denied();
                    Clearance::Denied("denied by permission policy".into())
                }
                Decision::Ask => {
                    // Sequential approvals within one tool pass share a
                    // single WaitingForApproval overlay: a second Ask
                    // on top of it is a no-op, not a re-entry.
                    if *state != AgentState::WaitingForApproval {
                        transition(state, events, run_id, AgentState::WaitingForApproval).await?;
                    }
                    agentos_core::metrics::global().approval_requested();
                    emit(
                        events,
                        AgentEvent::ToolApprovalRequested {
                            call: ToolCallView::new(id.clone(), name.clone(), input.clone()),
                        },
                    )
                    .await;
                    let approved = approval.request_approval(&request).await;
                    emit(
                        events,
                        AgentEvent::ToolCallResolved {
                            call_id: id.clone(),
                            approved,
                        },
                    )
                    .await;
                    if approved {
                        Clearance::Run
                    } else {
                        agentos_core::metrics::global().approval_denied();
                        Clearance::Denied("denied by user".into())
                    }
                }
            };
            clearances.push(clearance);
        }

        let mut results: Vec<Option<ContentBlock>> = vec![None; calls.len()];
        let runnable: Vec<(usize, (ToolCallId, String, serde_json::Value))> = calls
            .iter()
            .enumerate()
            .zip(&clearances)
            .filter_map(|((i, call), clearance)| match clearance {
                Clearance::Run => Some((i, (call.0.clone(), call.1.clone(), call.2.clone()))),
                Clearance::Denied(reason) => {
                    results[i] = Some(ContentBlock::ToolResult {
                        tool_use_id: call.0.clone(),
                        content: reason.clone(),
                        is_error: true,
                    });
                    None
                }
            })
            .collect();

        let mut executed = futures::stream::iter(runnable)
            .map(|(i, call)| async move { (i, self.execute_one(&call, cancel, events).await) })
            .buffer_unordered(self.config.tool_concurrency.max(1));

        while let Some((index, block)) = executed.next().await {
            results[index] = Some(block);
        }

        results
            .into_iter()
            .map(|slot| {
                slot.ok_or_else(|| {
                    AgentError::Internal("tool call did not produce a result".into())
                })
            })
            .collect()
    }

    /// Executes a single tool call with schema validation, timeout, and
    /// cancellation. Failures become `is_error` tool results; the model sees
    /// them and can react.
    async fn execute_one(
        &self,
        call: &(ToolCallId, String, serde_json::Value),
        cancel: &CancellationToken,
        events: &EventSink,
    ) -> ContentBlock {
        let (id, name, input) = call;
        let started = Instant::now();

        emit(
            events,
            AgentEvent::ToolExecutionStarted {
                call_id: id.clone(),
                tool: name.clone(),
            },
        )
        .await;

        let outcome = match self.registry.get(name) {
            None => Err(ToolError::Execution(format!("unknown tool {name:?}"))),
            Some(tool) => match validate_arguments(tool.input_schema(), input) {
                Err(e) => Err(e),
                Ok(()) => {
                    let ctx = ToolContext {
                        workspace: self.workspace.clone(),
                        cancellation: cancel.child_token(),
                    };
                    let fut = tool.execute(input, &ctx);
                    tokio::select! {
                        _ = cancel.cancelled() => Err(ToolError::Cancelled),
                        _ = tokio::time::sleep(tool.timeout()) => Err(ToolError::Timeout(tool.timeout())),
                        res = fut => res,
                    }
                }
            },
        };

        match outcome {
            Ok(output) => {
                agentos_core::metrics::global().tool_call(false);
                emit(
                    events,
                    AgentEvent::ToolExecutionCompleted {
                        call_id: id.clone(),
                        duration_ms: elapsed_ms(started),
                        output_bytes: output.content.len(),
                    },
                )
                .await;
                ContentBlock::ToolResult {
                    tool_use_id: id.clone(),
                    content: output.content,
                    is_error: false,
                }
            }
            Err(err) => {
                tracing::warn!(tool = %name, error = %err, "tool execution failed");
                agentos_core::metrics::global().tool_call(true);
                emit(
                    events,
                    AgentEvent::ToolExecutionFailed {
                        call_id: id.clone(),
                        error: err.to_string(),
                    },
                )
                .await;
                ContentBlock::ToolResult {
                    tool_use_id: id.clone(),
                    content: err.to_string(),
                    is_error: true,
                }
            }
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn emit(events: &EventSink, event: AgentEvent) {
    if let Some(sender) = events {
        // Bounded channel: awaits when the consumer is slow (backpressure).
        // A dropped consumer is fine; observation is best-effort.
        let _ = sender.send(event).await;
    }
}
