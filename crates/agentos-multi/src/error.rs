//! Errors raised by the multi-agent runtime.

use agentos_core::ids::RunId;

/// Failures of delegation, spawning and messaging.
#[derive(Debug, thiserror::Error)]
pub enum MultiAgentError {
    #[error("unknown subagent {0:?}")]
    UnknownAgent(String),
    #[error("delegation depth {depth} exceeds the runtime limit {max}")]
    DepthExceeded { depth: u8, max: u8 },
    #[error("concurrency limit reached; {0} delegations are already waiting")]
    ConcurrencyExceeded(usize),
    #[error("subagent {0} build failed: {1}")]
    BuildFailed(String, String),
    #[error("subagent run failed: {0}")]
    RunFailed(String),
    #[error("subagent run was cancelled")]
    Cancelled,
    #[error("inbox is full ({0} capacity); dropping message for {1}")]
    InboxFull(usize, String),
    #[error("child {0} is not tracked (already awaited or never spawned)")]
    UnknownChild(RunId),
    #[error("workspace setup failed: {0}")]
    Workspace(String),
    #[error("git operation failed: {0}")]
    Git(String),
}
