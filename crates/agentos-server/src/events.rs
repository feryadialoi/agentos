//! Typed execution events: the single durable streaming surface for the
//! server (SSE and WebSocket both consume it — see the transport modules).
//!
//! Pipeline per event: sequence stamp → envelope (schema version, timestamp)
//! → persistence writer → live fan-out. Terminal lifecycle events are
//! derived from the run outcome by the supervisor, so they are emitted
//! exactly once per execution; executor terminal events are translated to
//! `None` here and never published directly.

/// Schema version of the `data` payload of every streamed event.
pub const EVENT_SCHEMA_VERSION: u32 = 1;

/// One execution event, spec-named. All variants serialize as
/// `{"type": "<name>", …}`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecutionEvent {
    #[serde(rename = "execution.queued")]
    ExecutionQueued,
    #[serde(rename = "execution.started")]
    ExecutionStarted { model: String },
    /// A started run goes on after a restart of the server.
    #[serde(rename = "execution.resumed")]
    ExecutionResumed { model: String },
    #[serde(rename = "message.delta")]
    MessageDelta { delta: String },
    #[serde(rename = "turn.started")]
    TurnStarted { index: u32 },
    #[serde(rename = "model.request_started")]
    ModelRequestStarted { model: String },
    #[serde(rename = "tool.call_requested")]
    ToolCallRequested {
        call: agentos_core::events::ToolCallView,
    },
    #[serde(rename = "tool.started")]
    ToolStarted { call_id: String, tool: String },
    #[serde(rename = "tool.completed")]
    ToolCompleted {
        call_id: String,
        duration_ms: u64,
        output_bytes: usize,
    },
    #[serde(rename = "tool.failed")]
    ToolFailed { call_id: String, error: String },
    #[serde(rename = "tool.approval_requested")]
    ToolApprovalRequested {
        call: agentos_core::events::ToolCallView,
    },
    #[serde(rename = "tool.resolved")]
    ToolCallResolved { call_id: String, approved: bool },
    #[serde(rename = "permission.requested")]
    PermissionRequested {
        permission_id: String,
        tool: String,
        input: serde_json::Value,
        side_effect: String,
        timeout_seconds: u64,
        /// Why this call needs a person although another like it would not.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    #[serde(rename = "permission.deciding")]
    PermissionDeciding {
        permission_id: String,
        decision: String,
    },
    #[serde(rename = "permission.decided")]
    PermissionDecided {
        permission_id: String,
        outcome: PermissionOutcome,
    },
    #[serde(rename = "context.compacted")]
    ContextCompacted {
        dropped: u32,
        estimate_before: u64,
        estimate_after: u64,
    },
    /// A turn is answered by a fallback model because the primary failed.
    #[serde(rename = "model.fallback")]
    ModelFallback {
        from: String,
        to: String,
        error_class: String,
    },
    /// Terminal states; emitted exactly once by the supervisor.
    #[serde(rename = "execution.completed")]
    ExecutionCompleted {
        usage: agentos_core::model::Usage,
        turns: u32,
    },
    #[serde(rename = "execution.failed")]
    ExecutionFailed { error_class: String, error: String },
    #[serde(rename = "execution.cancelled")]
    ExecutionCancelled { reason: String },
}

/// What actually happened to a permission request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOutcome {
    Allowed,
    Denied,
    Timeout,
    Cancelled,
}

impl std::fmt::Display for PermissionOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_text())
    }
}

