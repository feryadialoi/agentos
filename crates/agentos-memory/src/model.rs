use std::time::Duration;

use serde::{Deserialize, Serialize};

/// Longest recorded message kept, in characters. Longer text is cut.
pub const MAX_RECORDED_CHARS: usize = 4_000;
/// Longest single recalled item put into a turn's memory packet.
pub const MAX_RECALL_ITEM_CHARS: usize = 300;
/// Longest whole memory packet put into a turn, in characters.
pub const MAX_RECALL_PACKET_CHARS: usize = 6_000;

/// The principal allowed to forget or supersede legacy facts (rows written
/// before memory was per user, which have no owning user).
pub const LEGACY_OWNER_PRINCIPAL: &str = "owner";

#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    #[error("memory backend error: {0}")]
    Backend(String),
    #[error("memory fact {0} is not a current fact in this scope")]
    UnknownFact(String),
    #[error("invalid memory input: {0}")]
    InvalidInput(String),
    /// The backend refused the credentials (HTTP 401 or 403).
    #[error("memory backend rejected the credentials: {0}")]
    Unauthorized(String),
    /// The backend asked us to slow down (HTTP 429).
    #[error("memory backend is rate limited")]
    RateLimited { retry_after: Option<Duration> },
    /// A transient outage: a timeout, a refused connection or an HTTP 5xx.
    #[error("memory backend is unavailable: {0}")]
    Unavailable(String),
}

/// Hard authorization boundary, applied before any ranking in every backend.
///
/// Memory is per bot (`installation_id`, the bot's application id) and per
/// chat user (`user_id`, the message author's platform id; a peer bot gets
/// the peer bot's id). `principal_id` (the role, such as `owner`) and
/// `guild_id` stay part of the boundary.
///
/// Rows written before `user_id` existed are legacy: they have no user and
/// stay readable by every user of the same bot, role and guild, as before.
/// Every new write carries `user_id`. Only [`LEGACY_OWNER_PRINCIPAL`] may
/// forget or supersede a legacy fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryScope {
    pub installation_id: String,
    pub principal_id: String,
    pub guild_id: Option<String>,
    /// The chat platform's id for the person (or peer bot) being served.
    /// Must not be empty: an empty id fails closed.
    pub user_id: String,
    /// The channel or thread the turn runs in. Recalled verbatim messages
    /// come only from this conversation; facts are recalled guild wide.
    /// `None` recalls no messages.
    pub conversation: Option<String>,
}

impl MemoryScope {
    /// Refuses a scope with no user, so a missing id never reads or writes
    /// a shared bucket.
    pub(crate) fn check(&self) -> Result<(), MemoryError> {
        if self.user_id.trim().is_empty() {
            return Err(MemoryError::InvalidInput(
                "memory scope has no user id".into(),
            ));
        }
        Ok(())
    }

    /// Whether this caller may forget or supersede a legacy (user-less) fact.
    pub(crate) fn may_edit_legacy(&self) -> bool {
        self.principal_id == LEGACY_OWNER_PRINCIPAL
    }
}

/// `text` cut to at most `max` characters, on a character boundary, with
/// an ellipsis when it was cut.
pub fn clip_chars(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some(_) => {
            let keep = max.saturating_sub(1);
            let end = text.char_indices().nth(keep).map_or(text.len(), |(i, _)| i);
            format!("{}…", &text[..end])
        }
    }
}

/// Backend state for logs and status surfaces.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemoryHealth {
    /// `ok`, `paused` (circuit open, calls skipped) or `probing` (one trial
    /// call allowed after a pause).
    pub status: &'static str,
    /// True when the last pause was caused by rejected credentials.
    pub auth_error: bool,
    pub last_error: Option<String>,
}

impl MemoryHealth {
    pub fn ok() -> Self {
        Self {
            status: "ok",
            auth_error: false,
            last_error: None,
        }
    }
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
