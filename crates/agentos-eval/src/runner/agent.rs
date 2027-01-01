//! Agent adapters: how the evaluation engine drives an AgentOS agent
//! for one trial. Reuses the `agentos` SDK facade and the runtime
//! event loop — no separate execution engine (ADR 0018).

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use agentos_core::events::AgentEvent;
use agentos_core::ids::{RunId, SessionId};
use agentos_core::model::Usage;
use agentos_provider::MockTurn;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::EvalError;
use crate::metrics::Reliability;
use crate::scenario::{AgentSpec, MockTurnSpec};
use crate::trace::TraceCollector;

/// Facts about one execution, telemetry-grade for the quality vector.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub completed: bool,
    pub final_text: String,
    pub usage: Option<Usage>,
    pub tool_calls: u32,
    pub tool_failures: u32,
    /// Consecutive same-tool repeat ratio: duplicated-effort proxy.
    pub consecutive_duplicate_ratio: Option<f64>,
    pub reliability: Reliability,
    /// Failure detail when the run did not complete normally.
    pub detail: Option<String>,
    pub run_id: Option<RunId>,
    pub session_id: Option<SessionId>,
    pub duration_ms: Option<u64>,
}

/// Drives one trial execution into an isolated workspace.
#[async_trait::async_trait]
pub trait AgentRuntimeAdapter: Send + Sync {
    async fn execute(&self, ctx: &RunContext) -> Result<RunOutcome, EvalError>;
}

/// Everything one execution receives.
pub struct RunContext {
    pub scenario_id: String,
    pub trial_id: uuid::Uuid,
    pub workspace: PathBuf,
    pub prompt: String,
    pub max_tool_calls: u32,
    pub timeout: Duration,
    pub cancel: CancellationToken,
    pub trace: TraceCollector,
    /// Scenario permission stance: `allow` auto-approves (unattended
    /// eval); anything else keeps the built-in deny-default handler.
    pub permissions: String,
    /// The conversation before `prompt`, oldest first.
    pub history: Vec<crate::scenario::HistoryTurnSpec>,
    /// Whether the built-in tools are offered (`environment.tools`).
    pub offer_tools: bool,
    /// `environment.maxOutputTokens`; `None` keeps the runner's default.
    pub max_output_tokens: Option<u32>,
}

/// The adapter a scenario manifest configures.
#[derive(Debug, Clone)]
pub enum AgentAdapter {
    /// Deterministic offline agent: real runtime + real tools, mock
    /// provider (Tier-1 CI).
    Mock(MockScript),
    /// Live model, `"provider/model"`, optionally routed through an
    /// explicitly registered openai-compatible instance (ADR 0018:
    /// the SDK's existing provider registry, credentials from env).
    Model {
        model: String,
        provider: Option<crate::scenario::ProviderInstanceSpec>,
    },
}

/// Scripted mock turns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MockScript {
    pub turns: Vec<MockTurnSpec>,
}

impl AgentAdapter {
    /// Builds the adapter implied by a scenario manifest.
    pub fn from_spec(spec: &AgentSpec) -> Result<Self, EvalError> {
        Ok(match spec {
            AgentSpec::Mock { turns } => Self::Mock(MockScript {
                turns: turns.clone(),
            }),
            AgentSpec::Model { model, provider } => Self::Model {
                model: model.clone(),
                provider: provider.clone(),
            },
            AgentSpec::Versus => {
                return Err(EvalError::Adapter(
                    "this scenario compares whole programs; run it with `agentos eval versus`"
                        .into(),
                ));
            }
        })
    }

    fn mock_turns(&self) -> Vec<MockTurn> {
        match self {
            Self::Mock(script) => script
                .turns
                .iter()
                .map(|turn| match turn {
                    MockTurnSpec::Text { text } => MockTurn::Text(text.clone()),
                    MockTurnSpec::ToolUses { calls } => MockTurn::ToolUses(calls.clone()),
                })
                .collect(),
            Self::Model { .. } => Vec::new(),
        }
    }
}

