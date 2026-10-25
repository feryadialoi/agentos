//! Workflow plans: task decomposition with explicit acceptance criteria,
//! validated deterministically before execution (§3B). The planner role
//! agent *drafts* a plan as JSON; validation below is pure code — no
//! model call — so invalid plans are rejected before any agent runs.

use serde::{Deserialize, Serialize};

use crate::error::WorkflowError;
use crate::spec::{ExtraFields, TeamConfig};

/// One structured plan issue with a JSON path, for form UIs that map
/// server validation onto visible fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanIssue {
    /// JSON path into the plan (e.g. `tasks[1].deps[0]`).
    pub path: String,
    /// Stable machine code (`goal_required`, `unknown_role`, ...).
    pub code: String,
    /// Human-readable corrective message.
    pub message: String,
}

/// One planned task. `role` binds it to a registered agent; execution and
/// isolation are resolved by name at schedule time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDef {
    /// Plan-unique id (`"t1"`, `"t2"`, ... by convention).
    pub id: String,
    /// Human-oriented title propagated in prompts and events.
    pub title: String,
    /// Full instruction handed to the executing agent.
    pub description: String,
    /// Explicit acceptance criteria (review evidence for the final
    /// verification gate).
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    /// Ids of tasks that must be terminal-success first.
    #[serde(default)]
    pub deps: Vec<String>,
    /// Role of the executing agent (registered in the team config).
    pub role: String,
    /// Unknown/advanced fields, preserved verbatim (v0.12).
    #[serde(flatten, default, skip_serializing_if = "ExtraFields::is_empty")]
    pub extra: ExtraFields,
}

/// The plan: a goal plus a dependency DAG of tasks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkflowPlan {
    /// Goal the whole workflow serves.
    pub goal: String,
    /// Planned tasks.
    pub tasks: Vec<TaskDef>,
}

impl WorkflowPlan {
    /// Parses a plan from JSONC (the planner's output format).
    pub fn parse(source: &str) -> Result<Self, WorkflowError> {
        let plan: Self = json5::from_str(source)
            .map_err(|e| WorkflowError::Plan(format!("parse error: {e}")))?;
        Ok(plan)
    }

    /// Structural validation against a team config: unique ids, existing
    /// deps, acyclicity, registered roles, non-empty goal. Returns the
    /// topological order on success (scheduler's execution order basis).
    pub fn validate(&self, team: &TeamConfig) -> Result<Vec<String>, WorkflowError> {
        let mut issues = self.validate_issues(team);
        let order = match self.topological_order() {
            Ok(order) => order,
            Err(cycle) => {
                issues.push(PlanIssue {
                    path: "tasks".into(),
                    code: "dependency_cycle".into(),
                    message: cycle,
                });
                Vec::new()
            }
        };
        if let Some(issue) = issues.first() {
            return Err(WorkflowError::Plan(issue.message.clone()));
        }
        Ok(order)
    }

    /// Collects **every** structural issue with its JSON path (form UIs
    /// map these onto visible fields). Cycles are reported by
    /// [`Self::validate`] (they need the whole graph, this walks fields).
    pub fn validate_issues(&self, team: &TeamConfig) -> Vec<PlanIssue> {
        let mut issues = Vec::new();
        if self.goal.trim().is_empty() {
            issues.push(PlanIssue {
                path: "goal".into(),
                code: "goal_required".into(),
                message: "Describe what this workflow should accomplish.".into(),
            });
        }
        if self.tasks.is_empty() {
            issues.push(PlanIssue {
                path: "tasks".into(),
                code: "tasks_required".into(),
                message: "Add at least one task to the plan.".into(),
            });
        }

        let mut seen = std::collections::HashSet::new();
        for (index, task) in self.tasks.iter().enumerate() {
            let base = format!("tasks[{index}]");
            if task.id.trim().is_empty() {
                issues.push(PlanIssue {
                    path: format!("{base}.id"),
                    code: "task_id_required".into(),
                    message: "Every task needs an identifier.".into(),
                });
            } else if !seen.insert(task.id.clone()) {
                issues.push(PlanIssue {
                    path: format!("{base}.id"),
                    code: "duplicate_task_id".into(),
                    message: format!("Another task is already ided {:?}.", task.id),
                });
            }
            if team.agent_for_role(&task.role).is_none() {
                issues.push(PlanIssue {
                    path: format!("{base}.role"),
                    code: "unknown_role".into(),
                    message: format!(
                        "No team member works as {:?}; assign a registered role.",
                        task.role
                    ),
                });
            }
            if task.acceptance_criteria.is_empty() {
                issues.push(PlanIssue {
                    path: format!("{base}.acceptanceCriteria"),
                    code: "acceptance_required".into(),
                    message: format!("State how task {:?} is verified.", task.id),
                });
            }
        }

        let ids: std::collections::HashSet<&str> =
            self.tasks.iter().map(|t| t.id.as_str()).collect();
        for (index, task) in self.tasks.iter().enumerate() {
            for (dep_index, dep) in task.deps.iter().enumerate() {
                if !ids.contains(dep.as_str()) {
                    issues.push(PlanIssue {
                        path: format!("tasks[{index}].deps[{dep_index}]"),
                        code: "unknown_dep".into(),
                        message: format!("Task {:?} depends on unknown task {:?}.", task.id, dep),
                    });
                } else if dep == &task.id {
                    issues.push(PlanIssue {
                        path: format!("tasks[{index}].deps[{dep_index}]"),
                        code: "self_dep".into(),
                        message: format!("Task {:?} cannot depend on itself.", task.id),
                    });
                }
            }
        }
        issues
    }

