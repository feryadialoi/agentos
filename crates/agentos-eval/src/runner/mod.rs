//! Evaluation execution: adapters, isolation, budget, lifecycle.

pub(crate) mod agent;
pub(crate) mod budget;
pub(crate) mod isolation;
pub(crate) mod lifecycle;

pub use agent::{AgentAdapter, AgentRuntimeAdapter, MockScript, RunContext, RunOutcome};
pub use budget::{RunBudget, RunBudgetState, SharedBudget};
pub use isolation::TrialWorkspace;
pub(crate) use isolation::copy_dir;
pub use lifecycle::{ScenarioRunData, ScenarioRunner, TrialRecord};