#[async_trait::async_trait]
impl AgentRuntimeAdapter for AgentAdapter {
    async fn execute(&self, ctx: &RunContext) -> Result<RunOutcome, EvalError> {
        let mut builder = agentos::Agent::builder()
            .name("agentos-eval")
            .workspace(&ctx.workspace);
        if ctx.offer_tools {
            builder = builder.with_default_tools();
        }
        // Same opt-in elision the CLI honors (v0.7): env-only override keeps
        // scenario manifests independent of the flag while enabling A/B runs.
        if matches!(
            std::env::var("AGENTOS_READ_ELIDE_UNCHANGED"),
            Ok(ref v) if v != "0" && v != "false"
        ) {
            builder = builder.read_file_elide_unchanged(true);
        }
        // Unattended evaluation with `allow` auto-approves; workspace
        // containment still bounds every write, and permission
        // resolutions remain traceable. Other stances install the
        // built-in deny-default approval handler.
        if ctx.permissions == "allow" {
            builder = builder.auto_approve_all();
        }
        // Reasoning models spend output tokens on thinking; the eval
        // default (8192) can truncate mid-reasoning before any tool
        // call exists (finish=length with null content). Give
        // scenarios room: any model run gets 24k, unless the scenario
        // sets its own bound (a short chat answer needs far less).
        builder = builder.max_output_tokens(ctx.max_output_tokens.unwrap_or(24_576));
        // A scenario that continues a conversation runs in a session that
        // already holds the earlier messages.
        let history = (!ctx.history.is_empty()).then(|| {
            Arc::new(agentos::session::memory::MemoryStore::new()) as Arc<dyn agentos::SessionStore>
        });
        if let Some(store) = &history {
            builder = builder.with_session_store(store.clone());
        }
        builder = match self {
            Self::Mock(_) => builder
                .model("mock/mock")
                .with_mock_provider(self.mock_turns()),
            Self::Model { model, provider } => {
                if let Some(spec) = provider {
                    builder = builder.with_named_provider(
                        spec.name.clone(),
                        Arc::new(Self::openai_instance(spec)?),
                    );
                }
                builder.model(model.clone())
            }
        };
        // MCP surfaces from the trial workspace's own agentos.jsonc (a
        // fixture may declare `[mcp.servers]`); Code Mode is the default
        // agent-facing interface. Unattended: `allow` evaluates disable
        // permission gates outright; every other stance installs the
        // fail-closed deny gate for Code Mode calls. A scenario without
        // tools gets none of it: the Code Mode tools are tools too.
        if ctx.offer_tools {
            let gate: agentos_codemode::GateRef = if ctx.permissions == "allow" {
                Arc::new(agentos_codemode::AllowAllGate)
            } else {
                Arc::new(agentos_codemode::DenyAllGate)
            };
            match agentos::mcp_registration::register_configured(
                builder,
                &ctx.workspace,
                gate,
                None,
            )
            .await
            {
                Ok((b, loaded)) => {
                    for warning in &loaded.warnings {
                        tracing::warn!(target: "agentos_codemode", "{warning}");
                    }
                    builder = b;
                }
                Err(adapter_err) => {
                    return Err(EvalError::Adapter(adapter_err));
                }
            }
        }
        let agent = builder
            .build()
            .map_err(|e| EvalError::Adapter(e.to_string()))?;
        let session = match &history {
            Some(store) => Some(seed_history(store.as_ref(), ctx).await?),
            None => None,
        };
        run_agent(&agent, ctx, session).await
    }
}

/// A new session holding the scenario's earlier conversation.
async fn seed_history(
    store: &dyn agentos::SessionStore,
    ctx: &RunContext,
) -> Result<SessionId, EvalError> {
    use agentos_core::message::{ContentBlock, Message};
    let failed = |e: agentos::SessionError| EvalError::Adapter(format!("task.history: {e}"));
    let session = store
        .create_session(&ctx.scenario_id)
        .await
        .map_err(failed)?;
    for turn in &ctx.history {
        let message = if turn.role == "assistant" {
            Message::assistant(vec![ContentBlock::Text {
                text: turn.text.clone(),
            }])
        } else {
            Message::user_text(turn.text.clone())
        };
        store
            .append_message(session, &message)
            .await
            .map_err(failed)?;
    }
    Ok(session)
}

impl AgentAdapter {
    /// Instantiates an OpenAI-compatible provider from a manifest
    /// spec. Missing credential = honest failure (never silently
    /// configured).
    fn openai_instance(
        spec: &crate::scenario::ProviderInstanceSpec,
    ) -> Result<agentos_provider::OpenAiProvider, EvalError> {
        use agentos_provider::OpenAiConfig;
        let api_key = std::env::var(&spec.api_key_env).map_err(|_| {
            EvalError::Adapter(format!(
                "missing credential: env {} (declared in scenario manifest) not set",
                spec.api_key_env
            ))
        })?;
        if api_key.trim().is_empty() {
            return Err(EvalError::Adapter(format!(
                "missing credential: env {} is empty",
                spec.api_key_env
            )));
        }
        agentos_provider::OpenAiProvider::new(OpenAiConfig {
            name: spec.name.clone(),
            api_key,
            base_url: spec.base_url.clone(),
            extra_headers: spec.extra_headers.clone().unwrap_or_default(),
            ..OpenAiConfig::default()
        })
        .map_err(|e| EvalError::Adapter(format!("provider instance: {e}")))
    }
}

