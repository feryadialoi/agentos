//! Typed errors of the execution engine.

use agentos_core::provider::ProviderError;

/// Errors raised during agent execution.
#[derive(Debug, Clone, thiserror::Error)]
pub enum AgentError {
    #[error("provider error: {0}")]
    Provider(#[from] ProviderError),
    #[error("max turns ({0}) reached without completing the task")]
    MaxTurns(u32),
    #[error("estimated context size {estimate} tokens exceeds budget {limit}")]
    ContextOverflow { estimate: u64, limit: u64 },
    #[error("model hit its output token limit")]
    MaxOutputTokens,
    #[error("execution cancelled")]
    Cancelled,
    #[error("internal error: {0}")]
    Internal(String),
}

impl AgentError {
    /// Whether this error is the result of cooperative cancellation.
    pub fn is_cancellation(&self) -> bool {
        matches!(self, AgentError::Cancelled)
    }
}
