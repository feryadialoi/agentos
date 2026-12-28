//! Provider-neutral control plane used by message gateways.
//!
//! Adapters describe intent here instead of depending on the native agent
//! loop. A Claude SDK, Hermes, or remote runtime can implement the same
//! boundary without changing Discord admission, queueing, or delivery.

use std::sync::Arc;

use async_trait::async_trait;

use crate::api::{ApiError, RunStatus};
use crate::registry::ExecutionEntry;
use crate::supervisor::{Submission, Supervisor};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusyInputMode {
    Queue,
    Interrupt,
    /// Deliver at the next safe model boundary. The native runtime currently
    /// implements this as a durable boundary queue, never mid-tool mutation.
    Steer,
}

impl BusyInputMode {
    pub fn parse(value: Option<&str>) -> Self {
        match value {
            Some("interrupt") => Self::Interrupt,
            Some("steer") => Self::Steer,
            _ => Self::Queue,
        }
    }
}

pub struct RuntimeTurnRequest {
    pub session_id: String,
    pub input_text: String,
    pub images: Vec<agentos_core::message::ContentBlock>,
    pub model: Option<String>,
    pub working_directory: Option<String>,
    pub tool_policy: agentos::RunToolPolicy,
    /// Context the model sees for this turn only (recalled memory, persona,
    /// sibling bots); never stored in the session.
    pub ephemeral_context: Option<String>,
    pub required_files: Vec<std::path::PathBuf>,
    pub principal: String,
    pub idempotency_key: Option<String>,
    pub request_hash: String,
    /// Whose usage ledger row the turn's tokens are charged to.
    pub usage_account: Option<crate::budgets::UsageAccount>,
    /// The tokens the turn's admission reserved. It goes with the
    /// execution; a request that creates none releases it by dropping it.
    pub usage_reservation: Option<crate::budgets::Reservation>,
    /// Where the answer goes, saved so that the turn can go on after a
    /// restart.
    pub delivery: Option<crate::run_record::ChatDelivery>,
}

#[async_trait]
pub trait ConversationRuntime: Send + Sync {
    async fn submit(&self, request: RuntimeTurnRequest) -> Result<Submission, ApiError>;
    async fn interrupt_session(&self, session_id: &str) -> Result<usize, ApiError>;
    async fn active_for_session(&self, session_id: &str) -> Vec<Arc<ExecutionEntry>>;
}

#[async_trait]
impl ConversationRuntime for Supervisor {
    async fn submit(&self, request: RuntimeTurnRequest) -> Result<Submission, ApiError> {
        let tool_policy = match request.ephemeral_context {
            Some(context) => request.tool_policy.with_ephemeral_context(context),
            None => request.tool_policy,
        };
        self.submit_with_images_and_policy(
            request.session_id,
            request.input_text,
            request.images,
            request.model,
            request.working_directory,
            &request.principal,
            request.idempotency_key,
            &request.request_hash,
            tool_policy,
            request.required_files,
            request.usage_account,
            request.usage_reservation,
            request.delivery,
        )
        .await
    }

    async fn interrupt_session(&self, session_id: &str) -> Result<usize, ApiError> {
        let active = self.registry.active_for_session(session_id).await;
        let mut interrupted = 0;
        for entry in active {
            match self.cancel(&entry.spec.id).await {
                Ok(RunStatus::Cancelling | RunStatus::Cancelled) => interrupted += 1,
                Ok(_) => {}
                Err(error) if error.code == "already_terminal" => {}
                Err(error) => return Err(error),
            }
        }
        Ok(interrupted)
    }

    async fn active_for_session(&self, session_id: &str) -> Vec<Arc<ExecutionEntry>> {
        self.registry.active_for_session(session_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::BusyInputMode;

    #[test]
    fn busy_mode_is_safe_by_default() {
        assert_eq!(BusyInputMode::parse(None), BusyInputMode::Queue);
        assert_eq!(BusyInputMode::parse(Some("unknown")), BusyInputMode::Queue);
        assert_eq!(
            BusyInputMode::parse(Some("interrupt")),
            BusyInputMode::Interrupt
        );
        assert_eq!(BusyInputMode::parse(Some("steer")), BusyInputMode::Steer);
    }
}
