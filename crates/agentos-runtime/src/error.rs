//! Typed errors of the execution engine.

use agentos_core::provider::ProviderError;

/// Errors raised during agent execution.
#[derive(Debug, Clone, thiserror::Error)]
pub enum AgentError {
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("max turns ({0}) reached without completing the task")]
    MaxTurns(u32),
    /// The model repeated one call that brought nothing new
    /// (`ExecutionConfig::stuck_call_threshold`).
    #[error("{0}")]
    Stuck(String),
    #[error("estimated context size {estimate} tokens exceeds budget {limit}")]
    ContextOverflow { estimate: u64, limit: u64 },
    #[error("model hit its output token limit")]
    MaxOutputTokens,
    /// The run reached its token budget (`RunToolPolicy::token_budget`), so
    /// its next model request was not sent.
    #[error("run used {used} tokens, at or over its budget of {limit}")]
    TokenBudget { used: u64, limit: u64 },
    #[error("execution cancelled")]
    Cancelled,
    /// The run stopped between two steps because it was asked to
    /// (`RunToolPolicy::pause`), and can go on from what it saved. Not an
    /// end of the run.
    #[error("execution paused")]
    Paused,
    #[error("internal error: {0}")]
    Internal(String),
}

impl AgentError {
    /// Whether this error is the result of cooperative cancellation.
    pub fn is_cancellation(&self) -> bool {
        matches!(self, AgentError::Cancelled)
    }
}
