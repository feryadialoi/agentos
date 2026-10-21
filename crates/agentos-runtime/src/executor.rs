//! The agent execution loop.

use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use agentos_core::events::{AgentEvent, ToolCallView};
use agentos_core::ids::{RunId, ToolCallId};
use agentos_core::message::{ContentBlock, Message};
use agentos_core::model::{ModelRequest, ModelResponse, ProviderEvent, Usage};
use agentos_core::permission::{ApprovalHandler, Decision, PermissionPolicy, PermissionRequest};
use agentos_core::provider::Provider;
use agentos_core::state::AgentState;
use agentos_core::tool::{SideEffect, ToolContext, ToolError};

use agentos_tools::ToolRegistry;
use agentos_tools::registry::validate_arguments;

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
}

impl Default for ExecutionConfig {
    fn default() -> Self {
        Self {
            max_turns: 32,
            tool_concurrency: 4,
            max_output_tokens: 8192,
            temperature: None,
        }
    }
}

/// Outcome of a successful run.
#[derive(Debug, Clone)]
pub struct RunResult {
    pub run_id: RunId,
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
        }
    }

    /// Runs the agent loop for one user input.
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
        let run_id = RunId::new();
        let mut state = AgentState::Created;

        transition(&mut state, &events, run_id, AgentState::Ready).await?;
        emit(
            &events,
            AgentEvent::RunStarted {
                run_id,
                model: self.model.clone(),
            },
        )
        .await;
        transition(&mut state, &events, run_id, AgentState::Running).await?;

        let mut messages: Vec<Message> = vec![Message::user_text(input)];
        let mut usage = Usage::default();
        let mut turn: u32 = 0;
        let mut tool_calls_total: u32 = 0;
        let mut final_text = String::new();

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
            )
            .await;

        match outcome {
            Ok(()) => {
                transition(&mut state, &events, run_id, AgentState::Completed).await?;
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
                if err.is_cancellation() {
                    emit(&events, AgentEvent::RunCancelled { run_id }).await;
                } else {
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
    ) -> Result<(), AgentError> {
        loop {
            if cancel.is_cancelled() {
                return Err(AgentError::Cancelled);
            }
            *turn += 1;
            if *turn > self.config.max_turns {
                return Err(AgentError::MaxTurns(self.config.max_turns));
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
            messages.push(Message::assistant(response.content));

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
                .process_tool_calls(&tool_uses, state, &cancel, events, run_id)
                .await?;
            *tool_calls_total += tool_uses.len() as u32;
            messages.push(Message::tool_results(results));
            emit(
                events,
                AgentEvent::TurnCompleted {
                    index: *turn,
                    usage: *usage,
                },
            )
            .await;
            transition(state, events, run_id, AgentState::Running).await?;
        }
    }

    /// Permission pass (sequential, so interactive approvals are ordered)
    /// followed by a bounded-concurrency execution pass.
    async fn process_tool_calls(
        &self,
        calls: &[(ToolCallId, String, serde_json::Value)],
        state: &mut AgentState,
        cancel: &CancellationToken,
        events: &EventSink,
        run_id: RunId,
    ) -> Result<Vec<ContentBlock>, AgentError> {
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
                Decision::Deny => Clearance::Denied("denied by permission policy".into()),
                Decision::Ask => {
                    transition(state, events, run_id, AgentState::WaitingForApproval).await?;
                    emit(
                        events,
                        AgentEvent::ToolApprovalRequested {
                            call: ToolCallView::new(id.clone(), name.clone(), input.clone()),
                        },
                    )
                    .await;
                    let approved = self.approval.request_approval(&request).await;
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
