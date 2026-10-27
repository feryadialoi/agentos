//! Workflow namespace for AgentOS autonomous teams.
//!
//! [`agentos-multi`](https://docs.rs/agentos-multi) supplies the subagent
//! primitives; this crate layers the *workflow* on top of them (ADR 0031)
//! so the orchestration engine never hardcodes roles or workflows:
//!
//! - [`spec`]: declarative team configuration (JSONC — ADR 0016).
//! - [`plan`]: workflow plans with acceptance criteria and deterministic
//!   validation (cycles, dependencies, roles, gates).
//! - [`state`]: the task state machine and workflow phases (§4).
//! - [`comm`]: structured inter-agent messages with correlation ids (§3C).
//! - [`store`]: durable workflow state behind [`store::WorkflowStore`] —
//!   persist-before-ack transitions, memory + SQLite backends (ADR 0033).
//! - [`scheduler`]: dependency-aware, idempotent scheduling over a bounded
//!   concurrency pool.
//! - [`executor`]: round workspaces (task branches per worktree) + result
//!   conversion for the integrator.
//! - [`integrate`]: task branches merged into an integration branch with
//!   conflict → bounded rework (ADR 0032).
//! - [`gates`]: evidence-backed quality gates; failures trigger bounded
//!   rework or escalation, never infinite loops (§3E).
//! - [`approvals`]: durable, fingerprinted workflow-level approvals (§3G).
//! - [`supervisor`]: deterministic policy supervision over observable
//!   state (ADR 0034).
//! - [`engine`]: the driver tying Planning → Execution → Delivery.
//! - [`events`]: typed workflow events for the headless server (§5).

pub mod approvals;
pub mod comm;
pub mod engine;
pub mod enhancers;
pub mod error;
pub mod events;
pub mod executor;
pub mod factory;
pub mod gates;
pub mod integrate;
pub mod plan;
pub mod scheduler;
pub mod spec;
pub mod sqlite;
pub mod state;
pub mod store;
pub mod supervisor;
pub mod workspace;

pub use approvals::{
    ApprovalDecision, ApprovalHandler, ApprovalRequest, DenyAllApprovals, PollingApprovals,
    StaticApprovalStore,
};
pub use comm::{AgentMessage, MessageKind, MessagePayload, ReviewVerdict};
pub use engine::{Engine, EngineConfig, TaskSummary, WorkflowMetrics, WorkflowReport};
pub use error::WorkflowError;
pub use events::{GateVerdict, WorkflowEvent, WorkflowEventBus};
pub use executor::{TaskExecutionArtifacts, TaskOutcome, TaskPrompt};
pub use factory::{
    FactoryResources, NoEnhancer, RoleAgentEnhancer, RoundRegistry, WorkflowAgentFactory,
};
pub use integrate::{IntegrationAction, IntegrationOutcome, Integrator};
pub use plan::{TaskDef, WorkflowPlan};
pub use scheduler::{Scheduler, SchedulerLimits};
pub use spec::{AgentDef, GateDef, GateKind, TeamConfig, WorkflowConfig};
pub use sqlite::SqliteWorkflowStore;
pub use state::{TaskState, TransitionReason, WorkflowPhase};
pub use store::{GateResult, TaskRecord, TransitionRecord, WorkflowRecord, WorkflowStore};
pub use supervisor::{SupervisionPolicy, Supervisor, SupervisorAction};

/// Durable identifier of one workflow execution.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct WorkflowId(pub String);

impl std::default::Default for WorkflowId {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkflowId {
    /// Generates a fresh unique id.
    pub fn new() -> Self {
        Self(format!("wf-{}", uuid::Uuid::now_v7().simple()))
    }
}

impl std::fmt::Display for WorkflowId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Unix epoch milliseconds for event and record timestamps.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}
