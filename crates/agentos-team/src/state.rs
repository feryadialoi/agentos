//! The task state machine and workflow phases (v0.10 §4).
//!
//! Terminal task states are [`TaskState::Completed`] and
//! [`TaskState::Cancelled`]; [`TaskState::Failed`] is terminal only when
//! its attempt budget is exhausted (the [`crate::supervisor`] enforces
//! that; here the state machine exposes the legal retry transition).

use serde::{Deserialize, Serialize};

/// State of one task in the workflow DAG.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Depends on tasks that are not terminal yet.
    Pending,
    /// All dependencies terminal-success; available for assignment.
    Ready,
    /// Claimed by an agent; work not started.
    Assigned,
    /// Agent running the task.
    Running,
    /// Execution halted awaiting input (question, stall, allocation).
    Blocked,
    /// Execution failed; retry/rework possible within budget.
    Failed,
    /// Done with an accepted artifact.
    Completed,
    /// Terminal spine-gone state: workflow cancelled or superseded.
    Cancelled,
}

impl TaskState {
    /// All states, for exhaustive recovery sweeps and tests.
    pub const ALL: [TaskState; 8] = [
        TaskState::Pending,
        TaskState::Ready,
        TaskState::Assigned,
        TaskState::Running,
        TaskState::Blocked,
        TaskState::Failed,
        TaskState::Completed,
        TaskState::Cancelled,
    ];

    /// No further transitions allowed.
    pub fn is_terminal(self) -> bool {
        matches!(self, TaskState::Completed | TaskState::Cancelled)
    }

    /// True once a dependency has a resolvable answer for downstream
    /// scheduling (terminal-success vs terminal-failure).
    pub fn is_success(self) -> bool {
        matches!(self, TaskState::Completed)
    }

    /// Currently occupying an agent (unschedulable until it frees up).
    pub fn is_active(self) -> bool {
        matches!(self, TaskState::Assigned | TaskState::Running)
    }

    /// Wire name (stable HTTP-surface label).
    pub fn name(&self) -> &'static str {
        match self {
            TaskState::Pending => "pending",
            TaskState::Ready => "ready",
            TaskState::Assigned => "assigned",
            TaskState::Running => "running",
            TaskState::Blocked => "blocked",
            TaskState::Failed => "failed",
            TaskState::Completed => "completed",
            TaskState::Cancelled => "cancelled",
        }
    }

    /// Whether a direct transition `from → self` is legal.
    pub fn accepts_from(self, from: TaskState) -> bool {
        use TaskState::*;
        matches!(
            (from, self),
            (Pending, Ready)
                | (Ready, Assigned)
                | (Assigned, Running)
                | (Running, Completed)
                | (Running, Failed)
                | (Running, Blocked)
                | (Blocked, Ready)
                | (Failed, Ready)
                // Bounded rework rolls terminal work back into the
                // schedule under the supervisor's round budget — gated
                // by rework counters, so it can never loop freely.
                | (Completed, Ready)
                // Assignment/injection failures come back out of the
                // running path in bounded form.
                | (Assigned, Failed)
                // Supervisor may requeue a stalled assignment.
                | (Assigned, Ready)
                | (Running, Ready) // requeue for retry after requeue-able failure
                | (Pending, Cancelled)
                | (Ready, Cancelled)
                | (Assigned, Cancelled)
                | (Running, Cancelled)
                | (Blocked, Cancelled)
                | (Failed, Cancelled)
        )
    }
}

/// Coarse workflow lifecycle: Planning → Execution → Delivery (v0.10 §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowPhase {
    /// Plan under construction/validation; no agent runs.
    Planning,
    /// DAG execution and integration loop.
    Execution,
    /// Final gates and deliverable assembly (rework may bounce back).
    Delivery,
    /// Delivered successfully.
    Completed,
    /// Escalation/budget exhausted with an unresolved failure.
    Failed,
    /// Cancelled by operator or supervisor.
    Cancelled,
}

impl WorkflowPhase {
    pub const ALL: [WorkflowPhase; 6] = [
        WorkflowPhase::Planning,
        WorkflowPhase::Execution,
        WorkflowPhase::Delivery,
        WorkflowPhase::Completed,
        WorkflowPhase::Failed,
        WorkflowPhase::Cancelled,
    ];

    /// Wire name (serde serialization constant; stable API for the
    /// HTTP surface).
    pub fn name(&self) -> &'static str {
        match self {
            WorkflowPhase::Planning => "planning",
            WorkflowPhase::Execution => "execution",
            WorkflowPhase::Delivery => "delivery",
            WorkflowPhase::Completed => "completed",
            WorkflowPhase::Failed => "failed",
            WorkflowPhase::Cancelled => "cancelled",
        }
    }

    /// No further transitions.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            WorkflowPhase::Completed | WorkflowPhase::Failed | WorkflowPhase::Cancelled
        )
    }

    pub fn accepts_from(self, from: WorkflowPhase) -> bool {
        use WorkflowPhase::*;
        matches!(
            (from, self),
            (Planning, Execution) | (Execution, Delivery) | (Delivery, Execution) // bounded rework
                | (Execution, Completed)
                | (Delivery, Completed)
                | (Delivery, Failed)
                | (Execution, Failed)
                | (Planning, Failed)
                | (Planning, Delivery) // degenerate zero-task-workflows
                | (Execution, Cancelled)
                | (Planning, Cancelled)
                | (Delivery, Cancelled)
        )
    }
}

