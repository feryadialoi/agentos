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
}
