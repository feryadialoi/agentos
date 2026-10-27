//! Dependency-aware scheduling pure-functions (§3B): what is ready,
//! what runs in which wave, capacity enforcement, and start-failure
//! retries. Pure ⇒ fully testable offline; the engine applies the
//! decisions through durable transitions.

use crate::error::WorkflowError;
use crate::state::TaskState;
use crate::store::TaskRecord;

/// Concurrency + retry limits the scheduler respects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SchedulerLimits {
    /// Tasks running simultaneously across the team.
    pub max_concurrent: usize,
    /// Assignment-failure retries before a task is handed back to
    /// supervision (bounded, deterministic).
    pub max_assignment_retries: u32,
}

impl Default for SchedulerLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            max_assignment_retries: 3,
        }
    }
}

impl From<crate::spec::WorkflowConfig> for SchedulerLimits {
    fn from(config: crate::spec::WorkflowConfig) -> Self {
        Self {
            max_concurrent: config.max_concurrent,
            max_assignment_retries: 3,
        }
    }
}

#[derive(Debug, Default)]
pub struct Scheduler;

impl Scheduler {
    /// Task ids whose deps are (a) all terminal-success, (b) none
    /// terminal-failure (blocked-by-scheduling, not ready), plus the
    /// reverse classification. Deterministic order (task record order).
    pub fn wave(&self, tasks: &[TaskRecord]) -> (Vec<String>, Vec<(String, String)>) {
        let mut ready = Vec::new();
        let mut blocked_by: Vec<(String, String)> = Vec::new();
        one_pass(tasks, &mut |task, dep_states, has_failed_dep| {
            if !matches!(task.state, TaskState::Pending) {
                return;
            }
            if has_failed_dep {
                // Leave pending; policy handles the failure path.
                return;
            }
            if dep_states
                .iter()
                .copied()
                .all(|d| d == TaskState::Completed)
            {
                ready.push(task.def.id.clone());
            } else {
                for (dep, state) in task.deps().iter().zip(dep_states.iter()) {
                    if matches!(
                        state,
                        TaskState::Completed | TaskState::Failed | TaskState::Cancelled
                    ) {
                        continue;
                    }
                    blocked_by.push((task.def.id.clone(), dep.clone()));
                }
            }
        });
        (ready, blocked_by)
    }

    /// Tasks to dispatch now: Ready, unassigned, within concurrency and
    /// assignment-retry limits. Deterministic order.
    pub fn dispatchable(
        &self,
        tasks: &[TaskRecord],
        in_flight: usize,
        limits: SchedulerLimits,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for task in tasks {
            if in_flight + out.len() >= limits.max_concurrent {
                break;
            }
            if task.state == TaskState::Ready
                && task.attempts.saturating_sub(1) <= limits.max_assignment_retries
            {
                out.push(task.def.id.clone());
            }
        }
        out
    }
}

fn one_pass(tasks: &[TaskRecord], visit: &mut dyn FnMut(&TaskRecord, Vec<TaskState>, bool)) {
    let states: std::collections::HashMap<&str, TaskState> =
        tasks.iter().map(|t| (t.def.id.as_str(), t.state)).collect();
    for task in tasks {
        let dep_states: Vec<TaskState> = task
            .deps()
            .iter()
            .map(|dep| {
                states
                    .get(dep.as_str())
                    .copied()
                    .unwrap_or(TaskState::Pending)
            })
            .collect();
        let has_failed_dep = dep_states
            .iter()
            .any(|s| matches!(s, TaskState::Failed | TaskState::Cancelled));
        visit(task, dep_states, has_failed_dep);
    }
}

/// Validates the scheduler's inputs haven't drifted from the state
/// machine (defensive; the engine's transitions already checked).
pub fn assert_schedulable(task: &TaskRecord) -> Result<(), WorkflowError> {
    match task.state {
        TaskState::Ready => Ok(()),
        other => Err(WorkflowError::StateTransition {
            task: task.def.id.clone(),
            from: other,
            to: TaskState::Assigned,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan::TaskDef;

    fn task(id: &str, state: TaskState, deps: &[&str]) -> TaskRecord {
        let mut record = TaskRecord::new(
            TaskDef {
                id: id.into(),
                title: "T".into(),
                description: "d".into(),
                acceptance_criteria: vec!["works".into()],
                deps: deps.iter().map(|d| (*d).to_owned()).collect(),
                role: "developer".into(),
                extra: Default::default(),
            },
            crate::now_ms(),
        );
        record.state = state;
        record
    }

    #[test]
    fn empty_plan_is_ready_when_no_tasks() {
        let scheduler = Scheduler;
        let (ready, blocked_by) = scheduler.wave(&[]);
        assert!(ready.is_empty() && blocked_by.is_empty());
    }

    #[test]
    fn independent_tasks_ready_together() {
        let scheduler = Scheduler;
        let tasks = vec![
            task("a", TaskState::Pending, &[]),
            task("b", TaskState::Pending, &[]),
        ];
        let (ready, _) = scheduler.wave(&tasks);
        assert_eq!(ready, vec!["a", "b"]);
    }

    #[test]
    fn dependency_then_parallel_wave_and_failure_blocks() {
        let scheduler = Scheduler;
        let tasks = vec![
            task("root", TaskState::Completed, &[]),
            task("a", TaskState::Pending, &["root"]),
            task("b", TaskState::Pending, &["root"]),
            task("c", TaskState::Pending, &["a", "b"]),
        ];
        let (ready, blocked_by) = scheduler.wave(&tasks);
        assert_eq!(ready, vec!["a", "b"], "parallel second wave");
        assert!(blocked_by.iter().any(|(t, d)| t == "c" && d == "a"));

        // root fails: 'a' and 'b' never become ready, 'c' blocked.
        let tasks = vec![
            task("root", TaskState::Failed, &[]),
            task("a", TaskState::Pending, &["root"]),
        ];
        let (ready, _) = scheduler.wave(&tasks);
        assert!(ready.is_empty());
    }

    #[test]
    fn dispatch_cap_and_retry_bounds() {
        let scheduler = Scheduler;
        let mut tasks: Vec<TaskRecord> = (0..6)
            .map(|i| task(&format!("t{i}"), TaskState::Ready, &[]))
            .collect();
        // t0 already used all assignment retries: excluded.
        tasks[0].attempts = 10; // beyond 3+1
        let dispatch = scheduler.dispatchable(
            &tasks,
            0,
            SchedulerLimits {
                max_concurrent: 3,
                max_assignment_retries: 3,
            },
        );
        assert_eq!(
            dispatch,
            vec!["t1", "t2", "t3"],
            "cap honors concurrency and bounce exhausted retries: {dispatch:?}"
        );

        // In-flight outstanding counts against the cap.
        let tasks: Vec<TaskRecord> = (0..4)
            .map(|i| task(&format!("t{i}"), TaskState::Ready, &[]))
            .collect();
        let dispatch = scheduler.dispatchable(
            &tasks,
            2,
            SchedulerLimits {
                max_concurrent: 3,
                max_assignment_retries: 3,
            },
        );
        assert_eq!(dispatch, vec!["t0"]);
    }

    #[test]
    fn assert_schedulable_matches_ready() {
        let ready = task("t", TaskState::Ready, &[]);
        assert!(assert_schedulable(&ready).is_ok());
        let running = task("t", TaskState::Running, &[]);
        assert!(assert_schedulable(&running).is_err());
    }
}