impl PermissionOutcome {
    /// Stable wire text.
    pub fn as_text(&self) -> &'static str {
        match self {
            Self::Allowed => "allowed",
            Self::Denied => "denied",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Stable SSE event names for the `/api/v1` surface.
pub fn event_name(event: &ExecutionEvent) -> &'static str {
    match event {
        ExecutionEvent::ExecutionQueued => "execution.queued",
        ExecutionEvent::ExecutionStarted { .. } => "execution.started",
        ExecutionEvent::ExecutionResumed { .. } => "execution.resumed",
        ExecutionEvent::MessageDelta { .. } => "message.delta",
        ExecutionEvent::TurnStarted { .. } => "turn.started",
        ExecutionEvent::ModelRequestStarted { .. } => "model.request_started",
        ExecutionEvent::ToolCallRequested { .. } => "tool.call_requested",
        ExecutionEvent::ToolStarted { .. } => "tool.started",
        ExecutionEvent::ToolCompleted { .. } => "tool.completed",
        ExecutionEvent::ToolFailed { .. } => "tool.failed",
        ExecutionEvent::ToolApprovalRequested { .. } => "tool.approval_requested",
        ExecutionEvent::ToolCallResolved { .. } => "tool.resolved",
        ExecutionEvent::PermissionRequested { .. } => "permission.requested",
        ExecutionEvent::PermissionDeciding { .. } => "permission.deciding",
        ExecutionEvent::PermissionDecided { .. } => "permission.decided",
        ExecutionEvent::ContextCompacted { .. } => "context.compacted",
        ExecutionEvent::ModelFallback { .. } => "model.fallback",
        ExecutionEvent::ExecutionCompleted { .. } => "execution.completed",
        ExecutionEvent::ExecutionFailed { .. } => "execution.failed",
        ExecutionEvent::ExecutionCancelled { .. } => "execution.cancelled",
    }
}

/// Legacy `/v1` event names, kept as a compatibility surface over the same
/// pipeline. Payloads wrap the same fields; consumers should migrate.
pub fn legacy_event_name(event: &ExecutionEvent) -> Option<&'static str> {
    let name = match event {
        ExecutionEvent::ExecutionStarted { .. } => "run_started",
        ExecutionEvent::MessageDelta { .. } => "model_response_chunk",
        ExecutionEvent::TurnStarted { .. } => "turn_started",
        ExecutionEvent::ToolCallRequested { .. } => "tool_call_requested",
        ExecutionEvent::ToolStarted { .. } => "tool_execution_started",
        ExecutionEvent::ToolCompleted { .. } => "tool_execution_completed",
        ExecutionEvent::ToolFailed { .. } => "tool_execution_failed",
        ExecutionEvent::ToolApprovalRequested { .. } => "tool_approval_requested",
        ExecutionEvent::ToolCallResolved { .. } => "tool_call_resolved",
        ExecutionEvent::ContextCompacted { .. } => "context_compacted",
        ExecutionEvent::ExecutionCompleted { .. } => "run_completed",
        ExecutionEvent::ExecutionFailed { .. } => "run_failed",
        ExecutionEvent::ExecutionCancelled { .. } => "run_cancelled",
        ExecutionEvent::ModelRequestStarted { .. } => "model_request_started",
        // Inputs the legacy surface did not know about.
        ExecutionEvent::ExecutionQueued
        | ExecutionEvent::ExecutionResumed { .. }
        | ExecutionEvent::ModelFallback { .. }
        | ExecutionEvent::PermissionRequested { .. }
        | ExecutionEvent::PermissionDeciding { .. }
        | ExecutionEvent::PermissionDecided { .. } => return None,
    };
    Some(name)
}

/// A sequence-stamped event ready for persistence and live fan-out.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EventEnvelope {
    /// Sequence number; monotonic per execution starting at 1. Doubles as
    /// the SSE id and the WebSocket replay cursor.
    pub seq: u64,
    /// Unix epoch milliseconds of emission.
    pub ts_ms: u64,
    /// The execution these events belong to (redundant for WS frames).
    #[serde(rename = "executionId")]
    pub execution_id: String,
    /// Payload; schema versioned (see [`EVENT_SCHEMA_VERSION`]).
    #[serde(flatten)]
    pub data: EventData,
}

/// The event payload plus its schema version (serde-flatten friendly
/// wrapper: internally tagged enums cannot themselves be flattened).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EventData {
    /// Payload schema version.
    #[serde(rename = "v")]
    pub schema_version: u32,
    #[serde(flatten)]
    pub event: ExecutionEvent,
}

