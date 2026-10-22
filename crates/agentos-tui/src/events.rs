//! UI-side event types flowing from the runtime bridge (and other
//! async producers) into the single-ownership app state.

use agentos::AgentEvent;
use agentos_core::permission::PermissionRequest;
use agentos_session::SessionSummary;

/// An approval answer from the permission dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAnswer {
    AllowOnce,
    AllowSession,
    Deny,
}

/// A pending permission request routed to the UI. The reply channel is
/// consumed exactly once (`take()`); a dropped receiver answers `Deny`
/// by contract (the bridge treats it as denial).
#[derive(Debug)]
pub struct ApprovalPrompt {
    pub id: u64,
    pub request: PermissionRequest,
    pub reply: tokio::sync::oneshot::Sender<ApprovalAnswer>,
}

/// Messages produced by async producers (runtime bridge, discovery,
/// signals) and consumed by the UI loop.
#[derive(Debug)]
pub enum UiEvent {
    /// An `AgentEvent` from the active run.
    Runtime(Box<AgentEvent>),
    /// The active run's task ended (join handle observed).
    RunTaskEnded,
    /// A permission dialog should appear.
    ApprovalRequested(ApprovalPrompt),
    /// Model catalog delta (per provider instance).
    ModelCatalog {
        provider: String,
        models: Result<Vec<String>, String>,
        /// True on the final provider in the refresh batch.
        done: bool,
    },
    /// Session listing results.
    Sessions(Vec<SessionSummary>),
    /// The canonical id of the now-active session (bridge truth).
    SessionActivated(String),
    /// Current git branch (None = not a repo / unavailable).
    GitBranch(Option<String>),
    /// Workspace file list for `@` mentions.
    FileMentions(Vec<String>),
    /// Registered tool summaries (name, description).
    ToolSummaries(Vec<(String, String)>),
    /// Subagent identities (from `[agents]` registry).
    AgentIdentities(Vec<String>),
    /// A non-fatal status flash (shown in the status bar / notices).
    Flash {
        tone: crate::theme::Tone,
        text: String,
    },
    /// SIGTERM / SIGINT graceful shutdown request.
    Shutdown,
}

/// Aggregated streaming deltas are coalesced by the bridge before they
/// become [`UiEvent::Runtime`] events, bounding redraw frequency.
pub const RUNTIME_CHANNEL_CAPACITY: usize = 512;
pub const INPUT_CHANNEL_CAPACITY: usize = 64;
pub const APPROVAL_CHANNEL_CAPACITY: usize = 8;
