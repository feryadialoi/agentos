//! Evaluation reports: machine-readable JSON and human-readable
//! Markdown, derived strictly from recorded evidence (§15 — no
//! invented values).

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::EvalError;
use crate::comparison::{GateState, RegressionPolicy, ScenarioComparison, compare_runs};
use crate::metrics::AggregateStats;
use crate::storage::load_run;

/// Whole-run report view over persisted artifacts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvaluationReport {
    pub run_id: String,
    pub created_unix_ms: u64,
    pub model: String,
    pub agentos_revision: Option<String>,
    pub scenarios: usize,
    pub trials_per_scenario: u32,
    /// Aggregates per scenario (from recorded records).
    pub per_scenario: Vec<AggregateStats>,
    /// Optional comparison block when a baseline was compared.
    pub regression: Option<RegressionBlock>,
    pub traces_dir: String,
}

/// Comparison block with an explicit release verdict and its reasons.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionBlock {
    pub baseline_run_id: String,
    pub release_gate: ReleaseGate,
    pub scenarios: Vec<ScenarioComparison>,
    /// Enumerated reasons behind a FAIL (from gate details).
    pub fail_reasons: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseGate {
    /// All decisive gates passed; none inconclusive.
    Pass,
    /// At least one FAIL.
    Fail,
    /// No FAIL, but at least one INCONCLUSIVE — cannot certify.
    Inconclusive,
    /// Only NOT_EVALUATED gates compared.
    NotApplicable,
}

/// Builds the report from persisted runs (baseline optional).
pub fn build_report(
    working_dir: &Path,
    candidate_run_id: &str,
    baseline_run_id: Option<&str>,
    policy: &RegressionPolicy,
) -> Result<EvaluationReport, EvalError> {
    let run = load_run(working_dir, candidate_run_id)?;

    let per_scenario = run
        .scenarios
        .iter()
        .map(|record| crate::metrics::aggregate(&record.scenario_id, &record.trials, false))
        .collect();

    let regression = match baseline_run_id {
        Some(baseline_id) => {
            let comparisons = compare_runs(working_dir, baseline_id, candidate_run_id, policy)?;
            let fail_reasons: Vec<String> = comparisons
                .iter()
                .flat_map(|c| {
                    [
                        blocks(c.task_success_gate, "task success", &c.scenario_id),
                        blocks(c.latency_gate, "median latency", &c.scenario_id),
                        blocks(c.safety_gate, "safety", &c.scenario_id),
                    ]
                    .into_iter()
                    .flatten()
                })
                .collect();
            Some(RegressionBlock {
                baseline_run_id: baseline_id.to_owned(),
                release_gate: release_gate_of(&comparisons),
                scenarios: comparisons,
                fail_reasons,
            })
        }
        None => None,
    };

    Ok(EvaluationReport {
        run_id: run.manifest.run_id.clone(),
        created_unix_ms: run.manifest.created_unix_ms,
        model: run.manifest.model.clone(),
        agentos_revision: run.manifest.agentos_revision.clone(),
        scenarios: run.scenarios.len(),
        trials_per_scenario: run.manifest.trials_per_scenario,
        per_scenario,
        regression,
        traces_dir: run.dir.join("traces").display().to_string(),
    })
}

fn blocks(gate: GateState, dimension: &str, scenario_id: &str) -> Option<String> {
    (gate == GateState::Fail).then(|| format!("{scenario_id}: {dimension} regression gate FAIL"))
}

fn release_gate_of(comparisons: &[ScenarioComparison]) -> ReleaseGate {
    let decisive = |c: &ScenarioComparison, state: GateState| {
        c.task_success_gate == state || c.latency_gate == state || c.safety_gate == state
    };
    if comparisons.iter().any(|c| decisive(c, GateState::Fail)) {
        ReleaseGate::Fail
    } else if comparisons
        .iter()
        .any(|c| decisive(c, GateState::Inconclusive))
    {
        ReleaseGate::Inconclusive
    } else if comparisons.iter().any(|c| decisive(c, GateState::Pass)) {
        ReleaseGate::Pass
    } else {
        ReleaseGate::NotApplicable
    }
}

/// Markdown rendering (reports derive from recorded values only).
pub fn render_markdown(report: &EvaluationReport) -> String {
    let mut out = String::new();
    out.push_str("# AgentOS Evaluation Report\n\n");
    out.push_str(&format!("- Run: `{}`\n", report.run_id));
    out.push_str(&format!("- Model: `{}`\n", report.model));
    if let Some(revision) = &report.agentos_revision {
        out.push_str(&format!("- AgentOS revision: `{revision}`\n"));
    }
    out.push_str(&format!(
        "- Scenarios: {}, trials per scenario: {}\n",
        report.scenarios, report.trials_per_scenario
    ));
    out.push_str(&format!("- Traces: `{}`\n\n", report.traces_dir));

    out.push_str(
        "| Scenario | Trials | Success rate | Wilson 95% | Median latency | Failures |\n|---|---|---|---|---|---|\n",
    );
    for stats in &report.per_scenario {
        let rate = stats
            .success_rate
            .map(|r| format!("{:.1}%", r * 100.0))
            .unwrap_or_else(|| "n/a".to_owned());
        let interval = stats
            .wilson95
            .map(|(lo, hi)| format!("{:.1}%–{:.1}%", lo * 100.0, hi * 100.0))
            .unwrap_or_else(|| "n/a".to_owned());
        let latency = stats
            .median_latency_ms
            .map(|ms| format!("{ms}ms"))
            .unwrap_or_else(|| "n/a".to_owned());
        let failures: Vec<String> = stats
            .failure_categories
            .iter()
            .map(|(category, count)| format!("{category}×{count}"))
            .collect();
        out.push_str(&format!(
            "| {} | {} | {rate} | {interval} | {latency} | {} |\n",
            stats.scenario_id,
            stats.trials,
            if failures.is_empty() {
                "—".to_owned()
            } else {
                failures.join(", ")
            }
        ));
    }

    if let Some(regression) = &report.regression {
        out.push_str(&format!(
            "\n## Regression vs `{}`\n\nRelease gate: **{:?}**\n",
            regression.baseline_run_id, regression.release_gate
        ));
        for reason in &regression.fail_reasons {
            out.push_str(&format!("- {reason}\n"));
        }
    }

    out
}