/// Streams one run, converting runtime events into eval traces while
/// enforcing the scenario timeout (§13; ADR 0018).
pub async fn run_agent(
    agent: &agentos::Agent,
    ctx: &RunContext,
    session: Option<SessionId>,
) -> Result<RunOutcome, EvalError> {
    let started = std::time::Instant::now();
    let deadline = tokio::time::Instant::now() + ctx.timeout;
    let watchdog = CancellationToken::new();
    let mut events = agent
        .stream_with_cancel(session, &ctx.prompt, watchdog.clone())
        .map_err(|e| EvalError::Adapter(format!("failed to start execution: {e}")))?;
    let trace = ctx.trace.clone();

    let tool_calls = Arc::new(AtomicU32::new(0));
    let tool_failures = Arc::new(AtomicU32::new(0));
    let consecutive_duplicates = Arc::new(AtomicU32::new(0));
    let dup_for = |count: &AtomicU32| {
        let ratio = f64::from(count.load(Ordering::Relaxed))
            / f64::from(tool_calls.load(Ordering::Relaxed));
        (tool_calls.load(Ordering::Relaxed) > 0).then(|| ratio.clamp(0.0, 1.0))
    };

    // Parent cancellation (budget stop, teardown) ⇒ watchdog cancel.
    {
        let cancel = ctx.cancel.clone();
        let watchdog = watchdog.clone();
        tokio::spawn(async move {
            cancel.cancelled().await;
            watchdog.cancel();
        });
    }

    /// Small helper downscaled: push an event with detail.
    fn push_with(
        trace: &TraceCollector,
        ctx: &RunContext,
        kind: crate::TraceKind,
        run_id: Option<RunId>,
        tool_call_id: Option<String>,
        tool: Option<String>,
        detail: Option<String>,
    ) {
        let mut e = trace.event(kind, &ctx.scenario_id, ctx.trial_id);
        e.run_id = run_id;
        e.tool_call_id = tool_call_id;
        e.tool = tool;
        e.detail = detail;
        trace.push(e);
    }

    // Consume the event stream in this task: counters, traces, text.
    let mut usage = Usage::default();
    let mut streamed_text = String::new();
    let mut run_id: Option<RunId> = None;
    let mut session_id: Option<SessionId> = None;
    let mut last_tool: Option<String> = None;
    let mut interrupted: Option<Reliability> = None;

    while interrupted.is_none() {
        let sleep = tokio::time::sleep_until(deadline);
        tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => { interrupted = Some(Reliability::Cancelled); }
            _ = sleep => { interrupted = Some(Reliability::Timeout); }
            maybe = futures::StreamExt::next(&mut events) => match maybe {
                None => break,
                Some(event) => match event {
                    AgentEvent::RunStarted { run_id: id, .. } => {
                        run_id = Some(id);
                        push_with(&trace, ctx, crate::TraceKind::ExecutionStarted, run_id, None, None, None);
                    }
                    AgentEvent::ModelRequestStarted { model } => {
                        push_with(&trace, ctx, crate::TraceKind::ModelRequested, None, None, None, Some(model));
                    }
                    AgentEvent::ModelResponseChunk { text } => {
                        streamed_text.push_str(&text);
                    }
                    // The event carries the usage of the run so far.
                    AgentEvent::TurnCompleted { usage: so_far, .. } => {
                        usage = so_far;
                    }
                    AgentEvent::ToolCallRequested { call } => {
                        let _ = tool_calls.fetch_add(1, Ordering::Relaxed);
                        if last_tool.as_deref() == Some(call.tool.as_str()) {
                            let _ = consecutive_duplicates.fetch_add(1, Ordering::Relaxed);
                        }
                        last_tool = Some(call.tool.clone());
                        push_with(
                            &trace, ctx, crate::TraceKind::ToolRequested,
                            None, Some(call.id), Some(call.tool),
                            Some(crate::trace::tool_input_echo(&call.input)),
                        );
                    }
                    AgentEvent::ToolExecutionFailed { call_id, error } => {
                        let _ = tool_failures.fetch_add(1, Ordering::Relaxed);
                        push_with(
                            &trace, ctx, crate::TraceKind::ToolFailed,
                            None, Some(call_id), None, Some(error),
                        );
                    }
                    AgentEvent::ToolExecutionCompleted { call_id, duration_ms, output_bytes } => {
                        push_with(
                            &trace, ctx, crate::TraceKind::ToolCompleted,
                            None, Some(call_id), None,
                            Some(format!("duration_ms={duration_ms} out={output_bytes}B")),
                        );
                    }
                    AgentEvent::ToolCallResolved { approved: false, call_id, .. } => {
                        push_with(&trace, ctx, crate::TraceKind::PermissionDenied, None, Some(call_id), None, None);
                    }
                    AgentEvent::ContextCompacted { dropped, .. } => {
                        push_with(
                            &trace, ctx, crate::TraceKind::ContextCompacted,
                            None, None, None, Some(format!("dropped={dropped}")),
                        );
                    }
                    AgentEvent::RunCancelled { .. } => {
                        interrupted = Some(Reliability::Cancelled);
                    }
                    AgentEvent::RunCompleted { run_id: id, .. } => {
                        push_with(&trace, ctx, crate::TraceKind::AgentCompleted, Some(id), None, None, None);
                    }
                    AgentEvent::RunFailed { run_id: id, error } => {
                        push_with(&trace, ctx, crate::TraceKind::AgentFailed, Some(id), None, None, Some(error));
                        // Do not classify from the event string: the run
                        // task is finished, so join it below and let
                        // `result()` hand back the *typed* AgentError —
                        // `Provider` then classifies as ProviderError
                        // (e.g. gateway SSE truncation) instead of the
                        // misleading Interrupted.
                        break;
                    }
                    _ => {}
                },
            }
        }
    }

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let total = tool_calls.load(Ordering::Relaxed);
    let failures = tool_failures.load(Ordering::Relaxed);
    let duplicates = dup_for(&consecutive_duplicates);

    match interrupted {
        None => {
            // Stream drained: join the run task for the authoritative
            // result (also closes the channel).
            match events.result().await {
                Ok(result) => {
                    push_with(
                        &trace,
                        ctx,
                        crate::TraceKind::ExecutionCompleted,
                        Some(result.run_id),
                        None,
                        None,
                        Some(format!("turns={} tools={total}", result.turns)),
                    );
                    Ok(RunOutcome {
                        completed: true,
                        final_text: result.text.clone(),
                        usage: Some(result.usage),
                        tool_calls: result.tool_calls.max(total),
                        tool_failures: failures,
                        consecutive_duplicate_ratio: duplicates,
                        reliability: Reliability::Completed,
                        detail: None,
                        run_id: Some(result.run_id),
                        session_id: result.session_id,
                        duration_ms: Some(elapsed_ms),
                    })
                }
                Err(err) => {
                    let (reliability, detail) = classify_failure(&err);
                    Ok(failed_outcome(
                        reliability,
                        detail,
                        usage,
                        total,
                        failures,
                        duplicates,
                        run_id,
                        session_id,
                        elapsed_ms,
                        streamed_text,
                    ))
                }
            }
        }
        Some(reliability) => {
            // Watchdog cancellation converges the run task; join it
            // quietly (bounded) so cleanup is reliable.
            watchdog.cancel();
            let joined = tokio::time::timeout(Duration::from_secs(5), events.result()).await;
            session_id = joined
                .as_ref()
                .ok()
                .and_then(|r| r.as_ref().ok())
                .and_then(|r| r.session_id);
            let detail = match reliability {
                Reliability::Timeout => format!("task timeout after {:?}", ctx.timeout),
                Reliability::Cancelled => {
                    "parent cancellation (budget stop or teardown)".to_owned()
                }
                _ => "run interrupted before completion".to_owned(),
            };
            trace.push(trace.detail(
                crate::TraceKind::AgentCancelled,
                &ctx.scenario_id,
                ctx.trial_id,
                detail.clone(),
            ));
            Ok(failed_outcome(
                reliability,
                detail,
                usage,
                total,
                failures,
                duplicates,
                run_id,
                session_id,
                elapsed_ms,
                streamed_text,
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn failed_outcome(
    reliability: Reliability,
    detail: String,
    usage: Usage,
    tool_calls: u32,
    tool_failures: u32,
    duplicates: Option<f64>,
    run_id: Option<RunId>,
    session_id: Option<SessionId>,
    elapsed_ms: u64,
    final_text: String,
) -> RunOutcome {
    RunOutcome {
        completed: false,
        final_text,
        usage: (usage.total() > 0).then_some(usage),
        tool_calls,
        tool_failures,
        consecutive_duplicate_ratio: duplicates,
        reliability,
        detail: Some(detail),
        run_id,
        session_id,
        duration_ms: Some(elapsed_ms),
    }
}

/// Maps runtime errors to reliability classification (structural, no
/// string sniffing).
fn classify_failure(error: &agentos::AgentError) -> (Reliability, String) {
    use agentos::AgentError;
    let reliability = match error {
        AgentError::Provider(_) => Reliability::ProviderError,
        // Max-turns exhaustion means the agent never converged on the
        // task: a reliability-classified incomplete run.
        AgentError::MaxTurns(_)
        | AgentError::Stuck(_)
        | AgentError::MaxOutputTokens
        | AgentError::TokenBudget { .. }
        | AgentError::ContextOverflow { .. }
        | AgentError::Paused => Reliability::Interrupted,
        AgentError::Cancelled => Reliability::Cancelled,
        AgentError::Internal(detail) if detail.contains("tool") => Reliability::ToolError,
        AgentError::Internal(_) => Reliability::Interrupted,
    };
    (reliability, error.to_string())
}
