//! Durable workflow state (ADR 0033): a dedicated `WorkflowStore` trait
//! with memory and SQLite backends, recovery-first verbs, and
//! **persist-before-ack** discipline — the engine records a transition
//! before the task progresses. Transitions and messages are append-only
//! with monotonic sequence numbers assigned by the store, so event
//! replay and audit are total orders.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::WorkflowId;
use crate::approvals::{ApprovalDecision, ApprovalRequest};
use crate::comm::AgentMessage;
use crate::error::WorkflowError;
use crate::events::WorkflowEvent;
use crate::plan::{TaskDef, WorkflowPlan};
use crate::spec::TeamConfig;
use crate::state::{TaskState, WorkflowPhase};

/// A durable task row: plan definition + execution bookkeeping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskRecord {
    /// Plan definition (frozen from validation for recovery).
    pub def: TaskDef,
    /// Current state.
    pub state: TaskState,
    /// Agent the task is assigned/assigned-to (pending/running).
    pub assigned_to: Option<String>,
    /// Executions attempted so far (1 on first assignment).
    pub attempts: u32,
    /// Completed rework rounds.
    pub rework_rounds: u32,
    /// Total successful merges into the integration branch by the integrator.
    pub integrated: bool,
    /// Last transition detail (policy name/reason).
    pub detail: String,
    /// Last observed message timestamp for stall detection.
    pub last_activity_ms: u64,
    /// Wall-clock start of the current run (for deadlines).
    pub started_at_ms: Option<u64>,
}

impl TaskRecord {
    /// Fresh record for a validated task.
    pub fn new(def: TaskDef, now_ms: u64) -> Self {
        Self {
            def,
            state: TaskState::Pending,
            assigned_to: None,
            attempts: 0,
            rework_rounds: 0,
            integrated: false,
            detail: "planned".into(),
            last_activity_ms: now_ms,
            started_at_ms: None,
        }
    }

    /// Dependencies (convenience over the frozen def).
    pub fn deps(&self) -> &[String] {
        &self.def.deps
    }
}

/// One transition in the durable audit trail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransitionRecord {
    pub task_id: String,
    pub from: TaskState,
    pub to: TaskState,
    /// Policy/reason detail.
    pub reason: String,
    /// Evidence pointer (commit hash, gate round, message id...).
    pub evidence: Option<String>,
    pub at_ms: u64,
}

/// One recorded workflow.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkflowRecord {
    pub id: WorkflowId,
    pub name: String,
    pub goal: String,
    pub phase: WorkflowPhase,
    pub plan: WorkflowPlan,
    pub team: TeamConfig,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    /// Final detail when terminal (failure reason / cancellation reason /
    /// summary).
    pub terminal_detail: Option<String>,
}

impl WorkflowRecord {
    /// Builds a fresh record with all tasks `planned`/pending.
    pub fn new(id: WorkflowId, plan: WorkflowPlan, team: TeamConfig, now_ms: u64) -> Self {
        Self {
            id,
            name: team.name.clone(),
            goal: plan.goal.clone(),
            phase: WorkflowPhase::Planning,
            plan,
            team,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            terminal_detail: None,
        }
    }
}

/// One quality-gate result with attached evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateResult {
    pub gate: String,
    pub verdict: crate::events::GateVerdict,
    /// Which rework/delivery round produced it.
    pub round: u32,
    pub evidence: serde_json::Value,
    pub at_ms: u64,
}

/// Storage abstraction for workflow durable state. Implementations must
/// be `Send + Sync`; the SQLite backend uses a per-call connection pool
/// (matching `agentos-session` conventions).
#[async_trait]
pub trait WorkflowStore: Send + Sync {
    /// Creates the workflow record with its full task set. Fails if the
    /// id already exists (idempotent create requires caller checks).
    async fn create_workflow(&self, wf: &WorkflowRecord) -> Result<(), WorkflowError>;

    /// Fetches a workflow record.
    async fn get_workflow(&self, id: &WorkflowId) -> Result<Option<WorkflowRecord>, WorkflowError>;

    /// Lists workflows, most recent first.
    async fn list_workflows(&self) -> Result<Vec<WorkflowRecord>, WorkflowError>;

    /// Persists a phase change (transition validity is engine-checked).
    async fn set_phase(
        &self,
        id: &WorkflowId,
        phase: WorkflowPhase,
        detail: Option<String>,
    ) -> Result<(), WorkflowError>;

