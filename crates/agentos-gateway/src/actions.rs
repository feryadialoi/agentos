//! The port into AgentOS application services. Adapters never touch
//! AgentOS internals; the core executes commands only through these
//! methods, and implementations (server-side) surface exactly the
//! workflow/group data commands need — as provider-neutral view
//! models.

use async_trait::async_trait;

use crate::error::GatewayError;

/// One workflow, summarized for an operator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowSummary {
    pub id: String,
    /// Mission goal, verbatim.
    pub goal: String,
    pub phase: String,
    pub tasks_completed: usize,
    pub tasks_total: usize,
    pub tasks_failed: usize,
    /// Blocking reason when the workflow is blocked/failed.
    pub blocked_reason: Option<String>,
    pub started_ms: u64,
}

/// Unmistakable task row (task ids/titles transcribed exactly).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSummary {
    pub id: String,
    pub title: String,
    pub state: String,
    pub assigned_to: Option<String>,
    pub attempts: u32,
    pub detail: Option<String>,
}

/// Workflow detail: summary + exact task rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowDetail {
    pub summary: WorkflowSummary,
    pub tasks: Vec<TaskSummary>,
}

/// A pending human approval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalSummary {
    pub workflow_id: String,
    /// The exact fingerprint identifier AgentOS resolves decisions by.
    pub fingerprint: String,
    pub action_kind: String,
    /// Human description of the requested action (from AgentOS).
    pub action_display: String,
    pub requested_at_ms: u64,
    /// `None` while pending.
    pub decision: Option<bool>,
}

/// Model/provider readiness for the status surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderReadiness {
    pub name: String,
    pub ready: bool,
}

/// Server status snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatusReport {
    pub workflows_total: usize,
    pub active_count: usize,
    pub failed_count: usize,
    pub blocked_count: usize,
    pub pending_approvals: usize,
    // `None` = the deployment exposed no provider list.
    pub providers: Option<Vec<ProviderReadiness>>,
}

/// Link kinds the gateway may attach to messages (Agent Studio deep
/// links; adapters resolve the base URL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Workflow,
    Approval,
    Studio,
}

#[async_trait]
pub trait WorkflowActions: Send + Sync {
    async fn status(&self) -> Result<StatusReport, GatewayError>;
    async fn list_workflows(&self, limit: usize) -> Result<Vec<WorkflowSummary>, GatewayError>;
    async fn get_workflow(&self, workflow_id: &str) -> Result<WorkflowDetail, GatewayError>;
    async fn list_approvals(
        &self,
        workflow_id: Option<&str>,
    ) -> Result<Vec<ApprovalSummary>, GatewayError>;
    /// Agent Studio target link when the deployment configures one.
    async fn studio_link(&self, kind: LinkKind, target: &str) -> Option<String>;
}
