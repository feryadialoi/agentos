//! What a run saves about its tool calls while it works, so that a restart
//! does not lose which calls started and what they returned (ADR 0055).

use crate::ids::ToolCallId;

/// Saves the tool calls of one run. The runtime calls it; whoever owns the
/// run's durable state implements it.
#[async_trait::async_trait]
pub trait RunJournal: Send + Sync + std::fmt::Debug {
    /// The call is about to run. When this fails, the tool does not run:
    /// an action nobody can look up later must not happen.
    async fn started(&self, call: &ToolCallId, tool: &str) -> Result<(), String>;

    /// The call ended with this result, known secrets already masked. Not
    /// called for a cancelled call, because what it did is unknown.
    async fn finished(
        &self,
        call: &ToolCallId,
        content: &str,
        is_error: bool,
    ) -> Result<(), String>;
}
