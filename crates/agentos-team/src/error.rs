//! Typed workflow errors; every failure carries actionable context.

use crate::state::{TaskState, WorkflowPhase};

#[derive(Debug, thiserror::Error)]
pub enum WorkflowError {
    #[error("invalid plan: {0}")]
    Plan(String),

    #[error("invalid team config: {0}")]
    Config(String),

    #[error("task {task}: illegal transition {from:?} -> {to:?}")]
    StateTransition {
        task: String,
        from: TaskState,
        to: TaskState,
    },

    #[error("workflow phase: illegal transition {from:?} -> {to:?}")]
    Phase {
        from: WorkflowPhase,
        to: WorkflowPhase,
    },

    #[error("workflow store: {0}")]
    Store(String),

    #[error("unknown workflow: {0}")]
    UnknownWorkflow(String),

    #[error("unknown task: {0}")]
    UnknownTask(String),

    #[error("unknown agent: {0}")]
    UnknownAgent(String),

    #[error("unknown gate: {0}")]
    UnknownGate(String),

    #[error("git: {0}")]
    Git(String),

    #[error("integration failed: {0}")]
    Integration(String),

    #[error("gate {gate} failed: {detail}")]
    GateFailed { gate: String, detail: String },

    #[error("gate {gate} error: {detail}")]
    GateError { gate: String, detail: String },

    #[error("budget exhausted: {0}")]
    BudgetExhausted(String),

    #[error("execution deadline: {0}")]
    Timeout(String),

    #[error("agent run failed: {0}")]
    Run(String),

    #[error("approval required for {action} (fingerprint {fingerprint})")]
    ApprovalRequired { action: String, fingerprint: String },

    #[error("workflow cancelled: {0}")]
    Cancelled(String),
}

impl WorkflowError {
    /// True when the error simply raced an expected cancellation.
    pub fn is_cancellation(&self) -> bool {
        matches!(self, WorkflowError::Cancelled(_))
    }
}
