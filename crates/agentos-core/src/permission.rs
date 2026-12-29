//! Permission evaluation and human-approval contracts.
//!
//! Policy (when an operation is allowed) is separated from mechanism (tool
//! execution). [`PermissionPolicy`] classifies a request; [`ApprovalHandler`]
//! resolves [`Decision::Ask`] requests, possibly by prompting a human.

use crate::tool::SideEffect;

/// A permission decision for a single tool-call request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

/// A request for permission to execute one tool call.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PermissionRequest {
    /// Tool name.
    pub tool: String,
    /// Parsed tool input arguments.
    pub input: serde_json::Value,
    /// The tool's declared side-effect class.
    pub side_effect: SideEffect,
    /// The folder the call works in, when whoever asks knows it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<std::path::PathBuf>,
    /// The same call was cut off by a restart earlier in this run, and nobody
    /// knows what it did. Only a person may allow it: no grant, rule or auto
    /// mode counts.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub after_interruption: bool,
    /// The model's tool call this is about. A request that waits when the
    /// server stops is found again by it. `None` for a call of a script.
    #[serde(skip)]
    pub call_id: Option<String>,
}

/// Decides whether a tool call may proceed.
///
/// Policies must be fast and must not perform I/O other than reading their
/// own configuration; interactive approval belongs to
/// [`ApprovalHandler`].
#[async_trait::async_trait]
pub trait PermissionPolicy: Send + Sync {
    async fn evaluate(&self, request: &PermissionRequest) -> Decision;
}

/// Resolves [`Decision::Ask`] outcomes.
///
/// This is where interactive prompts, remote approvals, or explicit
/// auto-approval (trusted development mode) live. An unattended agent must
/// not install an auto-approving handler for dangerous operations.
#[async_trait::async_trait]
pub trait ApprovalHandler: Send + Sync {
    /// Returns `true` when the operation is approved.
    async fn request_approval(&self, request: &PermissionRequest) -> bool;

    /// Like [`ApprovalHandler::request_approval`], but tells a refusal
    /// apart from a request nobody answered in time, so the model is not
    /// told a person said no when nobody did. The default reports every
    /// `false` as a refusal.
    async fn request_approval_outcome(&self, request: &PermissionRequest) -> ApprovalOutcome {
        if self.request_approval(request).await {
            ApprovalOutcome::Approved
        } else {
            ApprovalOutcome::Denied
        }
    }

    /// For a call about which a hook wants the person to decide, for the
    /// reason `why`. A handler that answers by itself must not do so here.
    async fn request_from_person(&self, request: &PermissionRequest, why: &str) -> ApprovalOutcome {
        let _ = why;
        self.request_approval_outcome(request).await
    }
}

/// How an approval request ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Approved,
    /// A person refused.
    Denied,
    /// Nobody answered before the request expired.
    NoAnswer,
}