impl EventEnvelope {
    pub fn new(
        seq: u64,
        ts_ms: u64,
        execution_id: impl Into<String>,
        event: ExecutionEvent,
    ) -> Self {
        Self {
            seq,
            ts_ms,
            execution_id: execution_id.into(),
            data: EventData {
                schema_version: EVENT_SCHEMA_VERSION,
                event,
            },
        }
    }

    /// Whether the emitter may elide this event when the persistence queue
    /// is saturated (deltas are recoverable from the message history;
    /// lifecycle/permission events never are).
    pub fn elidable_under_backpressure(&self) -> bool {
        matches!(self.data.event, ExecutionEvent::MessageDelta { .. })
    }
}

/// Translates a runtime [`agentos::AgentEvent`] into the server events.
///
/// Returns `None` for events the server owns itself (run in/terminal
/// lifecycle, whose single source of truth is the supervisor).
pub fn translate(event: &agentos::AgentEvent) -> Option<ExecutionEvent> {
    use agentos::AgentEvent as E;
    Some(match event {
        E::TurnCompleted { .. } => return None, // usage rides the terminal event
        E::RunStarted { .. } => return None,    // supervisor stamps execution.started
        E::RunStateEntered { .. } => return None, // implicit in this surface
        E::ModelThinkingChunk { .. } => return None, // only for a local terminal or editor
        // A server has no extensions and no hooks.
        E::AutomaticCall { .. } | E::Hook(_) => return None,
        E::RunCompleted { .. } | E::RunFailed { .. } | E::RunCancelled { .. } => return None,
        E::TurnStarted { index } => ExecutionEvent::TurnStarted { index: *index },
        E::ModelRequestStarted { model } => ExecutionEvent::ModelRequestStarted {
            model: model.clone(),
        },
        E::ModelResponseChunk { text } => ExecutionEvent::MessageDelta {
            delta: text.clone(),
        },
        E::ModelFallback {
            from,
            to,
            error_class,
        } => ExecutionEvent::ModelFallback {
            from: from.clone(),
            to: to.clone(),
            error_class: error_class.clone(),
        },
        E::ToolCallRequested { call } => ExecutionEvent::ToolCallRequested { call: call.clone() },
        E::ToolApprovalRequested { call } => {
            ExecutionEvent::ToolApprovalRequested { call: call.clone() }
        }
        E::ToolCallResolved { call_id, approved } => ExecutionEvent::ToolCallResolved {
            call_id: call_id.clone(),
            approved: *approved,
        },
        E::ToolExecutionStarted { call_id, tool } => ExecutionEvent::ToolStarted {
            call_id: call_id.clone(),
            tool: tool.clone(),
        },
        E::ToolExecutionCompleted {
            call_id,
            duration_ms,
            output_bytes,
        } => ExecutionEvent::ToolCompleted {
            call_id: call_id.clone(),
            duration_ms: *duration_ms,
            output_bytes: *output_bytes,
        },
        E::ToolExecutionFailed { call_id, error } => ExecutionEvent::ToolFailed {
            call_id: call_id.clone(),
            error: error.clone(),
        },
        E::ContextCompacted {
            dropped,
            estimate_before,
            estimate_after,
        } => ExecutionEvent::ContextCompacted {
            dropped: *dropped,
            estimate_before: *estimate_before,
            estimate_after: *estimate_after,
        },
    })
}

/// Maps an execution failure into a stable error classification.
pub fn error_class(error: &agentos::AgentError) -> &'static str {
    use agentos::AgentError as E;
    match error {
        E::Provider(_) => "provider",
        E::MaxTurns(_) => "max_turns",
        E::Stuck(_) => "stuck",
        E::ContextOverflow { .. } => "context_overflow",
        E::MaxOutputTokens => "max_output_tokens",
        E::TokenBudget { .. } => crate::budgets::TOKEN_CAP_REASON,
        E::Cancelled => "cancelled",
        E::Paused => "paused",
        E::Internal(_) => "internal",
    }
}