    /// Kahn's algorithm; cyclic dependency surfaces as a plan error.
    pub fn topological_order(&self) -> Result<Vec<String>, String> {
        let mut incoming: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let mut dependents: std::collections::HashMap<&str, Vec<&str>> =
            std::collections::HashMap::new();
        for task in &self.tasks {
            incoming.insert(task.id.as_str(), task.deps.len());
            for dep in &task.deps {
                dependents
                    .entry(dep.as_str())
                    .or_default()
                    .push(task.id.as_str());
            }
        }
        let mut queue: std::collections::VecDeque<&str> = self
            .tasks
            .iter()
            .filter(|t| incoming[t.id.as_str()] == 0)
            .map(|t| t.id.as_str())
            .collect();
        let mut order = Vec::with_capacity(self.tasks.len());
        while let Some(id) = queue.pop_front() {
            order.push(id.to_owned());
            if let Some(children) = dependents.get(id) {
                for child in children {
                    let entry = incoming.get_mut(*child).expect("dep declared");
                    *entry -= 1;
                    if *entry == 0 {
                        queue.push_back(child);
                    }
                }
            }
        }
        if order.len() != self.tasks.len() {
            return Err("dependency cycle detected in plan".into());
        }
        Ok(order)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn team() -> TeamConfig {
        TeamConfig::parse(
            r#"{
          "name": "t",
          "agents": [
            {"name": "arch", "role": "architect"},
            {"name": "dev", "role": "developer"},
            {"name": "rev", "role": "reviewer"}
          ],
        }"#,
        )
        .expect("team")
    }

    #[test]
    fn valid_plan_returns_topological_order() {
        let plan = WorkflowPlan::parse(
            r#"{
          "goal": "add the export feature",
          "tasks": [
            {"id":"t1","title":"design","description":"d","role":"architect","acceptanceCriteria":["doc written"]},
            {"id":"t2","title":"impl","description":"d","role":"developer","deps":["t1"],"acceptanceCriteria":["code committed"]},
            {"id":"t3","title":"impl-b","description":"d","role":"developer","deps":["t1"],"acceptanceCriteria":["code committed"]},
            {"id":"t4","title":"review","description":"d","role":"reviewer","deps":["t2","t3"],"acceptanceCriteria":["approved"]}
          ],
        }"#,
        )
        .expect("plan");
        let order = plan.validate(&team()).expect("valid");
        assert_eq!(order, vec!["t1", "t2", "t3", "t4"]);
    }

    #[test]
    fn rejects_cycles() {
        let plan = WorkflowPlan::parse(
            r#"{
          "goal": "g",
          "tasks": [
            {"id":"a","title":"A","description":"d","role":"developer","deps":["b"],"acceptanceCriteria":["x"]},
            {"id":"b","title":"B","description":"d","role":"developer","deps":["a"],"acceptanceCriteria":["x"]}
          ],
        }"#,
        )
        .expect("plan");
        let err = plan.validate(&team()).expect_err("cycle");
        assert!(err.to_string().contains("cycle"));
    }

    #[test]
    fn rejects_unknown_role_and_dep() {
        for source in [
            r#"{"goal":"g","tasks":[{"id":"a","title":"A","description":"d","role":"ghost","acceptanceCriteria":["x"]}]}"#,
            r#"{"goal":"g","tasks":[{"id":"a","title":"A","description":"d","role":"developer","deps":["zz"],"acceptanceCriteria":["x"]}]}"#,
            r#"{"goal":"g","tasks":[{"id":"a","title":"A","description":"d","role":"developer","acceptanceCriteria":[]}]}"#,
            r#"{"goal":"  ","tasks":[{"id":"a","title":"A","description":"d","role":"developer","acceptanceCriteria":["x"]}]}"#,
        ] {
            let plan = WorkflowPlan::parse(source).expect("parse");
            assert!(plan.validate(&team()).is_err(), "{source}");
        }
    }
}
