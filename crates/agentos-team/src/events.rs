//! Typed workflow events (§5) with a live broadcast bus plus durable
//! sequence numbers assigned by the store; the headless server replays
//! the persisted log and tails the bus without gaps.

use serde::{Deserialize, Serialize};

use crate::WorkflowId;
use crate::comm::AgentMessage;
use crate::state::{TaskState, WorkflowPhase};

/// Workflow-level observability events.
// `MessageRecorded` carries the full envelope; events cross a
// broadcast queue as owned values and are serialized, never stored on
// hot-path stacks — the variant size difference is deliberate.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowEvent {
    WorkflowStarted {
        workflow_id: WorkflowId,
        goal: String,
    },
    WorkflowPhaseChanged {
        workflow_id: WorkflowId,
        from: WorkflowPhase,
        to: WorkflowPhase,
        reason: String,
    },
    WorkflowTerminal {
        workflow_id: WorkflowId,
        phase: WorkflowPhase,
        detail: String,
    },
    TaskTransition {
        workflow_id: WorkflowId,
        task_id: String,
        from: TaskState,
        to: TaskState,
        reason: String,
    },
    TaskAssigned {
        workflow_id: WorkflowId,
        task_id: String,
        agent: String,
        role: String,
    },
    MessageRecorded {
        workflow_id: WorkflowId,
        message: AgentMessage,
    },
    GateEvaluated {
        workflow_id: WorkflowId,
        gate: String,
        verdict: GateVerdict,
        round: u32,
        evidence: serde_json::Value,
    },
    IntegrationOutcome {
        workflow_id: WorkflowId,
        task_id: String,
        /// Merge result detail (conflicts carry the conflicted paths).
        detail: String,
    },
    ReworkScheduled {
        workflow_id: WorkflowId,
        task_id: String,
        round: u32,
        reason: String,
    },
    RecoveryInterrupted {
        workflow_id: WorkflowId,
        task_id: String,
    },
    ApprovalRequested {
        workflow_id: WorkflowId,
        fingerprint: String,
        action: String,
    },
    ApprovalDecided {
        workflow_id: WorkflowId,
        fingerprint: String,
        approved: bool,
        authority: String,
        /// True when nobody decided: a workflow cancel closed the parked
        /// request (`approved` is then `false`). Absent on events recorded
        /// before the flag existed, which read as `false`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cancelled: bool,
    },
}

/// Binary gate verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateVerdict {
    Pass,
    Fail,
}

/// Live fan-out for workflow events; consumers tolerate loss (bounded
/// broadcast, matching `AgentEvent` semantics in agentos-core).
#[derive(Clone, Debug)]
pub struct WorkflowEventBus {
    sender: tokio::sync::broadcast::Sender<(u64, WorkflowEvent)>,
}

impl Default for WorkflowEventBus {
    fn default() -> Self {
        let (sender, _) = tokio::sync::broadcast::channel(1024);
        Self { sender }
    }
}

impl WorkflowEventBus {
    /// New bus (channel is created lazily-active; publishing is mixing
    /// with replay by attachers).
    pub fn new() -> Self {
        Self::default()
    }

    /// Publishes a persisted event (seq assigned by the store).
    pub fn publish(&self, seq: u64, event: WorkflowEvent) {
        // Recreation is not an error when nobody subscribed.
        let _ = self.sender.send((seq, event));
    }

    /// Subscribe to live events; use with the store's `list_events` for
    /// replay-from-position semantics.
    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<(u64, WorkflowEvent)> {
        self.sender.subscribe()
    }
}

impl std::fmt::Display for WorkflowEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkflowEvent::WorkflowStarted { workflow_id, goal } => {
                write!(f, "workflow {workflow_id} started: {goal}")
            }
            WorkflowEvent::WorkflowPhaseChanged {
                workflow_id,
                from,
                to,
                reason,
            } => write!(f, "workflow {workflow_id}: {from:?} -> {to:?} ({reason})"),
            WorkflowEvent::WorkflowTerminal {
                workflow_id,
                phase,
                detail,
            } => write!(f, "workflow {workflow_id}: terminal {phase:?}: {detail}"),
            WorkflowEvent::TaskTransition {
                workflow_id,
                task_id,
                from,
                to,
                reason,
            } => write!(
                f,
                "workflow {workflow_id} task {task_id}: {from:?} -> {to:?} ({reason})"
            ),
            WorkflowEvent::TaskAssigned {
                workflow_id,
                task_id,
                agent,
                role,
            } => write!(
                f,
                "workflow {workflow_id} task {task_id} assigned to {agent} ({role})"
            ),
            WorkflowEvent::MessageRecorded {
                workflow_id,
                message,
            } => {
                write!(f, "workflow {workflow_id} message: {}", message.headline())
            }
            WorkflowEvent::GateEvaluated {
                workflow_id,
                gate,
                verdict,
                round,
                evidence,
            } => write!(
                f,
                "workflow {workflow_id} gate {gate} round {round}: {verdict:?} ({evidence})"
            ),
            WorkflowEvent::IntegrationOutcome {
                workflow_id,
                task_id,
                detail,
            } => write!(
                f,
                "workflow {workflow_id} integration task {task_id}: {detail}"
            ),
            WorkflowEvent::ReworkScheduled {
                workflow_id,
                task_id,
                round,
                reason,
            } => write!(
                f,
                "workflow {workflow_id} rework round {round} for {task_id}: {reason}"
            ),
            WorkflowEvent::RecoveryInterrupted {
                workflow_id,
                task_id,
            } => {
                write!(
                    f,
                    "workflow {workflow_id}: task {task_id} interrupted by recovery"
                )
            }
            WorkflowEvent::ApprovalRequested {
                workflow_id,
                fingerprint,
                action,
            } => {
                write!(
                    f,
                    "workflow {workflow_id} approval requested: {action} ({fingerprint})"
                )
            }
            WorkflowEvent::ApprovalDecided {
                workflow_id,
                fingerprint,
                approved,
                authority,
                ..
            } => {
                write!(
                    f,
                    "workflow {workflow_id} approval {fingerprint}: {approved} by {authority}"
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `cancelled` rides on a cancel close only; ordinary decisions and
    /// events recorded before the flag have no such key.
    #[test]
    fn approval_decided_carries_cancelled_only_when_set() {
        let closed = WorkflowEvent::ApprovalDecided {
            workflow_id: WorkflowId("wf".into()),
            fingerprint: "fp".into(),
            approved: false,
            authority: "workflow-cancelled".into(),
            cancelled: true,
        };
        let json = serde_json::to_value(&closed).expect("serialize");
        assert_eq!(json["cancelled"], true, "{json}");

        let decided = WorkflowEvent::ApprovalDecided {
            workflow_id: WorkflowId("wf".into()),
            fingerprint: "fp".into(),
            approved: true,
            authority: "operator-over-http".into(),
            cancelled: false,
        };
        let json = serde_json::to_value(&decided).expect("serialize");
        assert!(json.get("cancelled").is_none(), "{json}");

        let old: WorkflowEvent = serde_json::from_value(serde_json::json!({
            "type": "approval_decided",
            "workflow_id": "wf",
            "fingerprint": "fp",
            "approved": false,
            "authority": "operator-over-http",
        }))
        .expect("old event reads");
        assert!(matches!(
            old,
            WorkflowEvent::ApprovalDecided {
                cancelled: false,
                ..
            }
        ));
    }
}
