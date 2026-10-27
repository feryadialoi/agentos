use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("memory backend error: {0}")]
    Backend(String),
    #[error("PostgreSQL extension `vector` is not installed in this database")]
    MissingVectorExtension,
    #[error("superseded memory fact {0} does not exist in this scope")]
    InvalidSupersedes(Uuid),
    #[error("embedding dimension must be 1536, got {0}")]
    EmbeddingDimension(usize),
}

/// Hard authorization boundary applied before either lexical or vector ranking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryScope {
    pub installation_id: String,
    pub principal_id: String,
    pub guild_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationEvent {
    pub id: String,
    pub scope: MemoryScope,
    pub channel_id: String,
    pub thread_id: Option<String>,
    pub session_id: String,
    pub author_id: String,
    pub role: String,
    pub content: String,
    pub reply_to_event_id: Option<String>,
    pub occurred_at_ms: u64,
    pub edited_at_ms: Option<u64>,
    pub deleted_at_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct NewMemoryFact {
    pub scope: MemoryScope,
    pub kind: String,
    pub subject: String,
    pub value: String,
    pub source_event_ids: Vec<String>,
    pub confidence: f32,
    pub importance: f32,
    pub valid_from_ms: Option<u64>,
    pub valid_until_ms: Option<u64>,
    pub supersedes: Option<Uuid>,
    pub embedding: Option<Vec<f32>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MemoryFact {
    pub id: Uuid,
    pub kind: String,
    pub subject: String,
    pub value: String,
    pub confidence: f32,
    pub importance: f32,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CoreMemory {
    pub id: Uuid,
    pub kind: String,
    pub subject: String,
    pub value: String,
    pub confidence: f32,
    pub importance: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct EpisodicHit {
    pub event_id: String,
    pub session_id: String,
    pub author_id: String,
    pub content: String,
    pub occurred_at_ms: u64,
    pub lexical_rank: Option<f32>,
    pub semantic_distance: Option<f32>,
    pub score: f32,
}