/// Named transition reasons recorded with every state change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransitionReason {
    /// Dependencies became terminal-success.
    DepsSatisfied,
    /// Scheduler picked the task for an idle agent.
    Assigned { agent: String },
    /// Agent picked up and started the task.
    Started,
    /// Acceptance evidence recorded.
    Completed,
    /// Generic terminal failure (deadline, fatal error, budget).
    Failed { reason: String },
    /// Stall/question/escalation pending; needs supervisor or human.
    Blocked { reason: String },
    /// Rework scheduled within its bounded round budget.
    Rework { round: u32, reason: String },
    /// Retry after assignment failure (e.g., last one lost capacity).
    Retried { round: u32 },
    /// Operator or supervisor cancelled.
    Cancelled { reason: String },
    /// Integrator recorded the merged artifact.
    Integrated { commit: String },
    /// Workflow restart marks unreachable executions honestly.
    InterruptedByRecovery,
}

impl TransitionReason {
    /// Short policy/evidence string into the transition record.
    pub fn detail(&self) -> String {
        match self {
            TransitionReason::DepsSatisfied => "deps satisfied".into(),
            TransitionReason::Assigned { agent } => format!("assigned to {agent}"),
            TransitionReason::Started => "agent started".into(),
            TransitionReason::Completed => "completed".into(),
            TransitionReason::Failed { reason } => format!("failed: {reason}"),
            TransitionReason::Blocked { reason } => format!("blocked: {reason}"),
            TransitionReason::Rework { round, reason } => format!("rework round {round}: {reason}"),
            TransitionReason::Retried { round } => format!("retry {round}"),
            TransitionReason::Cancelled { reason } => format!("cancelled: {reason}"),
            TransitionReason::Integrated { commit } => format!("integrated {commit}"),
            TransitionReason::InterruptedByRecovery => "interrupted by recovery".into(),
        }
    }
}

/// Validates a planned task transition; returns the transition reason
/// wrapped as `Err` when illegal (callers persist only legal moves).
pub fn check_transition(
    from: TaskState,
    to: TaskState,
    task: &str,
) -> Result<(), crate::error::WorkflowError> {
    if to.accepts_from(from) {
        Ok(())
    } else {
        Err(crate::error::WorkflowError::StateTransition {
            task: task.to_owned(),
            from,
            to,
        })
    }
}

/// Validates a workflow-phase transition.
pub fn check_phase(
    from: WorkflowPhase,
    to: WorkflowPhase,
) -> Result<(), crate::error::WorkflowError> {
    if to.accepts_from(from) {
        Ok(())
    } else {
        Err(crate::error::WorkflowError::Phase { from, to })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legal_happy_path_transitions() {
        for (from, to) in [
            (TaskState::Pending, TaskState::Ready),
            (TaskState::Ready, TaskState::Assigned),
            (TaskState::Assigned, TaskState::Running),
            (TaskState::Running, TaskState::Completed),
        ] {
            assert!(
                check_transition(from, to, "t").is_ok(),
                "{from:?} -> {to:?} must be legal"
            );
        }
    }

    #[test]
    fn failure_and_recovery_paths() {
        for (from, to) in [
            (TaskState::Running, TaskState::Failed),
            (TaskState::Failed, TaskState::Ready),
            (TaskState::Running, TaskState::Blocked),
            (TaskState::Blocked, TaskState::Ready),
            (TaskState::Assigned, TaskState::Failed),
            (TaskState::Running, TaskState::Ready),
            (TaskState::Running, TaskState::Cancelled),
            (TaskState::Failed, TaskState::Cancelled),
            (TaskState::Pending, TaskState::Cancelled),
        ] {
            assert!(check_transition(from, to, "t").is_ok(), "{from:?}->{to:?}");
        }
    }

    #[test]
    fn illegal_transitions_rejected() {
        for (from, to) in [
            (TaskState::Pending, TaskState::Running),
            (TaskState::Pending, TaskState::Completed),
            (TaskState::Ready, TaskState::Running),
            (TaskState::Completed, TaskState::Running),
            (TaskState::Running, TaskState::Assigned),
            (TaskState::Cancelled, TaskState::Ready),
            (TaskState::Blocked, TaskState::Completed),
        ] {
            assert!(check_transition(from, to, "t").is_err(), "{from:?}->{to:?}");
        }
    }

    #[test]
    fn terminal_flags() {
        assert!(TaskState::Completed.is_terminal());
        assert!(TaskState::Cancelled.is_terminal());
        assert!(!TaskState::Failed.is_terminal());
        assert!(WorkflowPhase::Completed.is_terminal());
        assert!(!WorkflowPhase::Delivery.is_terminal());
    }

    #[test]
    fn phase_paths() {
        for (from, to) in [
            (WorkflowPhase::Planning, WorkflowPhase::Execution),
            (WorkflowPhase::Execution, WorkflowPhase::Delivery),
            (WorkflowPhase::Delivery, WorkflowPhase::Execution),
            (WorkflowPhase::Delivery, WorkflowPhase::Completed),
            (WorkflowPhase::Execution, WorkflowPhase::Failed),
            (WorkflowPhase::Delivery, WorkflowPhase::Failed),
            (WorkflowPhase::Execution, WorkflowPhase::Cancelled),
        ] {
            assert!(check_phase(from, to).is_ok(), "{from:?}->{to:?}");
        }
        for (from, to) in [
            (WorkflowPhase::Planning, WorkflowPhase::Completed),
            (WorkflowPhase::Completed, WorkflowPhase::Execution),
            (WorkflowPhase::Failed, WorkflowPhase::Execution),
            (WorkflowPhase::Cancelled, WorkflowPhase::Delivery),
        ] {
            assert!(check_phase(from, to).is_err(), "{from:?}->{to:?}");
        }
    }
}
