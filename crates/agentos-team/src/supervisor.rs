//! Deterministic supervision (ADR 0034): explicit policies evaluated
//! over observable task state — no model calls. Every action carries
//! its policy name; rework is bounded by the policy's round/type
//! budgets; anything a policy cannot resolve escalates to a human
//! approval checkpoint or parks as Blocked pending intervention.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::state::TaskState;
use crate::store::TaskRecord;

/// Declared supervision policy (engine-neutral; from the team config or
/// a hand-built harness).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct SupervisionPolicy {
    /// Rework rounds granted per task (attempt count beyond the first
    /// execution); a task that exceeds it becomes terminal-failure.
    pub rework_rounds: u32,
    /// Workflow-wide cap: total rework rescues across all tasks.
    pub max_rework_tasks: u32,
    /// Running tasks with no recorded activity for this long are stalled.
    pub stall_timeout: Option<Duration>,
    /// Hard deadline for one task execution.
    pub task_deadline: Option<Duration>,
}

impl Default for SupervisionPolicy {
    fn default() -> Self {
        Self {
            rework_rounds: 1,
            max_rework_tasks: 8,
            stall_timeout: None,
            task_deadline: None,
        }
    }
}

/// One supervision decision over observable state.
#[derive(Debug, Clone, PartialEq)]
pub enum SupervisorAction {
    /// A task is stalled: park it Blocked for requeue/units.
    MarkStalled { task_id: String, idle_for: Duration },
    /// Requeue a blocked/failed task under the bounded rework budget.
    ScheduleRework {
        task_id: String,
        round: u32,
        reason: String,
    },
    /// Budget exhausted for a task (or rework pool): terminal failure.
    FailTask { task_id: String, reason: String },
    /// Request human intervention: the task parks while an approval
    /// record is opened for the operator.
    Escalate { task_id: String, reason: String },
    /// Whole-workflow budget exhausted: cancel.
    CancelWorkflow { reason: String },
}

impl SupervisorAction {
    /// Stable policy label for the audit trail.
    pub fn policy_name(&self) -> &'static str {
        match self {
            SupervisorAction::MarkStalled { .. } => "stall_timeout",
            SupervisorAction::ScheduleRework { .. } => "bounded_rework",
            SupervisorAction::FailTask { reason, .. } if reason.contains("deadline") => {
                "task_deadline"
            }
            SupervisorAction::FailTask { .. } => "rework_budget_exhausted",
            SupervisorAction::Escalate { .. } => "escalate_to_human",
            SupervisorAction::CancelWorkflow { .. } => "workflow_budget_cancel",
        }
    }
}

/// The policy evaluator. Stateless over inputs; the engine applies the
/// returned actions through durable transitions.
#[derive(Debug, Clone, PartialEq)]
pub struct Supervisor {
    pub policy: SupervisionPolicy,
    /// Total rework rescues granted so far (workflow-wide).
    pub rework_granted: u32,
}

impl Supervisor {
    pub fn new(policy: SupervisionPolicy) -> Self {
        Self {
            policy,
            rework_granted: 0,
        }
    }

    /// Evaluates recoverable failures and blocked tasks against the
    /// rework budget (deterministic order = task id).
    pub fn rework_decisions(&self, tasks: &[TaskRecord]) -> Vec<SupervisorAction> {
        let mut actions = Vec::new();
        for task in tasks {
            let within_rounds = task.rework_rounds < self.policy.rework_rounds;
            let within_totals = self.rework_granted < self.policy.max_rework_tasks;
            match task.state {
                TaskState::Blocked | TaskState::Failed => {
                    if within_rounds && within_totals {
                        actions.push(SupervisorAction::ScheduleRework {
                            task_id: task.def.id.clone(),
                            round: task.rework_rounds + 1,
                            reason: format!("bounded rework after state {:?}", task.state),
                        });
                    } else {
                        actions.push(SupervisorAction::Escalate {
                            task_id: task.def.id.clone(),
                            reason: format!(
                                "rework budget exhausted (rounds {}/{}, pool {}/{})",
                                task.rework_rounds,
                                self.policy.rework_rounds,
                                self.rework_granted,
                                self.policy.max_rework_tasks
                            ),
                        });
                    }
                }
                _ => {}
            }
        }
        actions
    }

