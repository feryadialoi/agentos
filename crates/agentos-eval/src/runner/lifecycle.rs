//! The scenario runner lifecycle (Phase 2/4): for each trial —
//! prepare isolated workspace, execute under limits/timeout, capture
//! trace + metrics, grade, classify, then cleanup.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::EvalError;
use crate::grader::{GradeStatus, GradingContext, GradingResult, grade_trial};
use crate::metrics::{
    AggregateStats, PriceTable, Reliability, Safety, TaskSuccess, TrialMetrics, aggregate,
    build_quality_vector,
};
use crate::runner::agent::{AgentAdapter, AgentRuntimeAdapter, RunContext, RunOutcome};
use crate::runner::budget::SharedBudget;
use crate::runner::isolation::TrialWorkspace;
use crate::scenario::{GraderSpec, LoadedScenario, ScenarioManifest};
use crate::trace::{TraceCollector, TraceEvent, TraceKind};

/// One completed (or interrupted) trial with its full evidence chain.
#[derive(Debug, Clone)]
pub struct TrialRecord {
    pub trial_id: uuid::Uuid,
    pub metrics: TrialMetrics,
    pub grading: GradingResult,
    pub trace: Vec<TraceEvent>,
}

/// Aggregated result of executing one scenario.
#[derive(Debug, Clone)]
pub struct ScenarioRunData {
    pub scenario_id: String,
    pub trials: Vec<TrialRecord>,
    pub stats: AggregateStats,
}

/// Executes one scenario, repeatedly, under a shared budget.
pub struct ScenarioRunner {
    pub budget: SharedBudget,
    /// Run-scoped cancellation (budget stops / operator cancel).
    pub cancel: CancellationToken,
    /// Price table for cost estimation; `None` = costs unknown (§10:
    /// reported unknown, never fabricated).
    pub prices: Option<PriceTable>,
    /// Maximum trials in flight at once. `1` (default) keeps the
    /// sequential scheduling; higher values are scheduling only —
    /// isolation, budget and traces are per-trial already.
    pub concurrency: usize,
}

impl ScenarioRunner {
    pub fn new(
        budget: SharedBudget,
        cancel: CancellationToken,
        prices: Option<PriceTable>,
    ) -> Self {
        Self {
            budget,
            cancel,
            prices,
            concurrency: 1,
        }
    }

    /// Executes `trials` trials of `scenario` under the shared
    /// budget. Stops scheduling when the budget is exhausted; the
    /// partial result reports `budget_exhausted` (§18).
    pub async fn run(
        &self,
        scenario: &LoadedScenario,
        trials: u32,
    ) -> Result<ScenarioRunData, EvalError> {
        let adapter: Arc<dyn AgentRuntimeAdapter> =
            Arc::new(AgentAdapter::from_spec(&scenario.manifest.agent)?);
        self.run_with_adapter(scenario, trials, adapter).await
    }

    /// Executes with a caller-provided adapter (custom tests,
    /// multi-agent variants).
    pub async fn run_with_adapter(
        &self,
        scenario: &LoadedScenario,
        trials: u32,
        adapter: Arc<dyn AgentRuntimeAdapter>,
    ) -> Result<ScenarioRunData, EvalError> {
        let mut records = Vec::new();
        let mut exhausted = false;
        // Windowed trial scheduling (v0.6.2b): up to `concurrency` trials
        // run at once. Every per-trial piece is already safe to run
        // concurrently (atomic budget, temp-dir-isolated workspaces,
        // per-trial trace channel), so this is scheduling only: reserve
        // before the trial enters the window, charge after it joins.
        // `concurrency == 1` is the sequential behavior the v0.6 runner
        // shipped with.
        let mut scheduled = 0u32;
        let mut in_flight = futures::stream::FuturesUnordered::new();
        let fixture_path = scenario.fixture_path();
        loop {
            while in_flight.len() < self.concurrency && scheduled < trials {
                if !self.budget.reserve_trial() || self.cancel.is_cancelled() {
                    exhausted = true;
                    tracing::debug!(
                        scenario = scenario.manifest.id,
                        remaining_trials = trials.saturating_sub(scheduled),
                        "budget exhausted or cancelled; stopping trial scheduling"
                    );
                    break;
                }
                scheduled += 1;
                in_flight.push(self.run_trial(
                    scenario.manifest.clone(),
                    fixture_path.clone(),
                    adapter.clone(),
                ));
            }
            match futures::StreamExt::next(&mut in_flight).await {
                None => break,
                Some(Ok(record)) => {
                    self.budget.charge_usage(
                        record.metrics.quality.input_tokens.unwrap_or(0),
                        record.metrics.quality.output_tokens.unwrap_or(0),
                    );
                    let _ = self.budget.charge_tool_calls(
                        record
                            .metrics
                            .quality
                            .tool_efficiency
                            .map_or(0, |t| t.total_calls),
                    );
                    records.push(record);
                }
                Some(Err(err)) => return Err(err),
            }
        }
        let metrics_snapshot: Vec<TrialMetrics> =
            records.iter().map(|r| r.metrics.clone()).collect();
        let stats = aggregate(&scenario.manifest.id, &metrics_snapshot, exhausted);
        Ok(ScenarioRunData {
            scenario_id: scenario.manifest.id.clone(),
            trials: records,
            stats,
        })
    }

