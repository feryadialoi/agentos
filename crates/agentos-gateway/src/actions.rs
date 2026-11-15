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
    /// Tokens the deployment used today (UTC) and its daily limit, when
    /// it has token budgets. `None` = no line in the report.
    pub tokens_today: Option<(u64, Option<u64>)>,
}

/// Link kinds the gateway may attach to messages (Agent Studio deep
/// links; adapters resolve the base URL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Workflow,
    Approval,
    Studio,
}

/// What cancelling one workflow would stop, shown before the operator
/// confirms. `actions` is empty when the workflow already finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CancelPreview {
    pub workflow_id: String,
    /// Mission goal, verbatim.
    pub goal: String,
    pub phase: String,
    /// The workflow reached a terminal phase: nothing to cancel.
    pub finished: bool,
    pub running: usize,
    pub queued: usize,
    pub blocked: usize,
    /// Undecided approvals that cancelling drops.
    pub pending_approvals: usize,
    /// Confirm/keep actions (single-use tokens minted server-side).
    pub actions: Vec<crate::domain::MessageAction>,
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
    /// The cancel preview plus its confirm/keep actions. Deployments
    /// that cannot cancel from chat keep the default refusal.
    async fn cancel_preview(&self, workflow_id: &str) -> Result<CancelPreview, GatewayError> {
        let _ = workflow_id;
        Err(GatewayError::Unauthorized(
            "workflow cancellation is not available here".into(),
        ))
    }
}

/// One configured MCP server, summarized for an operator (the manager's
/// view: status, toggle, and the last probe's redacted detail).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerSummary {
    pub name: String,
    pub transport: String,
    pub status: String,
    pub enabled: bool,
    /// Failure detail (redacted) when the last probe failed.
    pub detail: Option<String>,
    pub tool_count: Option<usize>,
}

/// One MCP tool discovered from a connected server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpToolSummary {
    pub name: String,
    pub description: String,
}

/// One active skill, summarized for the chat surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    /// `workspace` or `global`.
    pub source: String,
}

/// The skills an agent turn can load right now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillCatalog {
    pub skills: Vec<SkillSummary>,
    /// Skill packages skipped because they failed validation.
    pub invalid: usize,
}

/// Read-only skills surface behind `/skills`.
#[async_trait]
pub trait SkillActions: Send + Sync {
    async fn list_skills(&self) -> Result<SkillCatalog, GatewayError>;
}

/// The MCP management surface (Claude-Code-convention `/mcp` panel):
/// list/status are read-shaped; toggle/reconnect/login/logout are
/// state-shaped.
#[async_trait]
pub trait McpActions: Send + Sync {
    async fn list_servers(&self) -> Result<Vec<McpServerSummary>, GatewayError>;
    async fn server_status(&self, name: &str) -> Result<McpServerSummary, GatewayError>;
    async fn server_tools(&self, name: &str) -> Result<Vec<McpToolSummary>, GatewayError>;
    /// Force a fresh connection probe and return the recorded view.
    async fn reconnect(&self, name: &str) -> Result<McpServerSummary, GatewayError>;
    /// The confirm prompt for flipping a server: the current view plus
    /// the confirmation actions (the mint lives server-side where the
    /// expiring-token registry is).
    async fn toggle_confirm(
        &self,
        name: &str,
    ) -> Result<(McpServerSummary, Vec<crate::domain::MessageAction>), GatewayError>;
    async fn logout(&self, name: &str) -> Result<McpServerSummary, GatewayError>;
    /// The URL for the interactive OAuth login (browser round trip).
    async fn login_url(&self, name: &str) -> Result<String, GatewayError>;
}
