//! In-memory session store for tests and ephemeral runs.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;

use agentos_core::ids::SessionId;
use agentos_core::message::Message;

use crate::{RunSummary, SessionError, SessionStore, SessionSummary};

#[derive(Default)]
struct SessionData {
    title: String,
    created_at_ms: u64,
    updated_at_ms: u64,
    messages: Vec<Message>,
    runs: Vec<RunSummary>,
}

/// Thread-safe in-memory [`SessionStore`].
#[derive(Default)]
pub struct MemoryStore {
    sessions: Mutex<HashMap<SessionId, SessionData>>,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl SessionStore for MemoryStore {
    async fn create_session(&self, title: &str) -> Result<SessionId, SessionError> {
        let id = SessionId::new();
        let now = now_ms();
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions.insert(
            id,
            SessionData {
                title: title.to_owned(),
                created_at_ms: now,
                updated_at_ms: now,
                messages: Vec::new(),
                runs: Vec::new(),
            },
        );
        Ok(id)
    }

    async fn get_session(&self, id: SessionId) -> Result<SessionSummary, SessionError> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
        Ok(SessionSummary {
            id,
            title: data.title.clone(),
            created_at_ms: data.created_at_ms,
            updated_at_ms: data.updated_at_ms,
            message_count: data.messages.len() as u32,
        })
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, SessionError> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut out: Vec<SessionSummary> = sessions
            .iter()
            .map(|(id, data)| SessionSummary {
                id: *id,
                title: data.title.clone(),
                created_at_ms: data.created_at_ms,
                updated_at_ms: data.updated_at_ms,
                message_count: data.messages.len() as u32,
            })
            .collect();
        out.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then(b.id.cmp(&a.id)));
        Ok(out)
    }

    async fn latest_session_with_title(
        &self,
        title: &str,
    ) -> Result<Option<SessionId>, SessionError> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(sessions
            .iter()
            .filter(|(_, data)| data.title == title)
            .max_by(|(a_id, a), (b_id, b)| {
                a.updated_at_ms.cmp(&b.updated_at_ms).then(a_id.cmp(b_id))
            })
            .map(|(id, _)| *id))
    }

    async fn append_message(
        &self,
        session: SessionId,
        message: &Message,
    ) -> Result<u32, SessionError> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data = sessions
            .get_mut(&session)
            .ok_or(SessionError::NotFound(session))?;
        data.messages.push(message.clone());
        data.updated_at_ms = now_ms();
        Ok(data.messages.len() as u32 - 1)
    }

    async fn load_messages(&self, session: SessionId) -> Result<Vec<Message>, SessionError> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data = sessions
            .get(&session)
            .ok_or(SessionError::NotFound(session))?;
        Ok(data.messages.clone())
    }

    async fn record_run(&self, run: &RunSummary) -> Result<(), SessionError> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data = sessions
            .get_mut(&run.session_id)
            .ok_or(SessionError::NotFound(run.session_id))?;
        data.runs.push(run.clone());
        Ok(())
    }

    async fn list_runs(&self, session: SessionId) -> Result<Vec<RunSummary>, SessionError> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let data = sessions
            .get(&session)
            .ok_or(SessionError::NotFound(session))?;
        Ok(data.runs.clone())
    }

    async fn delete_session(&self, session: SessionId) -> Result<(), SessionError> {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions
            .remove(&session)
            .map(|_| ())
            .ok_or(SessionError::NotFound(session))
    }
}
