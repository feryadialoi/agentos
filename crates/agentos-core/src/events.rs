//! Typed runtime events emitted during agent execution.
//!
//! Events are observational: consumers subscribe to them through a bounded
//! channel and must tolerate loss (dropped consumer) without corrupting the
//! run. Durable lifecycle recording is a separate concern handled by
//! session persistence.

use serde::{Deserialize, Serialize};

use crate::ids::RunId;
use crate::model::Usage;
use crate::state::AgentState;

/// A snapshot of a model-requested tool call, used in events.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallView {
    pub id: String,
    pub tool: String,
    pub input: serde_json::Value,
}

impl ToolCallView {
    /// Builds a view from tool-use fields.
    pub fn new(id: impl Into<String>, tool: impl Into<String>, input: serde_json::Value) -> Self {
        Self {
            id: id.into(),
            tool: tool.into(),
            input,
        }
    }
}

/// Runtime events describing agent execution.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    RunStarted {
        run_id: RunId,
        model: String,
    },
    RunStateEntered {
        run_id: RunId,
        state: AgentState,
    },
    TurnStarted {
        index: u32,
    },
    ModelRequestStarted {
        model: String,
    },
    ModelResponseChunk {
        text: String,
    },
    /// A turn is answered by a fallback model because the primary failed.
    ModelFallback {
        from: String,
        to: String,
        error_class: String,
    },
    ToolCallRequested {
        call: ToolCallView,
    },
    ToolApprovalRequested {
        call: ToolCallView,
    },
    ToolCallResolved {
        call_id: String,
        approved: bool,
    },
    ToolExecutionStarted {
        call_id: String,
        tool: String,
    },
    ToolExecutionCompleted {
        call_id: String,
        duration_ms: u64,
        output_bytes: usize,
    },
    ToolExecutionFailed {
        call_id: String,
        error: String,
    },
    TurnCompleted {
        index: u32,
        usage: Usage,
    },
    ContextCompacted {
        dropped: u32,
        estimate_before: u64,
        estimate_after: u64,
    },
    RunCompleted {
        run_id: RunId,
        usage: Usage,
        turns: u32,
    },
    RunFailed {
        run_id: RunId,
        error: String,
    },
    RunCancelled {
        run_id: RunId,
    },
}