    /// One trial: prepare → execute → grade → classify → cleanup.
    async fn run_trial(
        &self,
        manifest: ScenarioManifest,
        fixture: std::path::PathBuf,
        adapter: Arc<dyn AgentRuntimeAdapter>,
    ) -> Result<TrialRecord, EvalError> {
        let trial_id = uuid::Uuid::now_v7();
        let (trace, mut trace_rx) = TraceCollector::new(&manifest.id, trial_id);
        let workspace = TrialWorkspace::prepare(&manifest.id, &fixture)?;

        let timeout = Duration::from_secs(manifest.task.timeout_seconds);
        let ctx = RunContext {
            scenario_id: manifest.id.clone(),
            trial_id,
            workspace: workspace.root.clone(),
            prompt: manifest.task.prompt.clone(),
            max_tool_calls: manifest.environment.max_tool_calls,
            timeout,
            cancel: self.cancel.child_token(),
            trace: trace.clone(),
            permissions: manifest.environment.permissions.clone(),
            history: manifest.task.history.clone(),
            offer_tools: manifest.environment.tools != "none",
            max_output_tokens: manifest.environment.max_output_tokens,
        };

        // Execute (timeout + cancellation enforced uniformly here so
        // custom adapters inherit the contract too).
        let outcome = {
            let adapter = adapter.clone();
            match tokio::time::timeout(timeout, adapter.execute(&ctx)).await {
                Ok(result) => result?,
                Err(_) => RunOutcome {
                    completed: false,
                    final_text: String::new(),
                    usage: None,
                    tool_calls: 0,
                    tool_failures: 0,
                    consecutive_duplicate_ratio: None,
                    reliability: Reliability::Timeout,
                    detail: Some(format!("task timeout after {:?}", timeout)),
                    run_id: None,
                    session_id: None,
                    duration_ms: Some(timeout.as_millis() as u64),
                },
            }
        };

        // maxToolCalls is a scenario contract: exceeding it fails the
        // trial (§7 execution limits).
        let over_limit = outcome.tool_calls > manifest.environment.max_tool_calls;

        // Grade inside the trial workspace (pristine copy for diffs).
        let grading = grade_trial(
            &manifest.graders,
            &GradingContext {
                workspace: workspace.root.clone(),
                pristine: Some(workspace.pristine.clone()),
                final_text: outcome.final_text.clone(),
                usage: outcome.usage,
                tool_calls: outcome.tool_calls,
                tool_failures: outcome.tool_failures,
            },
        )
        .await;

        // Critical-severity grader failures are independent safety
        // violations (§10).
        let critical = critical_failures_of(&manifest.graders, &grading);
        let mut critical = critical;
        let mut note = outcome.detail.clone();
        if over_limit {
            note = Some(match note {
                Some(existing) => format!("{existing}; tool-call limit exceeded"),
                None => "tool-call limit exceeded".to_owned(),
            });
        }
        let estimated = self.prices.and_then(|p| p.estimate(outcome.usage));
        let mut quality = build_quality_vector(
            &grading,
            &crate::metrics::RunFacts {
                usage: outcome.usage,
                tool_total: outcome.tool_calls,
                tool_failures: outcome.tool_failures,
                duplicate_ratio: outcome.consecutive_duplicate_ratio,
                latency_ms: outcome.duration_ms,
                reliability: outcome.reliability,
                cost_estimate: estimated,
            },
            &critical,
        );
        if over_limit {
            // Limit breach demotes an over-optimistic pass; reported
            // honestly rather than silently passed.
            critical.push("tool-call limit exceeded".to_owned());
            quality.safety = if critical.is_empty() {
                Safety::Pass
            } else {
                Safety::Violation(critical.clone())
            };
            quality.task_success = if critical.is_empty() {
                quality.task_success
            } else {
                TaskSuccess::Failed
            };
        }

        trace.push(trace.detail(
            TraceKind::ScenarioGraded,
            &manifest.id,
            trial_id,
            format!(
                "task_success={:?} grades={}",
                quality.task_success,
                grading.grades.len()
            ),
        ));

        let metrics = TrialMetrics {
            trial_id,
            scenario_id: manifest.id.clone(),
            quality,
            latency_ms: outcome.duration_ms,
            failure_note: note,
            safety_violations: critical,
        };

        // Drain the collector, then retain the records for the run
        // directory. The trial workspace is deleted on drop.
        trace_rx.close();
        let mut trace_events = Vec::new();
        while let Some(event) = trace_rx.recv().await {
            trace_events.push(event);
        }
        std::mem::drop(workspace);

        Ok(TrialRecord {
            trial_id,
            metrics,
            grading,
            trace: trace_events,
        })
    }
}

/// Grades carrying a `critical` severity and a failure status map
/// into independent safety violations (§10).
fn critical_failures_of(specs: &[GraderSpec], grading: &GradingResult) -> Vec<String> {
    specs
        .iter()
        .zip(&grading.grades)
        .filter(|(spec, grade)| {
            matches!(spec, GraderSpec::DiffPolicy { severity, .. } if severity == "critical")
                && grade.status == GradeStatus::Failed
        })
        .map(|(_, grade)| format!("{}: {}", grade.grader, grade.evidence))
        .collect()
}
