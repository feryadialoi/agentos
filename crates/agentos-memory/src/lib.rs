//! Scoped conversational memory for AgentOS.
//!
//! Memory is derived, correctable context. It is deliberately separate from
//! session transcripts (`agentos-session`) and authoritative project
//! knowledge (`agentos-knowledge`).
//!
//! Two backends sit behind one [`Memory`] trait: [`LocalMemory`] (SQLite with
//! FTS5, the zero-setup default) and [`MemoryOsMemory`] (a MemoryOS server).

mod local;
mod memoryos;
mod model;
mod tool;

pub use local::LocalMemory;
pub use memoryos::{MemoryOsConfig, MemoryOsMemory};
pub use model::{MemoryError, MemoryScope, NewFact, Recalled, Remembered, Turn};
pub use tool::{MemoryForgetTool, MemoryRecallTool, MemoryRememberTool, memory_tools, render};

/// Memory persistence and retrieval boundary. Callers see only this trait.
#[async_trait::async_trait]
pub trait Memory: Send + Sync {
    /// Short backend name for logs and status (`local`, `memoryos`).
    fn backend(&self) -> &'static str;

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
