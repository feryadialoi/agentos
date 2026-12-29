//! AgentOS evaluation, benchmarking and quality-gate engine (v0.6).
//!
//! Execute versioned scenarios against AgentOS agents in isolated
//! workspaces, grade through explicit criteria, measure a quality
//! vector (never one opaque score), persist evidence as inspectable
//! artifacts, and resolve regression gates against explicitly
//! promoted baselines.
//!
//! Decision records: ADR 0018–0025 (Jev-assessed).

mod comparison;
mod error;
mod grader;
mod metrics;
mod report;
mod runner;
mod scenario;
pub mod scenario_api {
    pub use crate::scenario::*;
}
mod storage;
mod trace;
#[cfg(unix)]
pub mod versus;

pub use comparison::{GateState, RegressionPolicy, ScenarioComparison, compare_runs};
pub use error::EvalError;
pub use grader::{Authority, Grade, GradeStatus, GradingContext, GradingResult};
pub use metrics::{
    AggregateStats, PriceTable, QualityVector, Reliability, RunFacts, Safety, TaskSuccess,
    ToolEfficiency, TrialMetrics, aggregate, build_quality_vector, wilson_interval,
};
pub use report::{EvaluationReport, RegressionBlock, ReleaseGate, build_report, render_markdown};
pub use runner::{
    AgentAdapter, AgentRuntimeAdapter, MockScript, RunBudget, RunBudgetState, RunContext,
    RunOutcome, ScenarioRunData, ScenarioRunner, SharedBudget, TrialRecord, TrialWorkspace,
};
pub use scenario::{
    AgentSpec, EnvironmentSpec, FixtureSpec, GraderSpec, HistoryTurnSpec, LoadedScenario,
    MockTurnSpec, SCHEMA_VERSION, ScenarioCategory, ScenarioManifest, ScenarioRegistry, SuiteSpec,
    TaskSpec,
};
pub use storage::{
    LoadedRun, RunManifest, ScenarioRecord, baseline_pointer, load_baseline, load_run, persist_run,
    promote_baseline,
};
pub use trace::{TraceCollector, TraceEvent, TraceKind};

/// Unix milliseconds (exposed for run manifests and CLI logs).
pub use trace::now_ms as coarse_now_ms;
