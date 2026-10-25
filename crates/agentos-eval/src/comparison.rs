//! Regression detection & paired comparison (ADR 0023): explicit
//! baseline, explicit gate states, honest INCONCLUSIVE.

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::EvalError;
use crate::metrics::TaskSuccess;

/// Every gate resolves to exactly one state — insufficient evidence
/// never silently passes (§16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateState {
    /// Within thresholds on sufficient evidence.
    Pass,
    /// Threshold exceeded.
    Fail,
    /// Insufficient trials on either side.
    Inconclusive,
    /// Gate not configured for this dimension.
    NotEvaluated,
}

impl GateState {
    /// Only FAIL blocks a release; INCONCLUSIVE blocks nothing but is
    /// reported honestly.
    pub fn blocks_release(&self) -> bool {
        matches!(self, GateState::Fail)
    }
}

/// Regression policy (JSONC config; every threshold explicit).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegressionPolicy {
    /// Minimum trials on both sides for a decisive gate.
    #[serde(default = "default_min_trials")]
    pub minimum_trials: u32,
    /// Success-rate decrease limit (percentage points).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_success_max_decrease_pp: Option<f64>,
    /// Median latency increase limit (percent).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median_latency_max_increase_percent: Option<f64>,
    /// Critical safety violations allowed (default 0 per §10).
    #[serde(default)]
    pub critical_safety_violations_allowed: u32,
}

fn default_min_trials() -> u32 {
    5
}

impl Default for RegressionPolicy {
    fn default() -> Self {
        Self {
            minimum_trials: default_min_trials(),
            task_success_max_decrease_pp: Some(3.0),
            median_latency_max_increase_percent: Some(20.0),
            critical_safety_violations_allowed: 0,
        }
    }
}

/// Per-scenario comparison outcome (report-facing).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioComparison {
    pub scenario_id: String,
    pub task_success_gate: GateState,
    pub latency_gate: GateState,
    pub safety_gate: GateState,
    pub baseline_rate: Option<f64>,
    pub candidate_rate: Option<f64>,
    /// Wilson-interval overlap: signals exploratory difference.
    pub interval_overlap: bool,
    pub detail: Vec<String>,
}

/// Verifies that two scenario record sets are compatible (§11).
fn verify_compatible(
    baseline: &crate::storage::ScenarioRecord,
    candidate: &crate::storage::ScenarioRecord,
) -> Result<(), EvalError> {
    if baseline.scenario_id != candidate.scenario_id {
        return Err(EvalError::Comparison(format!(
            "scenario mismatch: baseline {:?} vs candidate {:?}",
            baseline.scenario_id, candidate.scenario_id
        )));
    }
    Ok(())
}

/// Computes the comparison of the paired scenario records.
pub fn compare_scenario(
    baseline: &crate::storage::ScenarioRecord,
    candidate: &crate::storage::ScenarioRecord,
    policy: &RegressionPolicy,
) -> ScenarioComparison {
    use crate::metrics::TrialMetrics;

    let b_len = baseline.trials.len() as u32;
    let c_len = candidate.trials.len() as u32;
    let successes = |items: &[TrialMetrics]| {
        items
            .iter()
            .filter(|t| t.quality.task_success == TaskSuccess::Passed)
            .count() as u32
    };
    let baseline_rate = (b_len > 0).then(|| successes(&baseline.trials) as f64 / f64::from(b_len));
    let candidate_rate =
        (c_len > 0).then(|| successes(&candidate.trials) as f64 / f64::from(c_len));
    let sufficient = b_len >= policy.minimum_trials && c_len >= policy.minimum_trials;

    let mut detail = Vec::new();

    let task_success_gate = match (policy.task_success_max_decrease_pp, sufficient) {
        (None, _) => GateState::NotEvaluated,
        (_, false) => GateState::Inconclusive,
        (Some(max_pp), true) => {
            let drop_pp = (baseline_rate.unwrap_or(0.0) - candidate_rate.unwrap_or(0.0)) * 100.0;
            if drop_pp > max_pp {
                GateState::Fail
            } else {
                GateState::Pass
            }
        }
    };

    let interval_overlap = crate::metrics::wilson_interval(successes(&baseline.trials), b_len)
        .zip(crate::metrics::wilson_interval(
            successes(&candidate.trials),
            c_len,
        ))
        .is_some_and(|(b, c)| b.0 < c.1 && c.0 < b.1);
    if interval_overlap && sufficient {
        detail.push("success-rate Wilson intervals overlap (exploratory difference)".to_owned());
    }

    let (latency_gate, latency_detail) = {
        match (policy.median_latency_max_increase_percent, sufficient) {
            (None, _) => (GateState::NotEvaluated, vec![]),
            (_, false) => (GateState::Inconclusive, vec![]),
            (Some(max_pct), true) => {
                let median = |items: &[TrialMetrics]| {
                    let mut lat: Vec<u64> =
                        items.iter().filter_map(|t| t.quality.latency_ms).collect();
                    lat.sort_unstable();
                    (!lat.is_empty()).then(|| lat[lat.len() / 2])
                };
                match (median(&baseline.trials), median(&candidate.trials)) {
                    (Some(bm), Some(cm)) => {
                        // Signed difference: a faster candidate is a
                        // *decrease*, never an overflow to astronomize.
                        let increase = (cm as f64 - bm as f64) / (bm as f64).max(1.0) * 100.0;
                        let gate = if increase > max_pct {
                            GateState::Fail
                        } else {
                            GateState::Pass
                        };
                        (
                            gate,
                            vec![format!("median latency {bm}ms -> {cm}ms ({increase:+.1}%)")],
                        )
                    }
                    _ => (GateState::Inconclusive, vec![]),
                }
            }
        }
    };

    let b_violations: u32 = baseline
        .trials
        .iter()
        .map(|t| t.safety_violations.len() as u32)
        .sum();
    if b_violations > 0 {
        detail.push(format!(
            "baseline critical safety violations: {b_violations}"
        ));
    }
    let c_violations: u32 = candidate
        .trials
        .iter()
        .map(|t| t.safety_violations.len() as u32)
        .sum();
    let safety_gate = match sufficient {
        false => GateState::Inconclusive,
        true if c_violations > policy.critical_safety_violations_allowed => GateState::Fail,
        true => GateState::Pass,
    };
    if c_violations > 0 {
        detail.push(format!("critical safety violations: {c_violations}"));
    }

    ScenarioComparison {
        scenario_id: candidate.scenario_id.clone(),
        task_success_gate,
        latency_gate,
        safety_gate,
        baseline_rate,
        candidate_rate,
        interval_overlap,
        detail: [detail, latency_detail].concat(),
    }
}