    /// Stall + deadline sweep over running tasks (needs current time;
    /// tests inject clocks).
    pub fn running_decisions(&self, tasks: &[TaskRecord], now_ms: u64) -> Vec<SupervisorAction> {
        let mut actions = Vec::new();
        for task in tasks {
            if task.state != TaskState::Running {
                continue;
            }
            let since = task
                .started_at_ms
                .map(|started| now_ms.saturating_sub(started));
            if let (Some(deadline), Some(since)) = (self.policy.task_deadline, since) {
                if since >= deadline.as_secs() * 1000 {
                    actions.push(SupervisorAction::FailTask {
                        task_id: task.def.id.clone(),
                        reason: format!(
                            "deadline exceeded after {since}ms (limit {}ms)",
                            deadline.as_secs() * 1000
                        ),
                    });
                    continue;
                }
            }
            let idle_for = now_ms.saturating_sub(task.last_activity_ms);
            if let Some(stall) = self.policy.stall_timeout {
                if idle_for >= stall.as_secs() * 1000 {
                    actions.push(SupervisorAction::MarkStalled {
                        task_id: task.def.id.clone(),
                        idle_for: Duration::from_millis(idle_for),
                    });
                }
            }
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::TaskDef;

    fn task(id: &str) -> TaskRecord {
        TaskRecord::new(
            TaskDef {
                id: id.into(),
                title: "T".into(),
                description: "d".into(),
                acceptance_criteria: vec!["works".into()],
                deps: vec![],
                role: "developer".into(),
                extra: Default::default(),
            },
            crate::now_ms(),
        )
    }

    #[test]
    fn failing_task_gets_bounded_rework_then_escalation() {
        let mut t = task("t1");
        t.state = TaskState::Failed;
        let supervisor = Supervisor::new(SupervisionPolicy {
            rework_rounds: 2,
            ..Default::default()
        });
        let actions = supervisor.rework_decisions(&[t.clone()]);
        assert!(
            matches!(&actions[..], [SupervisorAction::ScheduleRework { task_id, round: 1, .. }] if task_id == "t1"),
            "first failure grants rework round 1: {actions:?}"
        );
        // Rounds used up → escalate, never loop.
        let mut spent = t;
        spent.rework_rounds = 2;
        let actions = Supervisor::new(SupervisionPolicy {
            rework_rounds: 2,
            ..Default::default()
        })
        .rework_decisions(&[spent]);
        assert!(matches!(
            actions.as_slice(),
            [SupervisorAction::Escalate { .. }]
        ));
    }

    #[test]
    fn rework_pool_budget_blocks_more_rescues() {
        let mut t = task("t1");
        t.state = TaskState::Blocked;
        let mut supervisor = Supervisor::new(SupervisionPolicy {
            rework_rounds: 3,
            max_rework_tasks: 2,
            ..Default::default()
        });
        supervisor.rework_granted = 2;
        let actions = supervisor.rework_decisions(&[t]);
        assert!(matches!(
            actions.as_slice(),
            [SupervisorAction::Escalate { .. }]
        ));
    }

    #[test]
    fn stall_detection_uses_activity_clock() {
        let mut t = task("t1");
        t.state = TaskState::Running;
        t.started_at_ms = Some(0);
        t.last_activity_ms = 0;
        let supervisor = Supervisor::new(SupervisionPolicy {
            stall_timeout: Some(Duration::from_millis(1000)),
            task_deadline: Some(Duration::from_millis(10_000)),
            ..Default::default()
        });
        let actions = supervisor.running_decisions(&[t.clone()], 500);
        assert!(actions.is_empty(), "not stalled at 500ms of 1000ms");
        let actions = supervisor.running_decisions(&[t], 1500);
        assert!(matches!(
            actions.as_slice(),
            [SupervisorAction::MarkStalled { idle_for, .. }] if *idle_for >= Duration::from_millis(1500)
        ));
    }

    #[test]
    fn deadline_exceeds_before_stall() {
        let mut t = task("t1");
        t.state = TaskState::Running;
        t.started_at_ms = Some(0);
        t.last_activity_ms = 0;
        let supervisor = Supervisor::new(SupervisionPolicy {
            stall_timeout: Some(Duration::from_millis(1000)),
            task_deadline: Some(Duration::from_millis(5000)),
            ..Default::default()
        });
        let actions = supervisor.running_decisions(&[t], 6_000);
        assert!(matches!(
            actions.as_slice(),
            [SupervisorAction::FailTask { reason, .. }] if reason.contains("deadline")
        ));
    }

    #[test]
    fn policy_names_are_stable_for_audit() {
        assert_eq!(
            SupervisorAction::MarkStalled {
                task_id: "t".into(),
                idle_for: Duration::from_secs(1)
            }
            .policy_name(),
            "stall_timeout"
        );
        assert_eq!(
            SupervisorAction::FailTask {
                task_id: "t".into(),
                reason: "deadline exceeded".into()
            }
            .policy_name(),
            "task_deadline"
        );
        assert_eq!(
            SupervisorAction::Escalate {
                task_id: "t".into(),
                reason: "x".into()
            }
            .policy_name(),
            "escalate_to_human"
        );
    }
}
