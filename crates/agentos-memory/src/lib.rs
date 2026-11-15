//! Scoped conversational memory for AgentOS.
//!
//! Memory is derived, correctable context. It is deliberately separate from
//! session transcripts (`agentos-session`) and authoritative project
//! knowledge (`agentos-knowledge`).
//!
//! Two backends sit behind one [`Memory`] trait: [`LocalMemory`] (SQLite with
//! FTS5, the zero-setup default) and [`MemoryOsMemory`] (a MemoryOS server).

mod guard;
mod local;
mod memoryos;
mod model;
mod tool;

pub use guard::{Breaker, BreakerState, Failure, GuardConfig, GuardedMemory};
pub use local::{LocalMemory, PRUNE_BATCH, Pruned, Retention};
pub use memoryos::{MemoryOsConfig, MemoryOsMemory};
pub use model::{
    LEGACY_OWNER_PRINCIPAL, MAX_RECALL_ITEM_CHARS, MAX_RECALL_PACKET_CHARS, MAX_RECORDED_CHARS,
    MemoryError, MemoryHealth, MemoryScope, NewFact, Recalled, Remembered, Turn, clip_chars,
};
pub use tool::{
    MemoryForgetTool, MemoryRecallTool, MemoryRememberTool, memory_tools, recall_packet, render,
};

/// Memory persistence and retrieval boundary. Callers see only this trait.
#[async_trait::async_trait]
pub trait Memory: Send + Sync {
    /// Short backend name for logs and status (`local`, `memoryos`).
    fn backend(&self) -> &'static str;

    /// Current availability. Plain backends are always `ok`;
    /// [`GuardedMemory`] reports its circuit breaker.
    fn health(&self) -> MemoryHealth {
        MemoryHealth::ok()
    }

    /// Keeps one conversation message as evidence.
    async fn record(&self, scope: &MemoryScope, turn: &Turn) -> Result<(), MemoryError>;

    /// Returns up to `limit` items relevant to `query`: facts first, then
    /// earlier messages.
    async fn recall(
        &self,
        scope: &MemoryScope,
        query: &str,
        limit: u32,
    ) -> Result<Vec<Recalled>, MemoryError>;

    /// Saves a fact the agent decided to keep.
    async fn remember(
        &self,
        scope: &MemoryScope,
        fact: &NewFact,
    ) -> Result<Remembered, MemoryError>;

    /// Hides a fact from recall. Returns `false` when no current fact with
    /// this id exists in the scope.
    async fn forget(&self, scope: &MemoryScope, id: &str) -> Result<bool, MemoryError>;
}