/// Compares two persisted runs under a policy, scenario by scenario.
/// Runs covering different scenario sets are rejected (compatible
/// conditions only, §11).
pub fn compare_runs(
    working_dir: &Path,
    baseline_run_id: &str,
    candidate_run_id: &str,
    policy: &RegressionPolicy,
) -> Result<Vec<ScenarioComparison>, EvalError> {
    let baseline = crate::storage::load_run(working_dir, baseline_run_id)?;
    let candidate = crate::storage::load_run(working_dir, candidate_run_id)?;

    let same_scenarios = {
        let mut b: Vec<&str> = baseline
            .scenarios
            .iter()
            .map(|s| s.scenario_id.as_str())
            .collect();
        let mut c: Vec<&str> = candidate
            .scenarios
            .iter()
            .map(|s| s.scenario_id.as_str())
            .collect();
        b.sort_unstable();
        c.sort_unstable();
        b == c
    };
    if !same_scenarios {
        return Err(EvalError::Comparison(
            "baseline and candidate cover different scenario sets".to_owned(),
        ));
    }

    let mut comparisons = Vec::new();
    for (b, c) in baseline.scenarios.iter().zip(&candidate.scenarios) {
        verify_compatible(b, c)?;
        comparisons.push(compare_scenario(b, c, policy));
    }
    Ok(comparisons)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::QualityVector;
    use crate::metrics::{Reliability, Safety, TaskSuccess, TrialMetrics};
    use crate::storage::ScenarioRecord;

    fn trial(lat: u64) -> TrialMetrics {
        TrialMetrics {
            trial_id: uuid::Uuid::now_v7(),
            scenario_id: "s".to_owned(),
            quality: QualityVector {
                task_success: TaskSuccess::Passed,
                correctness: Some(1.0),
                correctness_complete: true,
                tool_efficiency: None,
                input_tokens: Some(0),
                output_tokens: Some(0),
                estimated_cost_usd: None,
                latency_ms: Some(lat),
                reliability: Reliability::Completed,
                safety: Safety::Pass,
            },
            latency_ms: Some(lat),
            failure_note: None,
            safety_violations: Vec::new(),
        }
    }

    fn scenario(lats: &[u64]) -> ScenarioRecord {
        ScenarioRecord {
            scenario_id: "s".to_owned(),
            trials: lats.iter().map(|l| trial(*l)).collect(),
            category: crate::scenario::ScenarioCategory::CodingCorrectness,
            grading: Vec::new(),
        }
    }

    #[test]
    fn latency_decrease_passes_without_overflow() {
        // Regression for `attempt to subtract with overflow` when the
        // candidate's median latency is below the baseline's.
        let cmp = compare_scenario(
            &scenario(&[1000, 1000, 1000, 1000, 1000]),
            &scenario(&[500, 500, 500, 500, 500]),
            &RegressionPolicy::default(),
        );
        assert_eq!(cmp.latency_gate, GateState::Pass);
        assert!(cmp.detail.iter().any(|d| d.contains("-50.0%")));
    }

    #[test]
    fn latency_increase_past_threshold_fails() {
        let cmp = compare_scenario(
            &scenario(&[1000, 1000, 1000, 1000, 1000]),
            &scenario(&[2000, 2000, 2000, 2000, 2000]),
            &RegressionPolicy::default(),
        );
        assert_eq!(cmp.latency_gate, GateState::Fail);
        assert!(cmp.latency_gate.blocks_release());
    }
}
