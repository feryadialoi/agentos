//! What a run saves about itself while it works, so that it can go on after
//! a restart (ADR 0055).

use std::collections::HashMap;

use crate::ids::ToolCallId;
use crate::model::{StopReason, Usage};

/// Saves the progress of one run. The runtime calls it; whoever owns the
/// run's durable state implements it.
#[async_trait::async_trait]
pub trait RunJournal: Send + Sync + std::fmt::Debug {
    /// The run begins: its first message is the one at `position` in the
    /// stored conversation, counted from 0. When this fails, so does the run.
    async fn began(&self, position: usize) -> Result<(), String>;

    /// The model answered. Called before the answer is stored, so an answer
    /// in the conversation is always counted. When this fails, so does the
    /// run.
    async fn answered(&self, progress: &RunProgress) -> Result<(), String>;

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

/// What a run has used of its limits, as of the model's latest answer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunProgress {
    /// Model answers so far.
    pub turns: u32,
    pub usage: Usage,
    /// Why the latest answer ended.
    pub stop_reason: Option<StopReason>,
}

/// The saved result of a tool call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedResult {
    pub content: String,
    pub is_error: bool,
}

/// Everything saved of a run that a restart cut off.
#[derive(Debug, Clone)]
pub struct Resumption {
    /// Where the run begins in the stored conversation; `None` when it was
    /// cut off before that was saved.
    pub began: Option<usize>,
    pub progress: RunProgress,
    /// Every call that started. `None`: its end was never saved, so nobody
    /// knows what it did.
    pub calls: HashMap<ToolCallId, Option<SavedResult>>,
    /// When the run first started.
    pub started_at: std::time::SystemTime,
}
