use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("memory backend error: {0}")]
    Backend(String),
    #[error("memory fact {0} is not a current fact in this scope")]
    UnknownFact(String),
    #[error("invalid memory input: {0}")]
    InvalidInput(String),
}

/// Hard authorization boundary, applied before any ranking in every backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryScope {
    pub installation_id: String,
    pub principal_id: String,
    pub guild_id: Option<String>,
}

/// One message of a conversation, kept as raw evidence. Recording the same
/// `id` again in the same scope replaces the stored content (an edit).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: String,
    pub session_id: String,
    pub channel_id: String,
    pub thread_id: Option<String>,
    pub author_id: String,
    /// `user`, `assistant` or `system`.
    pub role: String,
    pub content: String,
    pub reply_to_id: Option<String>,
    pub occurred_at_ms: u64,
}

/// A fact the agent decided to keep.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewFact {
    /// Who or what the fact is about, such as `user` or `project agentos`.
    pub subject: String,
    /// Short relation in snake_case, such as `prefers` or `works_on`.
    pub kind: String,
    /// One self-contained statement.
    pub value: String,
    /// 0 to 1. Higher facts are recalled first when nothing matches the query.
    pub importance: f32,
    /// When the fact stops being true on its own.
    pub expires_at_ms: Option<u64>,
    /// Id of a current fact this one replaces.
    pub supersedes: Option<String>,
}

/// Outcome of [`crate::Memory::remember`].
#[derive(Debug, Clone, Serialize)]
pub struct Remembered {
    pub id: String,
    /// `active`, `corroborated` (an existing fact already said this) or
    /// `quarantined` (stored, but hidden from recall until approved).
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum Recalled {
    Fact {
        id: String,
        subject: String,
        kind: String,
        value: String,
    },
    Message {
        id: String,
        author_id: String,
        content: String,
        occurred_at_ms: u64,
    },
}
