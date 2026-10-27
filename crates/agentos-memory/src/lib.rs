//! Scoped conversational memory for AgentOS.
//!
//! Memory is derived, correctable context. It is deliberately separate from
//! session transcripts (`agentos-session`) and authoritative project
//! knowledge (`agentos-knowledge`). PostgreSQL is the production backend;
//! embeddings are a rebuildable pgvector index, never the source of truth.

mod model;
mod postgres;

pub use model::{
    ConversationEvent, CoreMemory, EpisodicHit, MemoryError, MemoryFact, MemoryScope, NewMemoryFact,
};
pub use postgres::PostgresMemoryStore;

/// Production memory persistence and retrieval boundary.
#[async_trait::async_trait]
pub trait MemoryStore: Send + Sync {
    async fn append_event(&self, event: &ConversationEvent) -> Result<(), MemoryError>;
    async fn upsert_fact(&self, fact: &NewMemoryFact) -> Result<MemoryFact, MemoryError>;
    async fn core_memory(
        &self,
        scope: &MemoryScope,
        limit: u32,
    ) -> Result<Vec<CoreMemory>, MemoryError>;
    async fn search_episodes(
        &self,
        scope: &MemoryScope,
        query: &str,
        embedding: Option<&[f32]>,
        limit: u32,
    ) -> Result<Vec<EpisodicHit>, MemoryError>;
    async fn forget_fact(&self, scope: &MemoryScope, id: uuid::Uuid) -> Result<bool, MemoryError>;
}