    /// Saves the full task set (create path; tasks are keyed by id).
    async fn put_tasks(&self, id: &WorkflowId, tasks: &[TaskRecord]) -> Result<(), WorkflowError>;

    /// Loads every task record of a workflow.
    async fn get_tasks(&self, id: &WorkflowId) -> Result<Vec<TaskRecord>, WorkflowError>;

    /// **Persist-before-ack**: records a transition and updates the task
    /// row in the same durable action. Atomic in the store; callers
    /// treat `Err` as "transition didn't happen". `agent` is the owner
    /// to record (assignment/start) or `None` when unchanged.
    async fn record_transition(
        &self,
        id: &WorkflowId,
        task_id: &str,
        to: TaskState,
        agent: Option<String>,
        reason: String,
        evidence: Option<String>,
    ) -> Result<u64, WorkflowError>;

    /// Loads the workflow's transition audit trail in order.
    async fn list_transitions(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<TransitionRecord>, WorkflowError>;

    /// Records a structured message; returns the log sequence.
    async fn record_message(&self, message: &AgentMessage) -> Result<u64, WorkflowError>;

    /// Loads messages, optionally scoped to one task.
    async fn list_messages(
        &self,
        id: &WorkflowId,
        task_id: Option<&str>,
    ) -> Result<Vec<AgentMessage>, WorkflowError>;

    /// Records a gate result; returns the log sequence.
    async fn record_gate_result(
        &self,
        id: &WorkflowId,
        result: &GateResult,
    ) -> Result<u64, WorkflowError>;

    /// Loads all gate results in order.
    async fn list_gate_results(&self, id: &WorkflowId) -> Result<Vec<GateResult>, WorkflowError>;

    /// Stores (or refreshes) an approval request; idempotent on
    /// fingerprint.
    async fn upsert_approval(&self, request: &ApprovalRequest) -> Result<(), WorkflowError>;

    /// Records a decision on an approval request.
    async fn decide_approval(
        &self,
        id: &WorkflowId,
        fingerprint: &str,
        decision: &ApprovalDecision,
    ) -> Result<(), WorkflowError>;

    /// Fetches one approval by fingerprint.
    async fn get_approval(
        &self,
        id: &WorkflowId,
        fingerprint: &str,
    ) -> Result<Option<ApprovalRequest>, WorkflowError>;

    /// All undecided approvals of a workflow.
    async fn pending_approvals(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<ApprovalRequest>, WorkflowError>;

    /// All undecided approvals across every workflow (v0.12: the
    /// canonical pending-approval aggregation the Approval Inbox and
    /// Mission Control render), oldest request first.
    async fn pending_approvals_all(&self) -> Result<Vec<ApprovalRequest>, WorkflowError>;

    /// Records a workflow event; returns the persistent sequence number.
    async fn record_event(
        &self,
        id: &WorkflowId,
        event: &WorkflowEvent,
    ) -> Result<u64, WorkflowError>;

    /// Loads the event log in sequence order (replay source).
    async fn list_events(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<(u64, WorkflowEvent)>, WorkflowError>;
}

// ------------------------------------------------------------------ memory

/// In-memory backend: sub-second tests and ephemeral runs.
#[derive(Default)]
pub struct MemoryWorkflowStore {
    workflows: std::sync::Mutex<std::collections::HashMap<WorkflowId, MemoryWorkflow>>,
}

#[derive(Default)]
struct MemoryWorkflow {
    record: Option<WorkflowRecord>,
    tasks: Vec<TaskRecord>,
    transitions: Vec<TransitionRecord>,
    messages: Vec<AgentMessage>,
    gates: Vec<GateResult>,
    approvals: std::collections::HashMap<String, ApprovalRequest>,
    events: Vec<(u64, WorkflowEvent)>,
    seq: u64,
}

impl MemoryWorkflowStore {
    /// Empty store.
    pub fn new() -> Self {
        Self::default()
    }
}

impl MemoryWorkflowStore {
    fn with_workflow<T>(
        &self,
        id: &WorkflowId,
        f: impl FnOnce(&mut MemoryWorkflow) -> Result<T, WorkflowError>,
    ) -> Result<T, WorkflowError> {
        let mut guard = self.workflows.lock().expect("workflow store lock");
        let wf = guard
            .get_mut(id)
            .ok_or_else(|| WorkflowError::UnknownWorkflow(id.to_string()))?;
        f(wf)
    }

    fn with_record<T>(
        &self,
        id: &WorkflowId,
        f: impl FnOnce(&mut WorkflowRecord) -> Result<T, WorkflowError>,
    ) -> Result<T, WorkflowError> {
        self.with_workflow(id, |wf| {
            f(wf.record.as_mut().expect("workflow record present"))
        })
    }
}

#[async_trait]
impl WorkflowStore for MemoryWorkflowStore {
    async fn create_workflow(&self, wf: &WorkflowRecord) -> Result<(), WorkflowError> {
        let mut guard = self.workflows.lock().expect("workflow store lock");
        if guard.contains_key(&wf.id) {
            return Err(WorkflowError::Store(format!(
                "workflow {} already exists",
                wf.id
            )));
        }
        let now = crate::now_ms();
        let tasks = wf
            .plan
            .tasks
            .iter()
            .map(|def| TaskRecord::new(def.clone(), now))
            .collect();
        guard.insert(
            wf.id.clone(),
            MemoryWorkflow {
                record: Some(wf.clone()),
                tasks,
                ..MemoryWorkflow::default()
            },
        );
        Ok(())
    }

    async fn get_workflow(&self, id: &WorkflowId) -> Result<Option<WorkflowRecord>, WorkflowError> {
        let guard = self.workflows.lock().expect("workflow store lock");
        Ok(guard.get(id).and_then(|wf| wf.record.clone()))
    }

    async fn list_workflows(&self) -> Result<Vec<WorkflowRecord>, WorkflowError> {
        let guard = self.workflows.lock().expect("workflow store lock");
        let mut records: Vec<WorkflowRecord> =
            guard.values().filter_map(|wf| wf.record.clone()).collect();
        records.sort_by_key(|r| std::cmp::Reverse(r.created_at_ms));
        Ok(records)
    }

    async fn set_phase(
        &self,
        id: &WorkflowId,
        phase: WorkflowPhase,
        detail: Option<String>,
    ) -> Result<(), WorkflowError> {
        self.with_record(id, |record| {
            record.phase = phase;
            if phase.is_terminal() {
                record.terminal_detail = detail;
            }
            record.updated_at_ms = crate::now_ms();
            Ok(())
        })
    }

    async fn put_tasks(&self, id: &WorkflowId, tasks: &[TaskRecord]) -> Result<(), WorkflowError> {
        self.with_workflow(id, |wf| {
            wf.tasks = tasks.to_vec();
            Ok(())
        })
    }

    async fn get_tasks(&self, id: &WorkflowId) -> Result<Vec<TaskRecord>, WorkflowError> {
        self.with_workflow(id, |wf| Ok(wf.tasks.clone()))
    }

    async fn record_transition(
        &self,
        id: &WorkflowId,
        task_id: &str,
        to: TaskState,
        agent: Option<String>,
        reason: String,
        evidence: Option<String>,
    ) -> Result<u64, WorkflowError> {
        self.with_workflow(id, |wf| {
            let record = wf.record.as_mut().expect("workflow record present");
            let task = wf
                .tasks
                .iter_mut()
                .find(|t| t.def.id == task_id)
                .ok_or_else(|| WorkflowError::UnknownTask(task_id.to_owned()))?;
            let from = task.state;
            to.accepts_from(from)
                .then_some(())
                .ok_or_else(|| WorkflowError::StateTransition {
                    task: task_id.to_owned(),
                    from,
                    to,
                })?;

            task.state = to;
            if to == TaskState::Assigned {
                task.attempts = task.attempts.saturating_add(1);
            }
            task.detail.clone_from(&reason);
            task.last_activity_ms = crate::now_ms();
            if to == TaskState::Running {
                task.started_at_ms = Some(task.last_activity_ms);
            } else if to.is_terminal() || to == TaskState::Ready {
                task.started_at_ms = None;
            }
            if let Some(agent) = &agent {
                task.assigned_to = Some(agent.clone());
            } else if to.is_terminal() {
                task.assigned_to = None;
            }
            let at_ms = task.last_activity_ms;
            record.updated_at_ms = at_ms;
            wf.seq += 1;
            wf.transitions.push(TransitionRecord {
                task_id: task_id.to_owned(),
                from,
                to,
                reason,
                evidence,
                at_ms,
            });
            Ok(wf.seq)
        })
    }

    async fn list_transitions(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<TransitionRecord>, WorkflowError> {
        self.with_workflow(id, |wf| Ok(wf.transitions.clone()))
    }

    async fn record_message(&self, message: &AgentMessage) -> Result<u64, WorkflowError> {
        self.with_workflow(&message.workflow_id, |wf| {
            wf.seq += 1;
            wf.messages.push(message.clone());
            if let Some(task_id) = &message.task_id {
                if let Some(task) = wf.tasks.iter_mut().find(|t| &t.def.id == task_id) {
                    task.last_activity_ms = message.created_at_ms;
                }
            }
            Ok(wf.seq)
        })
    }

    async fn list_messages(
        &self,
        id: &WorkflowId,
        task_id: Option<&str>,
    ) -> Result<Vec<AgentMessage>, WorkflowError> {
        self.with_workflow(id, |wf| {
            Ok(wf
                .messages
                .iter()
                .filter(|m| {
                    task_id
                        .map(|t| m.task_id.as_deref() == Some(t))
                        .unwrap_or(true)
                })
                .cloned()
                .collect())
        })
    }

    async fn record_gate_result(
        &self,
        id: &WorkflowId,
        result: &GateResult,
    ) -> Result<u64, WorkflowError> {
        self.with_workflow(id, |wf| {
            wf.seq += 1;
            wf.gates.push(result.clone());
            Ok(wf.seq)
        })
    }

    async fn list_gate_results(&self, id: &WorkflowId) -> Result<Vec<GateResult>, WorkflowError> {
        self.with_workflow(id, |wf| Ok(wf.gates.clone()))
    }

    async fn upsert_approval(&self, request: &ApprovalRequest) -> Result<(), WorkflowError> {
        self.with_workflow(&request.workflow_id, |wf| {
            wf.approvals
                .entry(request.id.clone())
                .or_insert(request.clone());
            Ok(())
        })
    }

    async fn decide_approval(
        &self,
        id: &WorkflowId,
        fingerprint: &str,
        decision: &ApprovalDecision,
    ) -> Result<(), WorkflowError> {
        self.with_workflow(id, |wf| {
            let request = wf
                .approvals
                .get_mut(fingerprint)
                .ok_or_else(|| WorkflowError::Store(format!("unknown approval {fingerprint}")))?;
            request.decision.replace(decision.clone());
            Ok(())
        })
    }

    async fn get_approval(
        &self,
        id: &WorkflowId,
        fingerprint: &str,
    ) -> Result<Option<ApprovalRequest>, WorkflowError> {
        self.with_workflow(id, |wf| Ok(wf.approvals.get(fingerprint).cloned()))
    }

    async fn pending_approvals(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<ApprovalRequest>, WorkflowError> {
        self.with_workflow(id, |wf| {
            Ok(wf
                .approvals
                .values()
                .filter(|r| r.decision.is_none())
                .cloned()
                .collect())
        })
    }

    async fn pending_approvals_all(&self) -> Result<Vec<ApprovalRequest>, WorkflowError> {
        let guard = self.workflows.lock().expect("workflow store lock");
        let mut pending: Vec<ApprovalRequest> = guard
            .values()
            .flat_map(|wf| wf.approvals.values())
            .filter(|r| r.decision.is_none())
            .cloned()
            .collect();
        pending.sort_by_key(|r| r.requested_at_ms);
        Ok(pending)
    }

    async fn record_event(
        &self,
        id: &WorkflowId,
        event: &WorkflowEvent,
    ) -> Result<u64, WorkflowError> {
        self.with_workflow(id, |wf| {
            wf.seq += 1;
            wf.events.push((wf.seq, event.clone()));
            Ok(wf.seq)
        })
    }

    async fn list_events(
        &self,
        id: &WorkflowId,
    ) -> Result<Vec<(u64, WorkflowEvent)>, WorkflowError> {
        self.with_workflow(id, |wf| Ok(wf.events.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::comm::{MessageKind, MessagePayload};

    fn team() -> TeamConfig {
        TeamConfig::parse(r#"{"name":"t","agents":[{"name":"a","role":"developer"}]}"#)
            .expect("team")
    }

    fn plan() -> WorkflowPlan {
        WorkflowPlan::parse(
            r#"{"goal":"ship it","tasks":[
              {"id":"t1","title":"do","description":"work","role":"developer","acceptanceCriteria":["it works"]}
            ]}"#,
        )
        .expect("plan")
    }

    async fn setup() -> (crate::WorkflowId, MemoryWorkflowStore) {
        let id = crate::WorkflowId::new();
        let store = MemoryWorkflowStore::new();
        store
            .create_workflow(&WorkflowRecord::new(
                id.clone(),
                plan(),
                team(),
                crate::now_ms(),
            ))
            .await
            .expect("create");
        (id, store)
    }

    #[tokio::test]
    async fn persist_before_ack_transition_semantics() {
        let (id, store) = setup().await;
        // Pending -> Ready requires deps satisfied; record and confirm.
        let seq = store
            .record_transition(
                &id,
                "t1",
                TaskState::Ready,
                None,
                "deps satisfied".into(),
                None,
            )
            .await
            .expect("legal transition persisted");
        assert_eq!(seq, 1);
        let tasks = store.get_tasks(&id).await.expect("tasks");
        assert_eq!(tasks[0].state, TaskState::Ready);
        // Illegal transitions must be refused before anything mutates.
        let err = store
            .record_transition(&id, "t1", TaskState::Running, None, "skip".into(), None)
            .await
            .expect_err("Ready->Running is illegal");
        assert!(matches!(err, WorkflowError::StateTransition { .. }));
        let tasks = store.get_tasks(&id).await.expect("tasks");
        assert_eq!(tasks[0].state, TaskState::Ready, "no partial mutation");
        assert_eq!(store.list_transitions(&id).await.expect("trail").len(), 1);
    }

    #[tokio::test]
    async fn message_log_scoped_by_task() {
        let (id, store) = setup().await;
        let wf = id.clone();
        let env = AgentMessage::new(
            wf,
            MessageKind::ProgressUpdate,
            "a",
            "supervisor",
            Some("t1".into()),
            "corr",
            MessagePayload::Text {
                text: " ele_text ".into(),
            },
        );
        store.record_message(&env).await.expect("record");
        let all = store.list_messages(&id, None).await.expect("all");
        assert_eq!(all.len(), 1);
        let scoped = store.list_messages(&id, Some("t1")).await.expect("scoped");
        assert_eq!(scoped.len(), 1);
        let other = store.list_messages(&id, Some("nope")).await.expect("other");
        assert!(other.is_empty());
        // Message attachment updates stall-detection bookkeeping.
        let tasks = store.get_tasks(&id).await.expect("tasks");
        assert_eq!(tasks[0].last_activity_ms, env.created_at_ms);
    }

    #[tokio::test]
    async fn approval_flow() {
        let (id, store) = setup().await;
        let request = ApprovalRequest::new(
            id.clone(),
            "deliver",
            serde_json::json!({"branch": "main", "commit": "abc"}),
        );
        store.upsert_approval(&request).await.expect("upsert");
        assert_eq!(
            store.pending_approvals(&id).await.expect("pending").len(),
            1
        );
        store
            .decide_approval(
                &id,
                &request.id,
                &ApprovalDecision {
                    approved: true,
                    authority: "human".into(),
                    at_ms: crate::now_ms(),
                    reason: None,
                    cancelled: false,
                },
            )
            .await
            .expect("decide");
        assert!(
            store
                .pending_approvals(&id)
                .await
                .expect("pending")
                .is_empty()
        );
        let got = store
            .get_approval(&id, &request.id)
            .await
            .expect("get")
            .expect("present");
        assert!(got.decision.expect("decided").approved);
    }

    #[tokio::test]
    async fn events_accumulate_with_sequence_numbers() {
        let (id, store) = setup().await;
        let seq = store
            .record_event(
                &id,
                &WorkflowEvent::WorkflowStarted {
                    workflow_id: id.clone(),
                    goal: "goal".into(),
                },
            )
            .await
            .expect("event");
        assert_eq!(seq, 1);
        assert_eq!(store.list_events(&id).await.expect("events").len(), 1);
    }

    #[tokio::test]
    async fn unknown_workflows_error() {
        let (_id, store) = setup().await;
        let bogus = crate::WorkflowId("wf-nope".into());
        assert!(matches!(
            store.get_tasks(&bogus).await,
            Err(WorkflowError::UnknownWorkflow(_))
        ));
    }
}
